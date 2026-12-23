use crate::db::Database;
use crate::error::AppError;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use tauri::{AppHandle, Emitter};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateResolutionAction {
    pub sha256: String,
    pub keep_local_path: String,
    pub target_local_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveDuplicatesRequest {
    /// "delete" or "hardlink"
    pub mode: String,
    pub actions: Vec<DuplicateResolutionAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveDuplicatesResult {
    pub mode: String,
    pub processed_groups: usize,
    pub files_affected: usize,
    pub bytes_reclaimed: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityProgressEvent {
    pub phase: String,
    pub checked: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityIssueDto {
    /// "dialog", "album", or "wall"
    pub source_kind: String,
    pub record_id: i64,
    pub owner_or_peer_id: i64,
    pub container_title: String,
    pub local_path: String,
    pub size_bytes: i64,
    /// "missing", "hash_mismatch", or "missing_preview"
    pub issue_kind: String,
    pub has_url: bool,
    pub expected_sha256: Option<String>,
    pub actual_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityReportDto {
    pub db_ok: bool,
    pub db_message: String,
    pub verified_hashes: bool,
    pub checked_files: usize,
    pub ok_files: usize,
    pub missing_count: usize,
    pub hash_mismatch_count: usize,
    pub missing_preview_count: usize,
    pub orphan_count: usize,
    pub orphan_bytes: u64,
    pub orphan_paths: Vec<String>,
    pub issues: Vec<IntegrityIssueDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityRepairItem {
    /// "dialog", "album", or "wall"
    pub source_kind: String,
    pub record_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityResetResult {
    pub reset_count: usize,
}

pub fn validate_archive_subpath(archive_root: &Path, rel_path: &str) -> Result<PathBuf, AppError> {
    let trimmed = rel_path.trim().replace('\\', "/");
    let trimmed = trimmed.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(AppError::UnsafePath("Пустой путь внутри архива".into()));
    }
    let rel = Path::new(trimmed);
    let mut comps = rel.components();
    let allowed_subroot = match comps.next() {
        Some(Component::Normal(first))
            if matches!(first.to_str(), Some("media" | "albums" | "wall")) =>
        {
            first.to_os_string()
        }
        _ => {
            return Err(AppError::UnsafePath(
                "Доступ разрешён только к папкам media/, albums/ и wall/".into(),
            ))
        }
    };
    for comp in comps {
        if !matches!(comp, Component::Normal(_)) {
            return Err(AppError::UnsafePath(
                "Обнаружен недопустимый компонент пути".into(),
            ));
        }
    }

    let canon_root = fs::canonicalize(archive_root)
        .map_err(|e| AppError::Io(format!("Папка архива не найдена: {e}")))?;
    let allowed_root = canon_root.join(allowed_subroot);
    let candidate = canon_root.join(rel);

    let sym = fs::symlink_metadata(&candidate).map_err(AppError::from)?;
    if sym.file_type().is_symlink() {
        return Err(AppError::UnsafePath(
            "Символические ссылки внутри архива не допускаются".into(),
        ));
    }
    let canon_file = fs::canonicalize(&candidate).map_err(AppError::from)?;
    if !canon_file.starts_with(&allowed_root) || !canon_file.is_file() {
        return Err(AppError::UnsafePath(
            "Путь выходит за пределы разрешённой папки архива".into(),
        ));
    }
    Ok(canon_file)
}

pub fn compute_file_sha256(path: &Path) -> Result<String, AppError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn make_temp_sibling(path: &Path, tag: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let nonce: u32 = rand::random();
    let mut out = path.to_path_buf();
    out.set_file_name(format!(".{file_name}.{tag}_{nonce:08x}.tmp"));
    out
}

impl Database {
    pub fn resolve_duplicates(
        &self,
        archive_root: &Path,
        req: &ResolveDuplicatesRequest,
    ) -> Result<ResolveDuplicatesResult, AppError> {
        let mode = req.mode.trim().to_ascii_lowercase();
        if mode != "delete" && mode != "hardlink" {
            return Err(AppError::Other(
                "Неизвестный режим обработки дубликатов (ожидается delete или hardlink)".into(),
            ));
        }

        let mut processed_groups = 0usize;
        let mut files_affected = 0usize;
        let mut bytes_reclaimed = 0u64;
        let mut errors = Vec::new();

        for action in &req.actions {
            let expected_sha = action.sha256.trim().to_ascii_lowercase();
            if expected_sha.len() != 64 || !expected_sha.chars().all(|c| c.is_ascii_hexdigit()) {
                errors.push(format!("Некорректный SHA-256: {}", action.sha256));
                continue;
            }

            let keep_full = match validate_archive_subpath(archive_root, &action.keep_local_path) {
                Ok(p) => p,
                Err(e) => {
                    errors.push(format!("Оригинал {}: {e}", action.keep_local_path));
                    continue;
                }
            };

            let keep_actual_sha = match compute_file_sha256(&keep_full) {
                Ok(h) => h,
                Err(e) => {
                    errors.push(format!("Не удалось прочитать оригинал {}: {e}", action.keep_local_path));
                    continue;
                }
            };
            if keep_actual_sha != expected_sha {
                errors.push(format!(
                    "Оригинал {} изменился на диске (несовпадение SHA-256), группа пропущена",
                    action.keep_local_path
                ));
                continue;
            }

            let mut group_changed = false;

            for target_rel in &action.target_local_paths {
                if target_rel == &action.keep_local_path {
                    continue;
                }

                let target_full = match validate_archive_subpath(archive_root, target_rel) {
                    Ok(p) => p,
                    Err(e) => {
                        errors.push(format!("Копия {target_rel}: {e}"));
                        continue;
                    }
                };

                if same_file::is_same_file(&keep_full, &target_full).unwrap_or(false) {
                    // Already pointing to the exact same physical file (hardlinked)
                    continue;
                }

                let target_sha = match compute_file_sha256(&target_full) {
                    Ok(h) => h,
                    Err(e) => {
                        errors.push(format!("Не удалось прочитать копию {target_rel}: {e}"));
                        continue;
                    }
                };
                if target_sha != expected_sha {
                    errors.push(format!(
                        "Файл {target_rel} изменился на диске (несовпадение SHA-256), пропущен"
                    ));
                    continue;
                }

                let file_len = fs::metadata(&target_full).map(|m| m.len()).unwrap_or(0);

                if mode == "delete" {
                    let canon_root = match fs::canonicalize(archive_root) {
                        Ok(r) => r,
                        Err(e) => {
                            errors.push(format!("Папка архива недоступна: {e}"));
                            continue;
                        }
                    };
                    let canon_keep_rel = keep_full
                        .strip_prefix(&canon_root)
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_else(|_| action.keep_local_path.clone());
                    let canon_target_rel = target_full
                        .strip_prefix(&canon_root)
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_else(|_| target_rel.clone());

                    let backup_path = make_temp_sibling(&target_full, "dupdel");
                    if let Err(e) = fs::rename(&target_full, &backup_path) {
                        errors.push(format!("Не удалось переместить {target_rel}: {e}"));
                        continue;
                    }

                    let db_res = self.with_conn(|conn| {
                        let tx = conn.transaction()?;
                        let mut changed = 0usize;
                        changed += tx.execute(
                            "UPDATE attachments SET local_path = ?1
                             WHERE (local_path = ?2 OR local_path = ?3) AND LOWER(sha256) = ?4",
                            params![canon_keep_rel, target_rel, canon_target_rel, expected_sha],
                        )?;
                        changed += tx.execute(
                            "UPDATE album_photos SET local_path = ?1
                             WHERE (local_path = ?2 OR local_path = ?3) AND LOWER(sha256) = ?4",
                            params![canon_keep_rel, target_rel, canon_target_rel, expected_sha],
                        )?;
                        changed += tx.execute(
                            "UPDATE wall_attachments SET local_path = ?1
                             WHERE (local_path = ?2 OR local_path = ?3) AND LOWER(sha256) = ?4",
                            params![canon_keep_rel, target_rel, canon_target_rel, expected_sha],
                        )?;
                        // Also keep cover/preview links intact if they happened to point to the same path
                        tx.execute(
                            "UPDATE attachments SET preview_local_path = ?1
                             WHERE preview_local_path = ?2 OR preview_local_path = ?3",
                            params![canon_keep_rel, target_rel, canon_target_rel],
                        )?;
                        tx.execute(
                            "UPDATE albums SET cover_local_path = ?1
                             WHERE cover_local_path = ?2 OR cover_local_path = ?3",
                            params![canon_keep_rel, target_rel, canon_target_rel],
                        )?;
                        if changed == 0 {
                            return Err(AppError::Other(
                                "В базе данных не найдено записей для этого пути (файл не удалён)"
                                    .into(),
                            ));
                        }
                        tx.commit()?;
                        Ok(())
                    });

                    match db_res {
                        Ok(()) => {
                            let _ = fs::remove_file(&backup_path);
                            files_affected += 1;
                            bytes_reclaimed = bytes_reclaimed.saturating_add(file_len);
                            group_changed = true;
                        }
                        Err(e) => {
                            let _ = fs::rename(&backup_path, &target_full);
                            errors.push(format!(
                                "Ошибка обновления БД для {target_rel} (файл восстановлен): {e}"
                            ));
                        }
                    }
                } else {
                    // hardlink mode: replace target file with hardlink to keep_full
                    let backup_path = make_temp_sibling(&target_full, "duphl");
                    if let Err(e) = fs::rename(&target_full, &backup_path) {
                        errors.push(format!("Не удалось подготовить {target_rel}: {e}"));
                        continue;
                    }

                    match fs::hard_link(&keep_full, &target_full) {
                        Ok(()) => {
                            let _ = fs::remove_file(&backup_path);
                            files_affected += 1;
                            bytes_reclaimed = bytes_reclaimed.saturating_add(file_len);
                            group_changed = true;
                        }
                        Err(e) => {
                            let _ = fs::rename(&backup_path, &target_full);
                            errors.push(format!(
                                "Не удалось создать жёсткую ссылку для {target_rel} (файловая система может не поддерживать hardlink): {e}"
                            ));
                        }
                    }
                }
            }

            if group_changed {
                processed_groups += 1;
            }
        }

        Ok(ResolveDuplicatesResult {
            mode,
            processed_groups,
            files_affected,
            bytes_reclaimed,
            errors,
        })
    }

    pub fn verify_archive_integrity(
        &self,
        archive_root: &Path,
        verify_hashes: bool,
        app: Option<&AppHandle>,
    ) -> Result<IntegrityReportDto, AppError> {
        #[derive(Debug)]
        struct CheckRow {
            source_kind: String,
            record_id: i64,
            owner_or_peer_id: i64,
            container_title: String,
            local_path: String,
            preview_local_path: Option<String>,
            sha256: Option<String>,
            size_bytes: i64,
            has_url: bool,
        }

        let (db_ok, db_message, rows, cover_paths) = self.with_conn(|conn| {
            let check_res: String = conn
                .query_row("PRAGMA quick_check", [], |r| r.get(0))
                .unwrap_or_else(|e| format!("error: {e}"));
            let db_ok = check_res.eq_ignore_ascii_case("ok");

            let mut items = Vec::new();

            {
                let mut stmt = conn.prepare(
                    "SELECT att.id, att.peer_id, COALESCE(p.title, 'Диалог ' || att.peer_id),
                            att.local_path, att.preview_local_path, att.sha256,
                            COALESCE(att.size_bytes, 0),
                            CASE WHEN att.url IS NOT NULL AND att.url != '' THEN 1 ELSE 0 END
                     FROM attachments att
                     LEFT JOIN peers p ON p.peer_id = att.peer_id
                     WHERE att.download_status = 'downloaded' AND att.local_path IS NOT NULL",
                )?;
                let iter = stmt.query_map([], |r| {
                    Ok(CheckRow {
                        source_kind: "dialog".into(),
                        record_id: r.get(0)?,
                        owner_or_peer_id: r.get(1)?,
                        container_title: r.get(2)?,
                        local_path: r.get(3)?,
                        preview_local_path: r.get(4)?,
                        sha256: r.get(5)?,
                        size_bytes: r.get(6)?,
                        has_url: r.get::<_, i64>(7)? != 0,
                    })
                })?;
                for row in iter {
                    items.push(row?);
                }
            }

            {
                let mut stmt = conn.prepare(
                    "SELECT ap.id, ap.owner_id, COALESCE(al.title, 'Альбом ' || ap.album_id),
                            ap.local_path, ap.sha256, COALESCE(ap.size_bytes, 0),
                            CASE WHEN ap.url IS NOT NULL AND ap.url != '' THEN 1 ELSE 0 END
                     FROM album_photos ap
                     LEFT JOIN albums al ON al.owner_id = ap.owner_id AND al.album_id = ap.album_id
                     WHERE ap.download_status = 'downloaded' AND ap.local_path IS NOT NULL",
                )?;
                let iter = stmt.query_map([], |r| {
                    Ok(CheckRow {
                        source_kind: "album".into(),
                        record_id: r.get(0)?,
                        owner_or_peer_id: r.get(1)?,
                        container_title: r.get(2)?,
                        local_path: r.get(3)?,
                        preview_local_path: None,
                        sha256: r.get(4)?,
                        size_bytes: r.get(5)?,
                        has_url: r.get::<_, i64>(6)? != 0,
                    })
                })?;
                for row in iter {
                    items.push(row?);
                }
            }

            {
                let mut stmt = conn.prepare(
                    "SELECT wa.id, wp.owner_id,
                            COALESCE(ws.title, CASE WHEN wp.source_kind = 'fave' THEN 'Закладки' ELSE 'Стена ' || wp.owner_id END),
                            wa.local_path, wa.sha256, COALESCE(wa.size_bytes, 0),
                            CASE WHEN wa.url IS NOT NULL AND wa.url != '' THEN 1 ELSE 0 END
                     FROM wall_attachments wa
                     INNER JOIN wall_posts wp ON wp.id = wa.wall_post_id
                     LEFT JOIN wall_sources ws ON ws.source_kind = wp.source_kind AND ws.owner_id = wp.owner_id
                     WHERE wa.download_status = 'downloaded' AND wa.local_path IS NOT NULL",
                )?;
                let iter = stmt.query_map([], |r| {
                    Ok(CheckRow {
                        source_kind: "wall".into(),
                        record_id: r.get(0)?,
                        owner_or_peer_id: r.get(1)?,
                        container_title: r.get(2)?,
                        local_path: r.get(3)?,
                        preview_local_path: None,
                        sha256: r.get(4)?,
                        size_bytes: r.get(5)?,
                        has_url: r.get::<_, i64>(6)? != 0,
                    })
                })?;
                for row in iter {
                    items.push(row?);
                }
            }

            let mut covers = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT cover_local_path FROM albums WHERE cover_local_path IS NOT NULL",
                )?;
                let iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for c in iter {
                    covers.push(c?);
                }
            }
            {
                // Preserve kept original .heic files referenced in attachments.metadata_json
                let mut stmt = conn.prepare(
                    "SELECT metadata_json FROM attachments
                     WHERE metadata_json IS NOT NULL AND metadata_json LIKE '%originalHeicPath%'",
                )?;
                let iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for raw in iter.flatten() {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if let Some(orig) = val.get("originalHeicPath").and_then(|v| v.as_str()) {
                            covers.push(orig.to_string());
                        }
                    }
                }
            }

            Ok((db_ok, check_res, items, covers))
        })?;

        let total = rows.len();
        let mut referenced_canon: HashSet<PathBuf> = HashSet::new();
        for cover in &cover_paths {
            if let Ok(p) = validate_archive_subpath(archive_root, cover) {
                referenced_canon.insert(p);
            }
        }

        let mut ok_files = 0usize;
        let mut missing_count = 0usize;
        let mut hash_mismatch_count = 0usize;
        let mut missing_preview_count = 0usize;
        let mut issues = Vec::new();

        for (idx, row) in rows.iter().enumerate() {
            if let Some(a) = app {
                if idx % 50 == 0 || idx + 1 == total {
                    let _ = a.emit(
                        "integrity:progress",
                        IntegrityProgressEvent {
                            phase: if verify_hashes {
                                "Проверка файлов и SHA-256".into()
                            } else {
                                "Проверка наличия файлов".into()
                            },
                            checked: idx + 1,
                            total,
                        },
                    );
                }
            }

            if let Some(prev_rel) = &row.preview_local_path {
                if let Ok(p) = validate_archive_subpath(archive_root, prev_rel) {
                    referenced_canon.insert(p);
                } else {
                    missing_preview_count += 1;
                    if issues.len() < 1000 {
                        issues.push(IntegrityIssueDto {
                            source_kind: row.source_kind.clone(),
                            record_id: row.record_id,
                            owner_or_peer_id: row.owner_or_peer_id,
                            container_title: row.container_title.clone(),
                            local_path: prev_rel.clone(),
                            size_bytes: 0,
                            issue_kind: "missing_preview".into(),
                            has_url: row.has_url,
                            expected_sha256: None,
                            actual_sha256: None,
                        });
                    }
                }
            }

            match validate_archive_subpath(archive_root, &row.local_path) {
                Ok(full_path) => {
                    referenced_canon.insert(full_path.clone());
                    // If an album photo was converted from HEIC -> JPG with keep_original_heic, preserve sibling .heic
                    if row.source_kind == "album" {
                        for heic_ext in ["heic", "heif"] {
                            let sibling = full_path.with_extension(heic_ext);
                            if let Ok(canon_sib) = fs::canonicalize(&sibling) {
                                referenced_canon.insert(canon_sib);
                            }
                        }
                    }
                    if verify_hashes {
                        if let Some(expected) = row.sha256.as_deref().filter(|s| s.len() == 64) {
                            let expected_lc = expected.to_ascii_lowercase();
                            match compute_file_sha256(&full_path) {
                                Ok(actual) if actual == expected_lc => {
                                    ok_files += 1;
                                }
                                Ok(actual) => {
                                    hash_mismatch_count += 1;
                                    if issues.len() < 1000 {
                                        issues.push(IntegrityIssueDto {
                                            source_kind: row.source_kind.clone(),
                                            record_id: row.record_id,
                                            owner_or_peer_id: row.owner_or_peer_id,
                                            container_title: row.container_title.clone(),
                                            local_path: row.local_path.clone(),
                                            size_bytes: row.size_bytes,
                                            issue_kind: "hash_mismatch".into(),
                                            has_url: row.has_url,
                                            expected_sha256: Some(expected_lc),
                                            actual_sha256: Some(actual),
                                        });
                                    }
                                }
                                Err(_) => {
                                    missing_count += 1;
                                    if issues.len() < 1000 {
                                        issues.push(IntegrityIssueDto {
                                            source_kind: row.source_kind.clone(),
                                            record_id: row.record_id,
                                            owner_or_peer_id: row.owner_or_peer_id,
                                            container_title: row.container_title.clone(),
                                            local_path: row.local_path.clone(),
                                            size_bytes: row.size_bytes,
                                            issue_kind: "missing".into(),
                                            has_url: row.has_url,
                                            expected_sha256: Some(expected_lc),
                                            actual_sha256: None,
                                        });
                                    }
                                }
                            }
                        } else {
                            ok_files += 1;
                        }
                    } else {
                        ok_files += 1;
                    }
                }
                Err(_) => {
                    missing_count += 1;
                    if issues.len() < 1000 {
                        issues.push(IntegrityIssueDto {
                            source_kind: row.source_kind.clone(),
                            record_id: row.record_id,
                            owner_or_peer_id: row.owner_or_peer_id,
                            container_title: row.container_title.clone(),
                            local_path: row.local_path.clone(),
                            size_bytes: row.size_bytes,
                            issue_kind: "missing".into(),
                            has_url: row.has_url,
                            expected_sha256: row.sha256.clone(),
                            actual_sha256: None,
                        });
                    }
                }
            }
        }

        // Scan media/, albums/, wall/ for orphaned files on disk not referenced in archive.db
        if let Some(a) = app {
            let _ = a.emit(
                "integrity:progress",
                IntegrityProgressEvent {
                    phase: "Поиск неучтённых файлов на диске".into(),
                    checked: total,
                    total,
                },
            );
        }

        let mut orphan_count = 0usize;
        let mut orphan_bytes = 0u64;
        let mut orphan_paths = Vec::new();

        if let Ok(canon_root) = fs::canonicalize(archive_root) {
            for sub in ["media", "albums", "wall"] {
                let dir = canon_root.join(sub);
                if !dir.is_dir() {
                    continue;
                }
                for entry in WalkDir::new(&dir).follow_links(false).into_iter().flatten() {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let Ok(canon) = fs::canonicalize(entry.path()) else {
                        continue;
                    };
                    if !referenced_canon.contains(&canon) {
                        orphan_count += 1;
                        let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        orphan_bytes = orphan_bytes.saturating_add(sz);
                        if orphan_paths.len() < 200 {
                            if let Ok(rel) = canon.strip_prefix(&canon_root) {
                                orphan_paths
                                    .push(rel.to_string_lossy().replace('\\', "/"));
                            }
                        }
                    }
                }
            }
        }

        Ok(IntegrityReportDto {
            db_ok,
            db_message,
            verified_hashes: verify_hashes,
            checked_files: total,
            ok_files,
            missing_count,
            hash_mismatch_count,
            missing_preview_count,
            orphan_count,
            orphan_bytes,
            orphan_paths,
            issues,
        })
    }

    pub fn reset_integrity_items(
        &self,
        items: &[IntegrityRepairItem],
    ) -> Result<IntegrityResetResult, AppError> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let mut reset_count = 0usize;
            for item in items {
                let changed = match item.source_kind.as_str() {
                    "dialog" => tx.execute(
                        "UPDATE attachments
                         SET download_status = 'pending', local_path = NULL, error_message = NULL
                         WHERE id = ?1",
                        params![item.record_id],
                    )?,
                    "album" => tx.execute(
                        "UPDATE album_photos
                         SET download_status = 'pending', local_path = NULL, error_message = NULL
                         WHERE id = ?1",
                        params![item.record_id],
                    )?,
                    "wall" => tx.execute(
                        "UPDATE wall_attachments
                         SET download_status = 'pending', local_path = NULL, error_message = NULL
                         WHERE id = ?1",
                        params![item.record_id],
                    )?,
                    _ => 0,
                };
                reset_count += changed;
            }
            tx.commit()?;
            Ok(IntegrityResetResult { reset_count })
        })
    }

    pub fn get_dialog_download_items_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<Vec<crate::db::queries::PendingDownloadItem>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let mut out = Vec::new();
            let mut stmt = conn.prepare(
                "SELECT id, message_id, peer_id, att_type, vk_owner_id, vk_media_id,
                        vk_access_key, date, title, ext, url, metadata_json
                 FROM attachments
                 WHERE id = ?1",
            )?;
            for &id in ids {
                let mut rows = stmt.query_map(params![id], |r| {
                    Ok(crate::db::queries::PendingDownloadItem {
                        attachment_id: r.get(0)?,
                        message_id: r.get(1)?,
                        peer_id: r.get(2)?,
                        att_type: r.get(3)?,
                        vk_owner_id: r.get(4)?,
                        vk_media_id: r.get(5)?,
                        vk_access_key: r.get(6)?,
                        date: r.get(7)?,
                        title: r.get(8)?,
                        ext: r.get(9)?,
                        url: r.get(10)?,
                        metadata_json: r.get(11)?,
                    })
                })?;
                if let Some(item) = rows.next() {
                    out.push(item?);
                }
            }
            Ok(out)
        })
    }

    pub fn get_album_photo_items_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<Vec<crate::db::albums::PendingAlbumPhoto>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let mut out = Vec::new();
            let mut stmt = conn.prepare(
                "SELECT id, owner_id, album_id, photo_id, date, url
                 FROM album_photos
                 WHERE id = ?1",
            )?;
            for &id in ids {
                let mut rows = stmt.query_map(params![id], |r| {
                    Ok(crate::db::albums::PendingAlbumPhoto {
                        id: r.get(0)?,
                        owner_id: r.get(1)?,
                        album_id: r.get(2)?,
                        photo_id: r.get(3)?,
                        date: r.get(4)?,
                        url: r.get(5)?,
                    })
                })?;
                if let Some(item) = rows.next() {
                    out.push(item?);
                }
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::albums::AlbumPhotoInput;
    use crate::db::queries::{AttachmentInput, MessageInput, PeerRecord};
    use tempfile::tempdir;

    fn seed_duplicate_files(root: &Path, db: &Database) -> (String, String, String) {
        let data = b"identical-photo-bytes-for-dedup-test-1234567890";
        let sha = hex::encode(Sha256::digest(data));

        let p1 = "media/peer_42/photos/p1.jpg";
        let p2 = "albums/owner_100/album_-15/p2.jpg";
        let full1 = root.join(p1);
        let full2 = root.join(p2);
        fs::create_dir_all(full1.parent().unwrap()).unwrap();
        fs::create_dir_all(full2.parent().unwrap()).unwrap();
        fs::write(&full1, data).unwrap();
        fs::write(&full2, data).unwrap();

        db.upsert_peer(&PeerRecord {
            peer_id: 42,
            peer_type: "user".into(),
            title: "Тестовый диалог".into(),
            photo_url: None,
            last_synced_at: None,
            message_count: 1,
            updated_at: 1700000100,
        })
        .unwrap();
        let pending = db
            .upsert_messages_batch(&[MessageInput {
                peer_id: 42,
                vk_message_id: 1,
                cmid: Some(1),
                from_id: 42,
                date: 1700000100,
                body: "dup".into(),
                reply_to_vk_id: None,
                fwd_json: None,
                is_outgoing: false,
                source: "api".into(),
                attachments: vec![AttachmentInput {
                    att_type: "photo".into(),
                    vk_owner_id: Some(42),
                    vk_media_id: Some(10),
                    vk_access_key: None,
                    date: Some(1700000100),
                    title: None,
                    ext: Some("jpg".into()),
                    mime_type: Some("image/jpeg".into()),
                    url: Some("https://sun9-1.userapi.com/p1.jpg".into()),
                    width: Some(100),
                    height: Some(100),
                    duration_sec: None,
                    waveform_json: None,
                    transcript: None,
                    transcript_state: None,
                    metadata_json: None,
                    download_status: "pending".into(),
                }],
            }])
            .unwrap();
        db.mark_attachment_downloaded(
            pending[0].attachment_id,
            p1,
            &sha,
            data.len() as i64,
            Some("jpg"),
            Some("image/jpeg"),
        )
        .unwrap();

        db.upsert_album(100, -15, "User", "Saved", "", 1, None)
            .unwrap();
        let ap = db
            .upsert_album_photos_batch(
                &[AlbumPhotoInput {
                    owner_id: 100,
                    album_id: -15,
                    photo_id: 20,
                    date: 1700000200,
                    text: "".into(),
                    width: Some(100),
                    height: Some(100),
                    url: Some("https://sun9-1.userapi.com/p2.jpg".into()),
                }],
                false,
            )
            .unwrap();
        db.mark_album_photo_downloaded(ap[0].id, p2, &sha, data.len() as i64)
            .unwrap();

        (sha, p1.into(), p2.into())
    }

    #[test]
    fn resolves_duplicates_by_delete_and_updates_db_paths() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (sha, p1, p2) = seed_duplicate_files(dir.path(), &db);

        let before = db.find_sha256_duplicates(Some(dir.path()), 100).unwrap();
        assert_eq!(before.total_groups, 1);

        let res = db
            .resolve_duplicates(
                dir.path(),
                &ResolveDuplicatesRequest {
                    mode: "delete".into(),
                    actions: vec![DuplicateResolutionAction {
                        sha256: sha,
                        keep_local_path: p1.clone(),
                        target_local_paths: vec![p2.clone()],
                    }],
                },
            )
            .unwrap();

        assert_eq!(res.files_affected, 1);
        assert!(res.bytes_reclaimed > 0);
        assert!(res.errors.is_empty());
        assert!(dir.path().join(&p1).exists());
        assert!(!dir.path().join(&p2).exists());

        // Album photo now points to p1 and duplicates report is empty
        let photos = db.get_album_photos(100, -15, 10, 0).unwrap();
        assert_eq!(photos[0].local_path.as_deref(), Some(p1.as_str()));
        let after = db.find_sha256_duplicates(Some(dir.path()), 100).unwrap();
        assert_eq!(after.total_groups, 0);
    }

    #[test]
    fn resolves_duplicates_by_hardlink_and_excludes_same_file_from_report() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (sha, p1, p2) = seed_duplicate_files(dir.path(), &db);

        let res = db
            .resolve_duplicates(
                dir.path(),
                &ResolveDuplicatesRequest {
                    mode: "hardlink".into(),
                    actions: vec![DuplicateResolutionAction {
                        sha256: sha,
                        keep_local_path: p1.clone(),
                        target_local_paths: vec![p2.clone()],
                    }],
                },
            )
            .unwrap();

        assert_eq!(res.files_affected, 1);
        assert!(res.errors.is_empty());
        assert!(dir.path().join(&p1).exists());
        assert!(dir.path().join(&p2).exists());
        assert!(same_file::is_same_file(dir.path().join(&p1), dir.path().join(&p2)).unwrap());

        // After hardlinking, physical duplicate count drops to 0
        let after = db.find_sha256_duplicates(Some(dir.path()), 100).unwrap();
        assert_eq!(after.total_groups, 0);
    }

    #[test]
    fn verifies_archive_integrity_detects_missing_hash_mismatch_and_orphans() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (_sha, p1, p2) = seed_duplicate_files(dir.path(), &db);

        // Corrupt p1, remove p2, add an orphan file
        fs::write(dir.path().join(&p1), b"corrupted-content").unwrap();
        fs::remove_file(dir.path().join(&p2)).unwrap();
        let orphan = dir.path().join("media/peer_42/photos/stray.jpg");
        fs::write(&orphan, b"orphan-data").unwrap();

        let report = db.verify_archive_integrity(dir.path(), true, None).unwrap();
        assert!(report.db_ok);
        assert_eq!(report.checked_files, 2);
        assert_eq!(report.missing_count, 1);
        assert_eq!(report.hash_mismatch_count, 1);
        assert_eq!(report.orphan_count, 1);
        assert_eq!(report.issues.len(), 2);

        // Reset missing items back to pending
        let repair_refs: Vec<IntegrityRepairItem> = report
            .issues
            .iter()
            .map(|i| IntegrityRepairItem {
                source_kind: i.source_kind.clone(),
                record_id: i.record_id,
            })
            .collect();
        let reset = db.reset_integrity_items(&repair_refs).unwrap();
        assert_eq!(reset.reset_count, 2);

        let after = db.verify_archive_integrity(dir.path(), false, None).unwrap();
        assert_eq!(after.checked_files, 0);
        assert_eq!(after.missing_count, 0);
    }
}
