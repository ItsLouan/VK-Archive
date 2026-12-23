use crate::db::queries::ExportResult;
use crate::db::Database;
use crate::error::{redact_sensitive, AppError};
use chrono::{DateTime, Utc};
use rusqlite::{params, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WallSourceDto {
    pub source_kind: String,
    pub owner_id: i64,
    pub title: String,
    pub screen_name: Option<String>,
    pub photo_url: Option<String>,
    pub post_count: i64,
    pub downloaded_attachments: i64,
    pub last_synced_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WallAttachmentDto {
    pub id: i64,
    pub wall_post_id: i64,
    pub att_type: String,
    pub title: Option<String>,
    pub ext: Option<String>,
    pub url: Option<String>,
    pub local_path: Option<String>,
    pub sha256: Option<String>,
    pub size_bytes: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub metadata_json: Option<String>,
    pub download_status: String,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WallPostDto {
    pub id: i64,
    pub source_kind: String,
    pub owner_id: i64,
    pub post_id: i64,
    pub from_id: i64,
    pub author_name: String,
    pub date: i64,
    pub text: String,
    pub url: Option<String>,
    pub item_type: String,
    pub likes_count: i64,
    pub reposts_count: i64,
    pub comments_count: i64,
    pub views_count: i64,
    pub copy_history_json: Option<String>,
    pub added_date: Option<i64>,
    pub attachments: Vec<WallAttachmentDto>,
}

#[derive(Debug, Clone)]
pub struct WallAttachmentInput {
    pub att_key: String,
    pub att_type: String,
    pub title: Option<String>,
    pub ext: Option<String>,
    pub url: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub metadata_json: Option<String>,
    pub download_status: String,
}

#[derive(Debug, Clone)]
pub struct WallPostInput {
    pub source_kind: String,
    pub owner_id: i64,
    pub post_id: i64,
    pub from_id: i64,
    pub author_name: String,
    pub date: i64,
    pub text: String,
    pub url: Option<String>,
    pub item_type: String,
    pub likes_count: i64,
    pub reposts_count: i64,
    pub comments_count: i64,
    pub views_count: i64,
    pub copy_history_json: Option<String>,
    pub added_date: Option<i64>,
    pub attachments: Vec<WallAttachmentInput>,
}

#[derive(Debug, Clone)]
pub struct PendingWallAttachment {
    pub id: i64,
    pub source_kind: String,
    pub owner_id: i64,
    pub post_id: i64,
    pub att_type: String,
    pub title: Option<String>,
    pub ext: Option<String>,
    pub date: i64,
    pub url: Option<String>,
}

fn format_ts(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

impl Database {
    pub fn upsert_wall_source(
        &self,
        source_kind: &str,
        owner_id: i64,
        title: &str,
        screen_name: Option<&str>,
        photo_url: Option<&str>,
    ) -> Result<(), AppError> {
        let now = Utc::now().timestamp();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO wall_sources(source_kind, owner_id, title, screen_name, photo_url, post_count, last_synced_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)
                 ON CONFLICT(source_kind, owner_id) DO UPDATE SET
                   title = excluded.title,
                   screen_name = COALESCE(excluded.screen_name, wall_sources.screen_name),
                   photo_url = COALESCE(excluded.photo_url, wall_sources.photo_url),
                   last_synced_at = excluded.last_synced_at,
                   updated_at = excluded.updated_at",
                params![source_kind, owner_id, title, screen_name, photo_url, now],
            )?;
            Ok(())
        })
    }

    pub fn update_wall_source_stats(
        &self,
        source_kind: &str,
        owner_id: i64,
    ) -> Result<(), AppError> {
        let now = Utc::now().timestamp();
        self.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM wall_posts WHERE source_kind = ?1 AND owner_id = ?2",
                params![source_kind, owner_id],
                |r| r.get(0),
            )?;
            conn.execute(
                "UPDATE wall_sources
                 SET post_count = ?3, last_synced_at = ?4, updated_at = ?4
                 WHERE source_kind = ?1 AND owner_id = ?2",
                params![source_kind, owner_id, count, now],
            )?;
            Ok(())
        })
    }

    pub fn upsert_wall_posts_batch(
        &self,
        posts: &[WallPostInput],
        retry_failed: bool,
    ) -> Result<Vec<PendingWallAttachment>, AppError> {
        if posts.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let mut pending = Vec::new();

            for post in posts {
                tx.execute(
                    "INSERT INTO wall_posts(
                        source_kind, owner_id, post_id, from_id, author_name, date, text,
                        url, item_type, likes_count, reposts_count, comments_count, views_count,
                        copy_history_json, added_date
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                     ON CONFLICT(source_kind, owner_id, post_id) DO UPDATE SET
                        author_name = CASE WHEN excluded.author_name != '' THEN excluded.author_name ELSE wall_posts.author_name END,
                        text = excluded.text,
                        url = COALESCE(excluded.url, wall_posts.url),
                        likes_count = excluded.likes_count,
                        reposts_count = excluded.reposts_count,
                        comments_count = excluded.comments_count,
                        views_count = excluded.views_count,
                        copy_history_json = COALESCE(excluded.copy_history_json, wall_posts.copy_history_json),
                        added_date = COALESCE(excluded.added_date, wall_posts.added_date)",
                    params![
                        post.source_kind,
                        post.owner_id,
                        post.post_id,
                        post.from_id,
                        post.author_name,
                        post.date,
                        post.text,
                        post.url,
                        post.item_type,
                        post.likes_count,
                        post.reposts_count,
                        post.comments_count,
                        post.views_count,
                        post.copy_history_json,
                        post.added_date,
                    ],
                )?;

                let wall_post_id: i64 = tx.query_row(
                    "SELECT id FROM wall_posts WHERE source_kind = ?1 AND owner_id = ?2 AND post_id = ?3",
                    params![post.source_kind, post.owner_id, post.post_id],
                    |r| r.get(0),
                )?;

                for att in &post.attachments {
                    tx.execute(
                        "INSERT INTO wall_attachments(
                            wall_post_id, att_key, att_type, title, ext, url,
                            width, height, metadata_json, download_status
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                         ON CONFLICT(wall_post_id, att_key) DO UPDATE SET
                            url = COALESCE(excluded.url, wall_attachments.url),
                            title = COALESCE(excluded.title, wall_attachments.title),
                            metadata_json = COALESCE(excluded.metadata_json, wall_attachments.metadata_json),
                            download_status = CASE
                                WHEN wall_attachments.download_status = 'downloaded' THEN 'downloaded'
                                WHEN ?11 = 1 AND wall_attachments.download_status = 'failed' THEN excluded.download_status
                                ELSE wall_attachments.download_status
                            END",
                        params![
                            wall_post_id,
                            att.att_key,
                            att.att_type,
                            att.title,
                            att.ext,
                            att.url,
                            att.width,
                            att.height,
                            att.metadata_json,
                            att.download_status,
                            if retry_failed { 1 } else { 0 },
                        ],
                    )?;

                    let (att_id, status, url): (i64, String, Option<String>) = tx.query_row(
                        "SELECT id, download_status, url FROM wall_attachments
                         WHERE wall_post_id = ?1 AND att_key = ?2",
                        params![wall_post_id, att.att_key],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;

                    if status == "pending" && url.as_deref().is_some_and(|u| !u.is_empty()) {
                        pending.push(PendingWallAttachment {
                            id: att_id,
                            source_kind: post.source_kind.clone(),
                            owner_id: post.owner_id,
                            post_id: post.post_id,
                            att_type: att.att_type.clone(),
                            title: att.title.clone(),
                            ext: att.ext.clone(),
                            date: post.date,
                            url,
                        });
                    }
                }
            }

            tx.commit()?;
            Ok(pending)
        })
    }

    pub fn mark_wall_attachment_downloaded(
        &self,
        id: i64,
        local_path: &str,
        sha256: &str,
        size_bytes: i64,
        ext: Option<&str>,
    ) -> Result<(), AppError> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE wall_attachments
                 SET local_path = ?2, sha256 = ?3, size_bytes = ?4,
                     ext = COALESCE(?5, ext), download_status = 'downloaded', error_message = NULL
                 WHERE id = ?1",
                params![id, local_path, sha256, size_bytes, ext],
            )?;
            Ok(())
        })
    }

    pub fn mark_wall_attachment_failed(&self, id: i64, err: &str) -> Result<(), AppError> {
        let clean_err = redact_sensitive(err);
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE wall_attachments
                 SET download_status = 'failed', error_message = ?2
                 WHERE id = ?1",
                params![id, clean_err],
            )?;
            Ok(())
        })
    }

    pub fn get_wall_attachment_items_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<Vec<PendingWallAttachment>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let mut out = Vec::new();
            let mut stmt = conn.prepare(
                "SELECT wa.id, wp.source_kind, wp.owner_id, wp.post_id,
                        wa.att_type, wa.title, wa.ext, wp.date, wa.url
                 FROM wall_attachments wa
                 INNER JOIN wall_posts wp ON wp.id = wa.wall_post_id
                 WHERE wa.id = ?1",
            )?;
            for &id in ids {
                let mut rows = stmt.query_map(params![id], |r| {
                    Ok(PendingWallAttachment {
                        id: r.get(0)?,
                        source_kind: r.get(1)?,
                        owner_id: r.get(2)?,
                        post_id: r.get(3)?,
                        att_type: r.get(4)?,
                        title: r.get(5)?,
                        ext: r.get(6)?,
                        date: r.get(7)?,
                        url: r.get(8)?,
                    })
                })?;
                if let Some(item) = rows.next() {
                    out.push(item?);
                }
            }
            Ok(out)
        })
    }

    pub fn list_wall_sources(&self) -> Result<Vec<WallSourceDto>, AppError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT ws.source_kind, ws.owner_id, ws.title, ws.screen_name, ws.photo_url,
                        (SELECT COUNT(*) FROM wall_posts wp
                         WHERE wp.source_kind = ws.source_kind AND wp.owner_id = ws.owner_id) AS post_cnt,
                        (SELECT COUNT(*) FROM wall_attachments wa
                         INNER JOIN wall_posts wp ON wp.id = wa.wall_post_id
                         WHERE wp.source_kind = ws.source_kind AND wp.owner_id = ws.owner_id
                           AND wa.download_status = 'downloaded') AS dl_cnt,
                        ws.last_synced_at
                 FROM wall_sources ws
                 ORDER BY CASE WHEN ws.source_kind = 'fave' THEN 0 ELSE 1 END,
                          COALESCE(ws.last_synced_at, ws.updated_at) DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(WallSourceDto {
                    source_kind: r.get(0)?,
                    owner_id: r.get(1)?,
                    title: r.get(2)?,
                    screen_name: r.get(3)?,
                    photo_url: r.get(4)?,
                    post_count: r.get(5)?,
                    downloaded_attachments: r.get(6)?,
                    last_synced_at: r.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get_wall_posts(
        &self,
        source_kind: &str,
        owner_id: Option<i64>,
        query: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<WallPostDto>, AppError> {
        let limit = limit.clamp(1, 500);
        let offset = offset.max(0);

        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, source_kind, owner_id, post_id, from_id, author_name, date, text,
                        url, item_type, likes_count, reposts_count, comments_count, views_count,
                        copy_history_json, added_date
                 FROM wall_posts
                 WHERE source_kind = ?1",
            );
            let mut bind: Vec<SqlValue> = vec![SqlValue::Text(source_kind.to_string())];

            if let Some(oid) = owner_id {
                bind.push(SqlValue::Integer(oid));
                sql.push_str(&format!(" AND owner_id = ?{}", bind.len()));
            }
            if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
                let pat = format!("%{}%", q.to_lowercase());
                bind.push(SqlValue::Text(pat));
                let idx = bind.len();
                sql.push_str(&format!(
                    " AND (unicode_lower(text) LIKE ?{idx} OR unicode_lower(author_name) LIKE ?{idx} OR unicode_lower(COALESCE(url, '')) LIKE ?{idx})"
                ));
            }

            bind.push(SqlValue::Integer(limit));
            let lim_idx = bind.len();
            bind.push(SqlValue::Integer(offset));
            let off_idx = bind.len();
            sql.push_str(&format!(
                " ORDER BY COALESCE(added_date, date) DESC, date DESC, post_id DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
            ));

            let mut posts = Vec::new();
            {
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(bind), |r| {
                    Ok(WallPostDto {
                        id: r.get(0)?,
                        source_kind: r.get(1)?,
                        owner_id: r.get(2)?,
                        post_id: r.get(3)?,
                        from_id: r.get(4)?,
                        author_name: r.get(5)?,
                        date: r.get(6)?,
                        text: r.get(7)?,
                        url: r.get(8)?,
                        item_type: r.get(9)?,
                        likes_count: r.get(10)?,
                        reposts_count: r.get(11)?,
                        comments_count: r.get(12)?,
                        views_count: r.get(13)?,
                        copy_history_json: r.get(14)?,
                        added_date: r.get(15)?,
                        attachments: Vec::new(),
                    })
                })?;
                for row in rows {
                    posts.push(row?);
                }
            }

            if !posts.is_empty() {
                let placeholders = (1..=posts.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let att_sql = format!(
                    "SELECT id, wall_post_id, att_type, title, ext, url, local_path,
                            sha256, size_bytes, width, height, metadata_json,
                            download_status, error_message
                     FROM wall_attachments
                     WHERE wall_post_id IN ({placeholders})
                     ORDER BY id ASC"
                );
                let att_bind: Vec<SqlValue> =
                    posts.iter().map(|p| SqlValue::Integer(p.id)).collect();
                let mut att_stmt = conn.prepare(&att_sql)?;
                let att_rows =
                    att_stmt.query_map(rusqlite::params_from_iter(att_bind), |r| {
                        Ok(WallAttachmentDto {
                            id: r.get(0)?,
                            wall_post_id: r.get(1)?,
                            att_type: r.get(2)?,
                            title: r.get(3)?,
                            ext: r.get(4)?,
                            url: r.get(5)?,
                            local_path: r.get(6)?,
                            sha256: r.get(7)?,
                            size_bytes: r.get(8)?,
                            width: r.get(9)?,
                            height: r.get(10)?,
                            metadata_json: r.get(11)?,
                            download_status: r.get(12)?,
                            error_message: r.get(13)?,
                        })
                    })?;
                let mut by_post: HashMap<i64, Vec<WallAttachmentDto>> = HashMap::new();
                for r in att_rows {
                    let a = r?;
                    by_post.entry(a.wall_post_id).or_default().push(a);
                }
                for p in &mut posts {
                    if let Some(list) = by_post.remove(&p.id) {
                        p.attachments = list;
                    }
                }
            }

            Ok(posts)
        })
    }

    pub fn export_wall(
        &self,
        source_kind: &str,
        owner_id: Option<i64>,
        format: &str,
        output_path: &Path,
    ) -> Result<ExportResult, AppError> {
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let nonce: u32 = rand::random();
        let tmp = PathBuf::from(format!("{}.{nonce:08x}.part", output_path.display()));
        let mut exported = 0usize;
        let mut offset = 0i64;
        let batch_size = 500i64;

        let file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let mut writer = BufWriter::new(file);

        if format == "html" {
            let heading = if source_kind == "fave" {
                "Закладки ВКонтакте".to_string()
            } else {
                format!("Стена ВКонтакте ({})", owner_id.unwrap_or(0))
            };
            write!(
                writer,
                "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"/><title>{}</title>\
                 <style>body{{font-family:system-ui,sans-serif;max-width:860px;margin:2rem auto;padding:0 1rem;background:#111;color:#eee}}\
                 .post{{border:1px solid #333;border-radius:6px;padding:1rem;margin-bottom:1rem;background:#181818}}\
                 .meta{{color:#999;font-size:12px;margin-bottom:.5rem}}.text{{white-space:pre-wrap;line-height:1.5}}\
                 .att{{font-size:12px;color:#aaa;margin-top:.5rem}}</style></head><body><h1>{}</h1>",
                escape_html(&heading),
                escape_html(&heading)
            )?;
        } else {
            writer.write_all(b"[\n")?;
        }

        loop {
            let batch = self.get_wall_posts(source_kind, owner_id, None, batch_size, offset)?;
            if batch.is_empty() {
                break;
            }
            for post in &batch {
                if format == "html" {
                    writeln!(
                        writer,
                        "<article class=\"post\"><div class=\"meta\"><strong>{}</strong> · {} · ♥ {} · ↻ {} · 👁 {}</div><div class=\"text\">{}</div>",
                        escape_html(&post.author_name),
                        format_ts(post.date),
                        post.likes_count,
                        post.reposts_count,
                        post.views_count,
                        escape_html(&post.text)
                    )?;
                    for att in &post.attachments {
                        writeln!(
                            writer,
                            "<div class=\"att\">[{}] {} {}</div>",
                            escape_html(&att.att_type),
                            escape_html(att.title.as_deref().unwrap_or("")),
                            escape_html(att.local_path.as_deref().unwrap_or(""))
                        )?;
                    }
                    writeln!(writer, "</article>")?;
                } else {
                    if exported > 0 {
                        writer.write_all(b",\n")?;
                    }
                    let json_str = serde_json::to_string_pretty(post)
                        .map_err(|e| AppError::Other(e.to_string()))?;
                    writer.write_all(json_str.as_bytes())?;
                }
                exported += 1;
            }
            offset += batch.len() as i64;
            if (batch.len() as i64) < batch_size {
                break;
            }
        }

        if format == "html" {
            writer.write_all(b"</body></html>")?;
        } else {
            writer.write_all(b"\n]\n")?;
        }
        writer.flush()?;
        drop(writer);
        fs::rename(&tmp, output_path)?;

        Ok(ExportResult {
            path: output_path.to_string_lossy().to_string(),
            items_exported: exported,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn stores_wall_posts_bookmarks_and_exports() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_wall_source("wall", -12345, "Тестовое сообщество", Some("testclub"), None)
            .unwrap();
        db.upsert_wall_source("fave", 0, "Закладки", None, None)
            .unwrap();

        let pending = db
            .upsert_wall_posts_batch(
                &[
                    WallPostInput {
                        source_kind: "wall".into(),
                        owner_id: -12345,
                        post_id: 101,
                        from_id: -12345,
                        author_name: "Тестовое сообщество".into(),
                        date: 1_700_001_000,
                        text: "Важный анонс релиза".into(),
                        url: Some("https://vk.com/wall-12345_101".into()),
                        item_type: "post".into(),
                        likes_count: 42,
                        reposts_count: 5,
                        comments_count: 3,
                        views_count: 500,
                        copy_history_json: None,
                        added_date: None,
                        attachments: vec![WallAttachmentInput {
                            att_key: "photo_0_-12345_77".into(),
                            att_type: "photo".into(),
                            title: None,
                            ext: Some("jpg".into()),
                            url: Some("https://sun9-1.userapi.com/wall_photo.jpg".into()),
                            width: Some(1280),
                            height: Some(720),
                            metadata_json: None,
                            download_status: "pending".into(),
                        }],
                    },
                    WallPostInput {
                        source_kind: "fave".into(),
                        owner_id: 0,
                        post_id: 9001,
                        from_id: 777,
                        author_name: "Автор".into(),
                        date: 1_700_002_000,
                        text: "Сохранённая статья".into(),
                        url: Some("https://example.com/article".into()),
                        item_type: "link".into(),
                        likes_count: 0,
                        reposts_count: 0,
                        comments_count: 0,
                        views_count: 0,
                        copy_history_json: None,
                        added_date: Some(1_700_003_000),
                        attachments: vec![],
                    },
                ],
                false,
            )
            .unwrap();
        assert_eq!(pending.len(), 1);

        db.mark_wall_attachment_downloaded(
            pending[0].id,
            "wall/wall_-12345/post_101/1_photo.jpg",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            12345,
            Some("jpg"),
        )
        .unwrap();
        db.update_wall_source_stats("wall", -12345).unwrap();
        db.update_wall_source_stats("fave", 0).unwrap();

        let sources = db.list_wall_sources().unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_kind, "fave");
        assert_eq!(sources[1].downloaded_attachments, 1);

        let posts = db
            .get_wall_posts("wall", Some(-12345), Some("АНОНС"), 50, 0)
            .unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].attachments.len(), 1);
        assert_eq!(posts[0].attachments[0].download_status, "downloaded");

        let dir = tempdir().unwrap();
        let html = dir.path().join("wall.html");
        let res = db.export_wall("wall", Some(-12345), "html", &html).unwrap();
        assert_eq!(res.items_exported, 1);
        assert!(fs::read_to_string(html).unwrap().contains("Важный анонс релиза"));
    }
}
