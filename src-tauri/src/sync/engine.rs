use crate::auth::AuthManager;
use crate::db::albums::{AlbumPhotoInput, PendingAlbumPhoto};
use crate::db::queries::{PendingDownloadItem, SyncCheckpoint};
use crate::db::wall::{PendingWallAttachment, WallAttachmentInput, WallPostInput};
use crate::db::Database;
use crate::error::{redact_sensitive, AppError};
use crate::settings::AppSettings;
use crate::sync::downloader::{
    build_download_client, download_album_cover_image, download_album_photo_atomic,
    download_attachment_atomic, download_preview_image, download_wall_attachment_atomic,
    validate_download_url,
};
use crate::sync::heic_conv::{convert_heic_to_jpg_atomic, is_heic_file};
use crate::vk::client::{
    extract_users_from_extended, extract_video_download_target, extract_video_preview_url,
    VideoResolvedTarget, VkApiClient,
};
use crate::vk::parser::{parse_message_value, pick_best_photo};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgressEvent {
    pub mode: String,
    pub state: String,
    pub current_peer_id: Option<i64>,
    pub current_peer_title: Option<String>,
    pub peer_index: usize,
    pub peer_total: usize,
    pub messages_synced: i64,
    pub files_queued: i64,
    pub files_downloaded: i64,
    pub files_skipped: i64,
    pub files_failed: i64,
    pub bytes_downloaded: u64,
    pub eta_seconds: Option<u64>,
}

impl SyncProgressEvent {
    fn idle() -> Self {
        Self {
            mode: "dialogs".into(),
            state: "idle".into(),
            current_peer_id: None,
            current_peer_title: None,
            peer_index: 0,
            peer_total: 0,
            messages_synced: 0,
            files_queued: 0,
            files_downloaded: 0,
            files_skipped: 0,
            files_failed: 0,
            bytes_downloaded: 0,
            eta_seconds: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLogEvent {
    pub level: String,
    pub message: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptchaPromptEvent {
    pub sid: String,
    pub img: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSyncRequest {
    pub peer_ids: Vec<i64>,
    pub enabled_media_types: Vec<String>,
    pub full_rescan: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumSyncTarget {
    pub album_id: i64,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub size: i64,
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartAlbumSyncRequest {
    pub owner_id: i64,
    pub owner_name: String,
    pub albums: Vec<AlbumSyncTarget>,
    #[serde(default)]
    pub full_rescan: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartWallSyncRequest {
    /// "wall" or "fave"
    pub mode: String,
    pub owner_input: Option<String>,
    #[serde(default = "default_true_sync")]
    pub download_media: bool,
    pub max_posts: Option<i64>,
    #[serde(default)]
    pub full_rescan: bool,
}

fn default_true_sync() -> bool {
    true
}

type PendingCaptchaSlot = Arc<Mutex<Option<(String, oneshot::Sender<Option<String>>)>>>;

#[derive(Clone)]
pub struct SyncEngine {
    inner: Arc<Mutex<Option<RunningJob>>>,
    last_snapshot: Arc<Mutex<SyncProgressEvent>>,
    pending_captcha: PendingCaptchaSlot,
}

struct RunningJob {
    cancel: CancellationToken,
    pause_tx: watch::Sender<bool>,
}

impl Default for SyncEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncEngine {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            last_snapshot: Arc::new(Mutex::new(SyncProgressEvent::idle())),
            pending_captcha: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn status(&self) -> SyncProgressEvent {
        self.last_snapshot.lock().await.clone()
    }

    pub async fn submit_captcha(&self, sid: String, key: Option<String>) -> Result<(), AppError> {
        let mut guard = self.pending_captcha.lock().await;
        if let Some((expected_sid, tx)) = guard.take() {
            if expected_sid == sid {
                let _ = tx.send(key.filter(|k| !k.trim().is_empty()));
                return Ok(());
            }
            *guard = Some((expected_sid, tx));
        }
        Err(AppError::Other("Нет ожидающей капчи с таким sid".into()))
    }

    pub async fn pause(&self) -> Result<(), AppError> {
        let guard = self.inner.lock().await;
        if let Some(job) = guard.as_ref() {
            let _ = job.pause_tx.send(true);
            let mut snap = self.last_snapshot.lock().await;
            snap.state = "paused".into();
            Ok(())
        } else {
            Err(AppError::Other("Нет активной синхронизации".into()))
        }
    }

    pub async fn resume(&self) -> Result<(), AppError> {
        let guard = self.inner.lock().await;
        if let Some(job) = guard.as_ref() {
            let _ = job.pause_tx.send(false);
            let mut snap = self.last_snapshot.lock().await;
            snap.state = "running".into();
            Ok(())
        } else {
            Err(AppError::Other("Нет активной синхронизации".into()))
        }
    }

    pub async fn stop(&self) {
        if let Some((_, tx)) = self.pending_captcha.lock().await.take() {
            let _ = tx.send(None);
        }
        let guard = self.inner.lock().await;
        if let Some(job) = guard.as_ref() {
            let _ = job.pause_tx.send(false);
            job.cancel.cancel();
            let mut snap = self.last_snapshot.lock().await;
            snap.state = "stopping".into();
        }
    }

    pub async fn start(
        &self,
        app: AppHandle,
        auth: AuthManager,
        vk: VkApiClient,
        db: Database,
        settings: AppSettings,
        req: StartSyncRequest,
    ) -> Result<(), AppError> {
        if req.peer_ids.is_empty() {
            return Err(AppError::Other("Выберите хотя бы один диалог".into()));
        }
        let token = auth.get_token().await?;
        let current_uid = auth.status().await.user_id;

        {
            let mut guard = self.inner.lock().await;
            if guard.is_some() {
                return Err(AppError::Other("Синхронизация уже выполняется".into()));
            }
            let cancel = CancellationToken::new();
            let (pause_tx, pause_rx) = watch::channel(false);
            *guard = Some(RunningJob {
                cancel: cancel.clone(),
                pause_tx,
            });

            {
                let mut snap = self.last_snapshot.lock().await;
                *snap = SyncProgressEvent::idle();
                snap.mode = "dialogs".into();
                snap.state = "running".into();
                snap.peer_total = req.peer_ids.len();
                let _ = app.emit("sync:progress", snap.clone());
            }

            let engine_ref = self.clone();
            tokio::spawn(async move {
                let res = engine_ref
                    .run_pipeline(
                        &app,
                        &vk,
                        &db,
                        &settings,
                        &token,
                        current_uid,
                        req,
                        cancel.clone(),
                        pause_rx,
                    )
                    .await;

                let final_state = match &res {
                    Ok(()) => {
                        if cancel.is_cancelled() {
                            "stopped"
                        } else {
                            "completed"
                        }
                    }
                    Err(AppError::Cancelled) => {
                        emit_log(&app, "info", "Синхронизация остановлена пользователем.");
                        "stopped"
                    }
                    Err(err) => {
                        emit_log(&app, "error", &err.to_string());
                        "error"
                    }
                };

                let mut guard = engine_ref.inner.lock().await;
                *guard = None;
                let mut snap = engine_ref.last_snapshot.lock().await;
                snap.state = final_state.into();
                snap.eta_seconds = None;
                let _ = app.emit("sync:progress", snap.clone());
            });
        }
        Ok(())
    }

    pub async fn start_albums(
        &self,
        app: AppHandle,
        auth: AuthManager,
        vk: VkApiClient,
        db: Database,
        settings: AppSettings,
        req: StartAlbumSyncRequest,
    ) -> Result<(), AppError> {
        if req.albums.is_empty() {
            return Err(AppError::Other("Выберите хотя бы один фотоальбом".into()));
        }
        let token = auth.get_token().await?;

        {
            let mut guard = self.inner.lock().await;
            if guard.is_some() {
                return Err(AppError::Other("Другая загрузка уже выполняется".into()));
            }
            let cancel = CancellationToken::new();
            let (pause_tx, pause_rx) = watch::channel(false);
            *guard = Some(RunningJob {
                cancel: cancel.clone(),
                pause_tx,
            });

            {
                let mut snap = self.last_snapshot.lock().await;
                *snap = SyncProgressEvent::idle();
                snap.mode = "albums".into();
                snap.state = "running".into();
                snap.peer_total = req.albums.len();
                let _ = app.emit("sync:progress", snap.clone());
            }

            let engine_ref = self.clone();
            tokio::spawn(async move {
                let res = engine_ref
                    .run_albums_pipeline(
                        &app,
                        &vk,
                        &db,
                        &settings,
                        &token,
                        req,
                        cancel.clone(),
                        pause_rx,
                    )
                    .await;

                let final_state = match &res {
                    Ok(()) => {
                        if cancel.is_cancelled() {
                            "stopped"
                        } else {
                            "completed"
                        }
                    }
                    Err(AppError::Cancelled) => {
                        emit_log(&app, "info", "Загрузка альбомов остановлена пользователем.");
                        "stopped"
                    }
                    Err(err) => {
                        emit_log(&app, "error", &err.to_string());
                        "error"
                    }
                };

                let mut guard = engine_ref.inner.lock().await;
                *guard = None;
                let mut snap = engine_ref.last_snapshot.lock().await;
                snap.state = final_state.into();
                snap.eta_seconds = None;
                let _ = app.emit("sync:progress", snap.clone());
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_albums_pipeline(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        db: &Database,
        settings: &AppSettings,
        token: &str,
        req: StartAlbumSyncRequest,
        cancel: CancellationToken,
        mut pause_rx: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        let download_client = build_download_client()?;
        let max_bytes = settings.max_file_size_mb * 1024 * 1024;
        let archive_root = settings.archive_root.clone();
        let convert_heic = settings.convert_heic_to_jpg;
        let keep_original_heic = settings.keep_original_heic;
        std::fs::create_dir_all(&archive_root)?;

        let photos_indexed = Arc::new(AtomicI64::new(0));
        let files_queued = Arc::new(AtomicI64::new(0));
        let files_downloaded = Arc::new(AtomicI64::new(0));
        let files_skipped = Arc::new(AtomicI64::new(0));
        let files_failed = Arc::new(AtomicI64::new(0));
        let bytes_downloaded = Arc::new(AtomicU64::new(0));
        let is_paused_atomic = Arc::new(AtomicBool::new(false));
        let active_ms = Arc::new(AtomicU64::new(0));

        let (tx, rx) = mpsc::channel::<PendingAlbumPhoto>(64);
        let shared_rx = Arc::new(Mutex::new(rx));

        let worker_count = settings.download_workers.clamp(1, 8);
        let heic_sem = Arc::new(tokio::sync::Semaphore::new(2));
        let mut worker_handles = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let rx_c = shared_rx.clone();
            let client_c = download_client.clone();
            let root_c = archive_root.clone();
            let db_c = db.clone();
            let app_c = app.clone();
            let cancel_c = cancel.clone();
            let mut pause_c = pause_rx.clone();
            let dl_cnt = files_downloaded.clone();
            let fail_cnt = files_failed.clone();
            let bytes_cnt = bytes_downloaded.clone();
            let heic_sem_c = heic_sem.clone();

            worker_handles.push(tokio::spawn(async move {
                loop {
                    wait_while_paused(&mut pause_c, &cancel_c).await;
                    if cancel_c.is_cancelled() {
                        break;
                    }

                    let item_opt = {
                        let mut guard = rx_c.lock().await;
                        tokio::select! {
                            _ = cancel_c.cancelled() => None,
                            res = guard.recv() => res,
                        }
                    };
                    let Some(item) = item_opt else {
                        break;
                    };

                    match download_album_photo_atomic(&client_c, &root_c, &item, max_bytes, &cancel_c).await {
                        Ok(outcome) => {
                            let mut saved_rel = outcome.relative_path.clone();
                            let mut saved_sha = outcome.sha256.clone();
                            let mut saved_size = outcome.size_bytes;

                            if convert_heic {
                                let full_path = root_c.join(&outcome.relative_path);
                                let hdr = read_header_16(&full_path);
                                if is_heic_file(Some(&outcome.ext), None, &hdr) {
                                    let date_opt = (item.date > 0).then_some(item.date);
                                    if let Ok(_permit) = heic_sem_c.acquire().await {
                                        if let Ok(Ok(conv)) = tokio::task::spawn_blocking(move || {
                                            convert_heic_to_jpg_atomic(&full_path, date_opt, keep_original_heic)
                                        })
                                        .await
                                        {
                                            saved_rel = Path::new(&outcome.relative_path)
                                                .with_extension("jpg")
                                                .to_string_lossy()
                                                .replace('\\', "/");
                                            saved_sha = conv.sha256;
                                            saved_size = conv.size_bytes;
                                        }
                                    }
                                }
                            }

                            let _ = db_c.mark_album_photo_downloaded(
                                item.id,
                                &saved_rel,
                                &saved_sha,
                                saved_size,
                            );
                            dl_cnt.fetch_add(1, Ordering::Relaxed);
                            bytes_cnt.fetch_add(saved_size.max(0) as u64, Ordering::Relaxed);
                        }
                        Err(AppError::Cancelled) => break,
                        Err(err) => {
                            let msg = redact_sensitive(&err.to_string());
                            let _ = db_c.mark_album_photo_failed(item.id, &msg);
                            fail_cnt.fetch_add(1, Ordering::Relaxed);
                            emit_log(
                                &app_c,
                                "warn",
                                &format!("Ошибка фото #{}: {msg}", item.photo_id),
                            );
                        }
                    }
                }
            }));
        }

        let stop_ticker = CancellationToken::new();
        let ticker_handle = {
            let stop_t = stop_ticker.clone();
            let cancel_t = cancel.clone();
            let app_t = app.clone();
            let snap_lock = self.last_snapshot.clone();
            let msg_cnt = photos_indexed.clone();
            let q_cnt = files_queued.clone();
            let dl_cnt = files_downloaded.clone();
            let skip_cnt = files_skipped.clone();
            let fail_cnt = files_failed.clone();
            let bytes_cnt = bytes_downloaded.clone();
            let paused_flag = is_paused_atomic.clone();
            let active_ms_c = active_ms.clone();

            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(250));
                let mut last = Instant::now();
                loop {
                    tokio::select! {
                        _ = stop_t.cancelled() => break,
                        _ = cancel_t.cancelled() => break,
                        _ = tick.tick() => {
                            let now = Instant::now();
                            let dt_ms = now.duration_since(last).as_millis() as u64;
                            last = now;
                            if !paused_flag.load(Ordering::Relaxed) {
                                active_ms_c.fetch_add(dt_ms, Ordering::Relaxed);
                            }

                            let downloaded = dl_cnt.load(Ordering::Relaxed);
                            let queued = q_cnt.load(Ordering::Relaxed);
                            let failed = fail_cnt.load(Ordering::Relaxed);
                            let active_secs = active_ms_c.load(Ordering::Relaxed) as f64 / 1000.0;
                            let done_files = downloaded + failed;
                            let remaining_files = (queued - done_files).max(0);
                            let eta_seconds = if downloaded > 2 && remaining_files > 0 && active_secs > 1.0 {
                                let rate = downloaded as f64 / active_secs;
                                if rate > 0.01 {
                                    Some((remaining_files as f64 / rate) as u64)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                            let mut snap = snap_lock.lock().await;
                            snap.messages_synced = msg_cnt.load(Ordering::Relaxed);
                            snap.files_queued = queued;
                            snap.files_downloaded = downloaded;
                            snap.files_skipped = skip_cnt.load(Ordering::Relaxed);
                            snap.files_failed = failed;
                            snap.bytes_downloaded = bytes_cnt.load(Ordering::Relaxed);
                            snap.eta_seconds = eta_seconds;
                            let _ = app_t.emit("sync:progress", snap.clone());
                        }
                    }
                }
            })
        };

        let mut produce_err: Option<AppError> = None;
        let mut queued_ids: HashSet<i64> = HashSet::new();

        'albums_loop: for (idx, album) in req.albums.iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            {
                let mut snap = self.last_snapshot.lock().await;
                snap.current_peer_id = Some(album.album_id);
                snap.current_peer_title = Some(album.title.clone());
                snap.peer_index = idx + 1;
                let _ = app.emit("sync:progress", snap.clone());
            }

            emit_log(
                app,
                "info",
                &format!(
                    "Альбом {}/{}: «{}» ({})",
                    idx + 1,
                    req.albums.len(),
                    album.title,
                    req.owner_name
                ),
            );

            if let Err(e) = db.upsert_album(
                req.owner_id,
                album.album_id,
                &req.owner_name,
                &album.title,
                &album.description,
                album.size,
                album.cover_url.as_deref(),
            ) {
                produce_err = Some(e);
                break;
            }

            if let Some(cover_url) = album.cover_url.as_deref() {
                if let Ok(cover_rel) = download_album_cover_image(
                    &download_client,
                    &archive_root,
                    req.owner_id,
                    album.album_id,
                    cover_url,
                    &cancel,
                )
                .await
                {
                    let _ = db.mark_album_cover(req.owner_id, album.album_id, &cover_rel);
                }
            }

            let mut offset = 0i64;
            let page_size = 200i64;
            loop {
                if *pause_rx.borrow() {
                    is_paused_atomic.store(true, Ordering::Relaxed);
                    wait_while_paused(&mut pause_rx, &cancel).await;
                    is_paused_atomic.store(false, Ordering::Relaxed);
                }
                if cancel.is_cancelled() {
                    break 'albums_loop;
                }

                let page = match self
                    .get_album_photos_with_captcha(
                        app,
                        vk,
                        token,
                        req.owner_id,
                        album.album_id,
                        offset,
                        page_size,
                        &cancel,
                    )
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        produce_err = Some(e);
                        break 'albums_loop;
                    }
                };

                let total_count = page.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
                let arr = page
                    .get("items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();

                if arr.is_empty() {
                    break;
                }

                let mut batch = Vec::with_capacity(arr.len());
                for photo_val in &arr {
                    let Some(photo_id) = photo_val.get("id").and_then(|v| v.as_i64()) else {
                        continue;
                    };
                    let date = photo_val.get("date").and_then(|v| v.as_i64()).unwrap_or(0);
                    let text = photo_val
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let (url, width, height) = pick_best_photo(photo_val);
                    batch.push(AlbumPhotoInput {
                        owner_id: req.owner_id,
                        album_id: album.album_id,
                        photo_id,
                        date,
                        text,
                        width,
                        height,
                        url,
                    });
                }

                let batch_len = batch.len() as i64;
                let batch_pending = match db.upsert_album_photos_batch(&batch, req.full_rescan) {
                    Ok(p) => p,
                    Err(e) => {
                        produce_err = Some(e);
                        break 'albums_loop;
                    }
                };
                photos_indexed.fetch_add(batch_len, Ordering::Relaxed);

                let pending_count = batch_pending.len() as i64;
                if batch_len > pending_count {
                    files_skipped.fetch_add(batch_len - pending_count, Ordering::Relaxed);
                }
                for p in batch_pending {
                    if queued_ids.insert(p.id) {
                        files_queued.fetch_add(1, Ordering::Relaxed);
                        if tx.send(p).await.is_err() {
                            break 'albums_loop;
                        }
                    }
                }

                offset += arr.len() as i64;
                if offset >= total_count || (arr.len() as i64) < page_size {
                    break;
                }
            }

            let _ = db.mark_album_synced(req.owner_id, album.album_id);
        }

        drop(tx);
        for h in worker_handles {
            let _ = h.await;
        }
        stop_ticker.cancel();
        let _ = ticker_handle.await;

        if let Some(err) = produce_err {
            return Err(err);
        }
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        emit_log(
            app,
            "info",
            &format!(
                "Альбомы сохранены: скачано фото {}, пропущено {}, ошибок {}",
                files_downloaded.load(Ordering::Relaxed),
                files_skipped.load(Ordering::Relaxed),
                files_failed.load(Ordering::Relaxed)
            ),
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_album_photos_with_captcha(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        token: &str,
        owner_id: i64,
        album_id: i64,
        offset: i64,
        count: i64,
        cancel: &CancellationToken,
    ) -> Result<Value, AppError> {
        let mut captcha_ans: Option<(String, String)> = None;
        for _ in 0..3 {
            let cap_ref = captcha_ans.as_ref().map(|(s, k)| (s.as_str(), k.as_str()));
            match vk
                .get_album_photos_page_with_captcha(token, owner_id, album_id, offset, count, cap_ref)
                .await
            {
                Ok(v) => return Ok(v),
                Err(AppError::VkApi {
                    code: 14,
                    captcha_sid: Some(sid),
                    captcha_img: Some(img),
                    ..
                }) => {
                    if let Some(key) = self.prompt_captcha(app, sid.clone(), img, cancel).await? {
                        captcha_ans = Some((sid, key));
                    } else {
                        return Err(AppError::Cancelled);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(AppError::Other("Превышено число попыток ввода капчи".into()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_pipeline(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        db: &Database,
        settings: &AppSettings,
        token: &str,
        current_uid: Option<i64>,
        req: StartSyncRequest,
        cancel: CancellationToken,
        pause_rx: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        let download_client = build_download_client()?;
        let max_bytes = settings.max_file_size_mb * 1024 * 1024;
        let archive_root = settings.archive_root.clone();
        let convert_heic = settings.convert_heic_to_jpg;
        let keep_original_heic = settings.keep_original_heic;
        std::fs::create_dir_all(&archive_root)?;

        let messages_synced = Arc::new(AtomicI64::new(0));
        let files_queued = Arc::new(AtomicI64::new(0));
        let files_downloaded = Arc::new(AtomicI64::new(0));
        let files_skipped = Arc::new(AtomicI64::new(0));
        let files_failed = Arc::new(AtomicI64::new(0));
        let bytes_downloaded = Arc::new(AtomicU64::new(0));
        let is_paused_atomic = Arc::new(AtomicBool::new(false));
        let active_ms = Arc::new(AtomicU64::new(0));

        let (tx, rx) = mpsc::channel::<PendingDownloadItem>(64);
        let shared_rx = Arc::new(Mutex::new(rx));

        let worker_count = settings.download_workers.clamp(1, 8);
        let heic_sem = Arc::new(tokio::sync::Semaphore::new(2));
        let mut worker_handles = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let rx_c = shared_rx.clone();
            let client_c = download_client.clone();
            let root_c = archive_root.clone();
            let db_c = db.clone();
            let app_c = app.clone();
            let cancel_c = cancel.clone();
            let mut pause_c = pause_rx.clone();
            let dl_cnt = files_downloaded.clone();
            let fail_cnt = files_failed.clone();
            let bytes_cnt = bytes_downloaded.clone();
            let heic_sem_c = heic_sem.clone();

            worker_handles.push(tokio::spawn(async move {
                loop {
                    wait_while_paused(&mut pause_c, &cancel_c).await;
                    if cancel_c.is_cancelled() {
                        break;
                    }

                    let item_opt = {
                        let mut guard = rx_c.lock().await;
                        tokio::select! {
                            _ = cancel_c.cancelled() => None,
                            res = guard.recv() => res,
                        }
                    };

                    let Some(item) = item_opt else {
                        break;
                    };

                    if item.att_type == "video" {
                        if let Some(preview_url) = extract_preview_from_meta(item.metadata_json.as_deref()) {
                            if let Ok(prev_rel) = download_preview_image(
                                &client_c,
                                &root_c,
                                item.peer_id,
                                item.attachment_id,
                                &preview_url,
                                &cancel_c,
                            )
                            .await
                            {
                                let _ = db_c.mark_attachment_preview(item.attachment_id, &prev_rel);
                            }
                        }
                    }

                    match download_attachment_atomic(&client_c, &root_c, &item, max_bytes, &cancel_c).await {
                        Ok(outcome) => {
                            let mut handled_as_heic = false;
                            if convert_heic && item.att_type == "doc" {
                                let full_path = root_c.join(&outcome.relative_path);
                                let hdr = read_header_16(&full_path);
                                if is_heic_file(Some(&outcome.ext), item.title.as_deref(), &hdr) {
                                    let date_opt = item.date;
                                    let conv_res = match heic_sem_c.acquire().await {
                                        Ok(_permit) => {
                                            tokio::task::spawn_blocking(move || {
                                                convert_heic_to_jpg_atomic(&full_path, date_opt, keep_original_heic)
                                            })
                                            .await
                                        }
                                        Err(_) => continue,
                                    };

                                    match conv_res {
                                        Ok(Ok(conv)) => {
                                            let rel_jpg = Path::new(&outcome.relative_path)
                                                .with_extension("jpg")
                                                .to_string_lossy()
                                                .replace('\\', "/");

                                            let meta_val = build_heic_meta(
                                                item.metadata_json.as_deref(),
                                                if keep_original_heic {
                                                    Some(&outcome.relative_path)
                                                } else {
                                                    None
                                                },
                                            );

                                            let _ = db_c.update_attachment_converted_heic(
                                                item.attachment_id,
                                                &rel_jpg,
                                                &conv.sha256,
                                                conv.size_bytes,
                                                conv.width,
                                                conv.height,
                                                &meta_val,
                                            );
                                            dl_cnt.fetch_add(1, Ordering::Relaxed);
                                            bytes_cnt.fetch_add(
                                                conv.size_bytes.max(0) as u64,
                                                Ordering::Relaxed,
                                            );
                                            handled_as_heic = true;
                                        }
                                        Ok(Err(e)) => {
                                            emit_log(
                                                &app_c,
                                                "warn",
                                                &format!(
                                                    "Не удалось конвертировать HEIC #{}: {e} (сохранён оригинал)",
                                                    item.attachment_id
                                                ),
                                            );
                                        }
                                        Err(e) => {
                                            emit_log(
                                                &app_c,
                                                "warn",
                                                &format!("Ошибка задачи HEIC #{}: {e}", item.attachment_id),
                                            );
                                        }
                                    }
                                }
                            }

                            if !handled_as_heic {
                                let _ = db_c.mark_attachment_downloaded(
                                    item.attachment_id,
                                    &outcome.relative_path,
                                    &outcome.sha256,
                                    outcome.size_bytes,
                                    Some(&outcome.ext),
                                    outcome.mime_type.as_deref(),
                                );
                                dl_cnt.fetch_add(1, Ordering::Relaxed);
                                bytes_cnt.fetch_add(outcome.size_bytes.max(0) as u64, Ordering::Relaxed);
                            }
                        }
                        Err(AppError::Cancelled) => {
                            break;
                        }
                        Err(err) => {
                            let msg = redact_sensitive(&err.to_string());
                            let _ = db_c.mark_attachment_failed(item.attachment_id, &msg);
                            fail_cnt.fetch_add(1, Ordering::Relaxed);
                            emit_log(
                                &app_c,
                                "warn",
                                &format!("Ошибка вложения #{}: {msg}", item.attachment_id),
                            );
                        }
                    }
                }
            }));
        }

        let stop_ticker = CancellationToken::new();
        let ticker_handle = {
            let stop_t = stop_ticker.clone();
            let cancel_t = cancel.clone();
            let app_t = app.clone();
            let snap_lock = self.last_snapshot.clone();
            let msg_cnt = messages_synced.clone();
            let q_cnt = files_queued.clone();
            let dl_cnt = files_downloaded.clone();
            let skip_cnt = files_skipped.clone();
            let fail_cnt = files_failed.clone();
            let bytes_cnt = bytes_downloaded.clone();
            let paused_flag = is_paused_atomic.clone();
            let active_ms_c = active_ms.clone();

            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(250));
                let mut last = Instant::now();
                loop {
                    tokio::select! {
                        _ = stop_t.cancelled() => break,
                        _ = cancel_t.cancelled() => break,
                        _ = tick.tick() => {
                            let now = Instant::now();
                            let dt_ms = now.duration_since(last).as_millis() as u64;
                            last = now;
                            if !paused_flag.load(Ordering::Relaxed) {
                                active_ms_c.fetch_add(dt_ms, Ordering::Relaxed);
                            }

                            let downloaded = dl_cnt.load(Ordering::Relaxed);
                            let queued = q_cnt.load(Ordering::Relaxed);
                            let failed = fail_cnt.load(Ordering::Relaxed);
                            let active_secs = active_ms_c.load(Ordering::Relaxed) as f64 / 1000.0;
                            let done_files = downloaded + failed;
                            let remaining_files = (queued - done_files).max(0);
                            let eta_seconds = if downloaded > 2 && remaining_files > 0 && active_secs > 1.0 {
                                let rate = downloaded as f64 / active_secs;
                                if rate > 0.01 {
                                    Some((remaining_files as f64 / rate) as u64)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                            let mut snap = snap_lock.lock().await;
                            snap.messages_synced = msg_cnt.load(Ordering::Relaxed);
                            snap.files_queued = queued;
                            snap.files_downloaded = downloaded;
                            snap.files_skipped = skip_cnt.load(Ordering::Relaxed);
                            snap.files_failed = failed;
                            snap.bytes_downloaded = bytes_cnt.load(Ordering::Relaxed);
                            snap.eta_seconds = eta_seconds;
                            let _ = app_t.emit("sync:progress", snap.clone());
                        }
                    }
                }
            })
        };

        let produce_res = self
            .produce_pages(
                app,
                vk,
                db,
                &download_client,
                &archive_root,
                token,
                current_uid,
                &req,
                &cancel,
                &pause_rx,
                &is_paused_atomic,
                &tx,
                &messages_synced,
                &files_queued,
                &files_skipped,
                &files_failed,
            )
            .await;

        drop(tx);
        for h in worker_handles {
            let _ = h.await;
        }
        stop_ticker.cancel();
        let _ = ticker_handle.await;

        produce_res?;

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        emit_log(
            app,
            "info",
            &format!(
                "Синхронизация завершена: сообщений {}, скачано {}, ошибок {}",
                messages_synced.load(Ordering::Relaxed),
                files_downloaded.load(Ordering::Relaxed),
                files_failed.load(Ordering::Relaxed)
            ),
        );
        Ok(())
    }

    async fn prompt_captcha(
        &self,
        app: &AppHandle,
        sid: String,
        img: String,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, AppError> {
        let valid_img = validate_download_url(&img)?.to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending_captcha.lock().await;
            *guard = Some((sid.clone(), tx));
        }
        let _ = app.emit("sync:captcha", CaptchaPromptEvent { sid: sid.clone(), img: valid_img });
        emit_log(app, "warn", "VK запросил ввод капчи. Ожидаю ответ пользователя...");

        let res = tokio::select! {
            _ = cancel.cancelled() => None,
            ans = rx => ans.unwrap_or(None),
        };
        let _ = self.pending_captcha.lock().await.take();
        Ok(res)
    }

    async fn resolve_peer_with_captcha(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        token: &str,
        peer_id: i64,
        cancel: &CancellationToken,
    ) -> Result<crate::db::queries::PeerRecord, AppError> {
        let mut captcha_ans: Option<(String, String)> = None;
        for _ in 0..3 {
            let cap_ref = captcha_ans
                .as_ref()
                .map(|(s, k)| (s.as_str(), k.as_str()));
            match vk.resolve_peer_with_captcha(token, peer_id, cap_ref).await {
                Ok(v) => return Ok(v),
                Err(AppError::VkApi {
                    code: 14,
                    captcha_sid: Some(sid),
                    captcha_img: Some(img),
                    ..
                }) => {
                    if let Some(key) = self.prompt_captcha(app, sid.clone(), img, cancel).await? {
                        captcha_ans = Some((sid, key));
                    } else {
                        return Err(AppError::Cancelled);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(AppError::Other("Превышено число попыток ввода капчи".into()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_history_with_captcha(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        token: &str,
        peer_id: i64,
        offset: i64,
        count: i64,
        start_message_id: Option<i64>,
        cancel: &CancellationToken,
    ) -> Result<Value, AppError> {
        let mut captcha_ans: Option<(String, String)> = None;
        for _ in 0..3 {
            let cap_ref = captcha_ans
                .as_ref()
                .map(|(s, k)| (s.as_str(), k.as_str()));
            match vk
                .get_history_page_with_captcha(
                    token,
                    peer_id,
                    offset,
                    count,
                    start_message_id,
                    cap_ref,
                )
                .await
            {
                Ok(v) => return Ok(v),
                Err(AppError::VkApi {
                    code: 14,
                    captcha_sid: Some(sid),
                    captcha_img: Some(img),
                    ..
                }) => {
                    if let Some(key) = self.prompt_captcha(app, sid.clone(), img, cancel).await? {
                        captcha_ans = Some((sid, key));
                    } else {
                        return Err(AppError::Cancelled);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(AppError::Other("Превышено число попыток ввода капчи".into()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn produce_pages(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        db: &Database,
        download_client: &Client,
        archive_root: &Path,
        token: &str,
        current_uid: Option<i64>,
        req: &StartSyncRequest,
        cancel: &CancellationToken,
        pause_rx: &watch::Receiver<bool>,
        is_paused_atomic: &AtomicBool,
        tx: &mpsc::Sender<PendingDownloadItem>,
        messages_synced: &AtomicI64,
        files_queued: &AtomicI64,
        files_skipped: &AtomicI64,
        files_failed: &AtomicI64,
    ) -> Result<(), AppError> {
        let enabled_set: HashSet<String> = req.enabled_media_types.iter().cloned().collect();
        let mut queued_ids: HashSet<i64> = HashSet::new();
        let peer_total = req.peer_ids.len();
        let mut pause_prod = pause_rx.clone();

        for (idx, &peer_id) in req.peer_ids.iter().enumerate() {
            is_paused_atomic.store(*pause_prod.borrow(), Ordering::Relaxed);
            wait_while_paused(&mut pause_prod, cancel).await;
            if cancel.is_cancelled() {
                break;
            }

            let peer_rec = match self
                .resolve_peer_with_captcha(app, vk, token, peer_id, cancel)
                .await
            {
                Ok(p) => p,
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(e) => {
                    emit_log(app, "error", &format!("peer_id={peer_id}: {e}"));
                    continue;
                }
            };
            let peer_title = peer_rec.title.clone();
            db.upsert_peer(&peer_rec)?;

            {
                let mut snap = self.last_snapshot.lock().await;
                snap.state = "running".into();
                snap.current_peer_id = Some(peer_id);
                snap.current_peer_title = Some(peer_title.clone());
                snap.peer_index = idx + 1;
                snap.peer_total = peer_total;
                let _ = app.emit("sync:progress", snap.clone());
            }

            emit_log(
                app,
                "info",
                &format!("Синхронизация диалога «{peer_title}» (peer_id={peer_id})..."),
            );

            let pending_prev = db.get_pending_attachments(peer_id, &req.enabled_media_types)?;
            self.resolve_and_enqueue_items(
                app,
                vk,
                db,
                download_client,
                archive_root,
                token,
                pending_prev,
                &enabled_set,
                &mut queued_ids,
                tx,
                files_queued,
                files_skipped,
                files_failed,
                cancel,
            )
            .await?;

            let checkpoint = db.get_checkpoint(peer_id)?;
            let known_newest = if req.full_rescan {
                None
            } else {
                checkpoint.as_ref().and_then(|c| c.newest_vk_id)
            };
            let mut max_seen_id: Option<i64> = checkpoint.as_ref().and_then(|c| c.newest_vk_id);
            let mut min_seen_id: Option<i64> = checkpoint.as_ref().and_then(|c| c.oldest_vk_id);
            let mut fully_backfilled = if req.full_rescan {
                false
            } else {
                checkpoint.as_ref().is_some_and(|c| c.fully_backfilled)
            };

            let mut offset = 0i64;
            let mut hit_known = false;
            loop {
                is_paused_atomic.store(*pause_prod.borrow(), Ordering::Relaxed);
                wait_while_paused(&mut pause_prod, cancel).await;
                if cancel.is_cancelled() {
                    break;
                }

                let page = self
                    .get_history_with_captcha(app, vk, token, peer_id, offset, 200, None, cancel)
                    .await?;
                let users = extract_users_from_extended(&page);
                db.upsert_users(&users)?;

                let Some(items) = page.get("items").and_then(|v| v.as_array()) else {
                    if !hit_known {
                        fully_backfilled = true;
                    }
                    break;
                };
                if items.is_empty() {
                    if !hit_known {
                        fully_backfilled = true;
                    }
                    break;
                }

                let mut parsed_batch = Vec::with_capacity(items.len());
                for item in items {
                    if let Some(msg) = parse_message_value(peer_id, item, current_uid) {
                        if let Some(kn) = known_newest {
                            if msg.vk_message_id <= kn {
                                hit_known = true;
                                continue;
                            }
                        }
                        max_seen_id = Some(max_seen_id.map_or(msg.vk_message_id, |m| m.max(msg.vk_message_id)));
                        min_seen_id = Some(min_seen_id.map_or(msg.vk_message_id, |m| m.min(msg.vk_message_id)));
                        parsed_batch.push(msg);
                    }
                }

                if !parsed_batch.is_empty() {
                    let count = parsed_batch.len() as i64;
                    let newly_pending = db.upsert_messages_batch(&parsed_batch)?;
                    messages_synced.fetch_add(count, Ordering::Relaxed);
                    self.resolve_and_enqueue_items(
                        app,
                        vk,
                        db,
                        download_client,
                        archive_root,
                        token,
                        newly_pending,
                        &enabled_set,
                        &mut queued_ids,
                        tx,
                        files_queued,
                        files_skipped,
                        files_failed,
                        cancel,
                    )
                    .await?;
                }

                let end_reached = items.len() < 200 && !hit_known;
                if end_reached {
                    fully_backfilled = true;
                }
                db.save_checkpoint(&SyncCheckpoint {
                    peer_id,
                    newest_vk_id: max_seen_id,
                    oldest_vk_id: min_seen_id,
                    fully_backfilled,
                    updated_at: chrono::Utc::now().timestamp(),
                })?;

                if hit_known || items.len() < 200 {
                    break;
                }
                offset += items.len() as i64;
            }

            while !fully_backfilled && !cancel.is_cancelled() {
                let Some(cursor_id) = min_seen_id else {
                    break;
                };
                is_paused_atomic.store(*pause_prod.borrow(), Ordering::Relaxed);
                wait_while_paused(&mut pause_prod, cancel).await;
                if cancel.is_cancelled() {
                    break;
                }

                let page = self
                    .get_history_with_captcha(
                        app,
                        vk,
                        token,
                        peer_id,
                        1,
                        200,
                        Some(cursor_id),
                        cancel,
                    )
                    .await?;
                let users = extract_users_from_extended(&page);
                db.upsert_users(&users)?;

                let Some(items) = page.get("items").and_then(|v| v.as_array()) else {
                    fully_backfilled = true;
                    break;
                };
                if items.is_empty() {
                    fully_backfilled = true;
                    break;
                }

                let mut parsed_batch = Vec::with_capacity(items.len());
                for item in items {
                    if let Some(msg) = parse_message_value(peer_id, item, current_uid) {
                        min_seen_id = Some(min_seen_id.map_or(msg.vk_message_id, |m| m.min(msg.vk_message_id)));
                        parsed_batch.push(msg);
                    }
                }

                if !parsed_batch.is_empty() {
                    let count = parsed_batch.len() as i64;
                    let newly_pending = db.upsert_messages_batch(&parsed_batch)?;
                    messages_synced.fetch_add(count, Ordering::Relaxed);
                    self.resolve_and_enqueue_items(
                        app,
                        vk,
                        db,
                        download_client,
                        archive_root,
                        token,
                        newly_pending,
                        &enabled_set,
                        &mut queued_ids,
                        tx,
                        files_queued,
                        files_skipped,
                        files_failed,
                        cancel,
                    )
                    .await?;
                }

                if items.len() < 200 {
                    fully_backfilled = true;
                }
                db.save_checkpoint(&SyncCheckpoint {
                    peer_id,
                    newest_vk_id: max_seen_id,
                    oldest_vk_id: min_seen_id,
                    fully_backfilled,
                    updated_at: chrono::Utc::now().timestamp(),
                })?;
            }

            if !cancel.is_cancelled() {
                let mut updated_peer = peer_rec;
                updated_peer.last_synced_at = Some(chrono::Utc::now().timestamp());
                db.upsert_peer(&updated_peer)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_and_enqueue_items(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        db: &Database,
        download_client: &Client,
        archive_root: &Path,
        token: &str,
        items: Vec<PendingDownloadItem>,
        enabled_set: &HashSet<String>,
        queued_ids: &mut HashSet<i64>,
        tx: &mpsc::Sender<PendingDownloadItem>,
        files_queued: &AtomicI64,
        files_skipped: &AtomicI64,
        files_failed: &AtomicI64,
        cancel: &CancellationToken,
    ) -> Result<(), AppError> {
        let mut ready_items = Vec::new();
        let mut unresolved_videos = Vec::new();

        for item in items {
            if !enabled_set.contains(&item.att_type) {
                files_skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if item.att_type == "video"
                && item.vk_owner_id.is_some()
                && item.vk_media_id.is_some()
            {
                unresolved_videos.push(item);
            } else {
                ready_items.push(item);
            }
        }

        // Batch-resolve video URLs via video.get (up to 100 per call)
        for chunk in unresolved_videos.chunks(100) {
            if cancel.is_cancelled() {
                break;
            }
            let mut specs = Vec::new();
            for v in chunk {
                if let (Some(oid), Some(vid)) = (v.vk_owner_id, v.vk_media_id) {
                    if let Some(ak) = v.vk_access_key.as_deref().filter(|s| !s.is_empty()) {
                        specs.push(format!("{oid}_{vid}_{ak}"));
                    } else {
                        specs.push(format!("{oid}_{vid}"));
                    }
                }
            }
            let batch_outcome: Result<HashMap<(i64, i64), Value>, String> = if !specs.is_empty() {
                let mut captcha_ans: Option<(String, String)> = None;
                let mut list_res: Option<Result<Vec<Value>, AppError>> = None;
                for _ in 0..3 {
                    let cap_ref = captcha_ans
                        .as_ref()
                        .map(|(s, k)| (s.as_str(), k.as_str()));
                    match vk.get_videos_batch(token, &specs, cap_ref).await {
                        Ok(arr) => {
                            list_res = Some(Ok(arr));
                            break;
                        }
                        Err(AppError::VkApi {
                            code: 14,
                            captcha_sid: Some(sid),
                            captcha_img: Some(img),
                            ..
                        }) => {
                            if let Some(key) =
                                self.prompt_captcha(app, sid.clone(), img, cancel).await?
                            {
                                captcha_ans = Some((sid, key));
                            } else {
                                return Err(AppError::Cancelled);
                            }
                        }
                        Err(e) => {
                            list_res = Some(Err(e));
                            break;
                        }
                    }
                }

                match list_res.unwrap_or_else(|| {
                    Err(AppError::Other("Превышено число попыток ввода капчи".into()))
                }) {
                    Ok(arr) => {
                        let mut map: HashMap<(i64, i64), Value> = HashMap::new();
                        for v in arr {
                            if let (Some(o), Some(id)) = (
                                v.get("owner_id").and_then(|x| x.as_i64()),
                                v.get("id").and_then(|x| x.as_i64()),
                            ) {
                                map.insert((o, id), v);
                            }
                        }
                        Ok(map)
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let msg = redact_sensitive(&e.to_string());
                        emit_log(app, "warn", &format!("video.get ошибка: {msg}"));
                        Err(msg)
                    }
                }
            } else {
                Ok(HashMap::new())
            };

            let resolved_map = match batch_outcome {
                Ok(m) => m,
                Err(err_msg) => {
                    for item in chunk {
                        let _ = db.mark_attachment_failed(item.attachment_id, &err_msg);
                        files_failed.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
            };

            for mut item in chunk.iter().cloned() {
                let key = (
                    item.vk_owner_id.unwrap_or(0),
                    item.vk_media_id.unwrap_or(0),
                );
                if let Some(v_val) = resolved_map.get(&key) {
                    let meta_str = v_val.to_string();
                    if let Some(prev_url) = extract_video_preview_url(v_val) {
                        if let Ok(prev_rel) = download_preview_image(
                            download_client,
                            archive_root,
                            item.peer_id,
                            item.attachment_id,
                            &prev_url,
                            cancel,
                        )
                        .await
                        {
                            let _ = db.mark_attachment_preview(item.attachment_id, &prev_rel);
                        }
                    }
                    match extract_video_download_target(v_val) {
                        VideoResolvedTarget::DirectMp4 { url, .. } => {
                            let _ = db.update_attachment_resolved_media(
                                item.attachment_id,
                                Some(&url),
                                Some("mp4"),
                                Some("video/mp4"),
                                "pending",
                                Some(&meta_str),
                            );
                            item.url = Some(url);
                            item.ext = Some("mp4".into());
                            item.metadata_json = Some(meta_str);
                            ready_items.push(item);
                        }
                        VideoResolvedTarget::HlsPlaylist { url } => {
                            let _ = db.update_attachment_resolved_media(
                                item.attachment_id,
                                Some(&url),
                                Some("m3u8"),
                                Some("application/vnd.apple.mpegurl"),
                                "pending",
                                Some(&meta_str),
                            );
                            item.url = Some(url);
                            item.ext = Some("m3u8".into());
                            item.metadata_json = Some(meta_str);
                            ready_items.push(item);
                        }
                        VideoResolvedTarget::ExternalOnly { .. } => {
                            let _ = db.update_attachment_resolved_media(
                                item.attachment_id,
                                None,
                                None,
                                None,
                                "metadata_only",
                                Some(&meta_str),
                            );
                        }
                    }
                } else {
                    let _ = db.update_attachment_resolved_media(
                        item.attachment_id,
                        None,
                        None,
                        None,
                        "metadata_only",
                        None,
                    );
                }
            }
        }

        for item in ready_items {
            if cancel.is_cancelled() {
                break;
            }
            if queued_ids.insert(item.attachment_id) {
                files_queued.fetch_add(1, Ordering::Relaxed);
                if tx.send(item).await.is_err() {
                    break;
                }
            }
        }
        Ok(())
    }

    pub async fn start_repair_missing(
        &self,
        app: AppHandle,
        db: Database,
        settings: AppSettings,
        items: Vec<crate::db::integrity::IntegrityRepairItem>,
    ) -> Result<(), AppError> {
        if items.is_empty() {
            return Err(AppError::Other("Выберите хотя бы один файл для докачки".into()));
        }
        let dialog_ids: Vec<i64> = items
            .iter()
            .filter(|i| i.source_kind == "dialog")
            .map(|i| i.record_id)
            .collect();
        let album_ids: Vec<i64> = items
            .iter()
            .filter(|i| i.source_kind == "album")
            .map(|i| i.record_id)
            .collect();
        let wall_ids: Vec<i64> = items
            .iter()
            .filter(|i| i.source_kind == "wall")
            .map(|i| i.record_id)
            .collect();

        // Acquire lock BEFORE touching DB or starting any repair so concurrent sync cannot corrupt state
        let mut guard = self.inner.lock().await;
        if guard.is_some() {
            return Err(AppError::Other("Другая загрузка уже выполняется".into()));
        }

        // Read tasks without wiping local_path ahead of time; only update DB once download succeeds
        let dialog_tasks: Vec<PendingDownloadItem> = db
            .get_dialog_download_items_by_ids(&dialog_ids)?
            .into_iter()
            .filter(|i| i.url.as_deref().is_some_and(|u| !u.is_empty()))
            .collect();
        let album_tasks: Vec<PendingAlbumPhoto> = db
            .get_album_photo_items_by_ids(&album_ids)?
            .into_iter()
            .filter(|i| i.url.as_deref().is_some_and(|u| !u.is_empty()))
            .collect();
        let wall_tasks: Vec<PendingWallAttachment> = db
            .get_wall_attachment_items_by_ids(&wall_ids)?
            .into_iter()
            .filter(|i| i.url.as_deref().is_some_and(|u| !u.is_empty()))
            .collect();
        let total_tasks = dialog_tasks.len() + album_tasks.len() + wall_tasks.len();
        if total_tasks == 0 {
            return Err(AppError::Other(
                "У выбранных записей нет сохранённых ссылок для прямой докачки — выполните досинхронизацию соответствующего чата или альбома".into(),
            ));
        }

        {
            let cancel = CancellationToken::new();
            let (pause_tx, pause_rx) = watch::channel(false);
            *guard = Some(RunningJob {
                cancel: cancel.clone(),
                pause_tx,
            });

            {
                let mut snap = self.last_snapshot.lock().await;
                *snap = SyncProgressEvent::idle();
                snap.mode = "repair".into();
                snap.state = "running".into();
                snap.files_queued = total_tasks as i64;
                let _ = app.emit("sync:progress", snap.clone());
            }

            let engine_ref = self.clone();
            tokio::spawn(async move {
                let res = engine_ref
                    .run_repair_pipeline(
                        &app,
                        &db,
                        &settings,
                        dialog_tasks,
                        album_tasks,
                        wall_tasks,
                        cancel.clone(),
                        pause_rx,
                    )
                    .await;

                let final_state = match &res {
                    Ok(()) => {
                        if cancel.is_cancelled() {
                            "stopped"
                        } else {
                            "completed"
                        }
                    }
                    Err(AppError::Cancelled) => {
                        emit_log(&app, "info", "Восстановление файлов остановлено.");
                        "stopped"
                    }
                    Err(err) => {
                        emit_log(&app, "error", &err.to_string());
                        "error"
                    }
                };

                let mut guard = engine_ref.inner.lock().await;
                *guard = None;
                let mut snap = engine_ref.last_snapshot.lock().await;
                snap.state = final_state.into();
                snap.eta_seconds = None;
                let _ = app.emit("sync:progress", snap.clone());
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_repair_pipeline(
        &self,
        app: &AppHandle,
        db: &Database,
        settings: &AppSettings,
        dialog_tasks: Vec<PendingDownloadItem>,
        album_tasks: Vec<PendingAlbumPhoto>,
        wall_tasks: Vec<PendingWallAttachment>,
        cancel: CancellationToken,
        mut pause_rx: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        let dl_client = build_download_client()?;
        let max_bytes = settings.max_file_size_mb * 1024 * 1024;
        let total = (dialog_tasks.len() + album_tasks.len() + wall_tasks.len()) as i64;
        let mut downloaded = 0i64;
        let skipped = 0i64;
        let mut failed = 0i64;
        let mut bytes_total = 0u64;

        emit_log(
            app,
            "info",
            &format!("Запущена докачка {total} отсутствующих файлов."),
        );

        for item in dialog_tasks {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            wait_while_paused(&mut pause_rx, &cancel).await;
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }

            if item.url.is_none() {
                let _ = db.mark_attachment_failed(
                    item.attachment_id,
                    "Нет сохранённой ссылки — запустите досинхронизацию диалога",
                );
                failed += 1;
            } else {
                match download_attachment_atomic(
                    &dl_client,
                    &settings.archive_root,
                    &item,
                    max_bytes,
                    &cancel,
                )
                .await
                {
                    Ok(dl) => {
                        bytes_total = bytes_total.saturating_add(dl.size_bytes.max(0) as u64);
                        let _ = db.mark_attachment_downloaded(
                            item.attachment_id,
                            &dl.relative_path,
                            &dl.sha256,
                            dl.size_bytes,
                            Some(dl.ext.as_str()),
                            dl.mime_type.as_deref(),
                        );
                        downloaded += 1;
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let _ = db.mark_attachment_failed(item.attachment_id, &e.to_string());
                        failed += 1;
                    }
                }
            }

            let mut snap = self.last_snapshot.lock().await;
            snap.mode = "repair".into();
            snap.state = "running".into();
            snap.files_queued = total;
            snap.files_downloaded = downloaded;
            snap.files_skipped = skipped;
            snap.files_failed = failed;
            snap.bytes_downloaded = bytes_total;
            let _ = app.emit("sync:progress", snap.clone());
        }

        for photo in album_tasks {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            wait_while_paused(&mut pause_rx, &cancel).await;
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }

            if photo.url.is_none() {
                let _ = db.mark_album_photo_failed(
                    photo.id,
                    "Нет сохранённой ссылки — запустите досинхронизацию альбома",
                );
                failed += 1;
            } else {
                match download_album_photo_atomic(
                    &dl_client,
                    &settings.archive_root,
                    &photo,
                    max_bytes,
                    &cancel,
                )
                .await
                {
                    Ok(dl) => {
                        bytes_total = bytes_total.saturating_add(dl.size_bytes.max(0) as u64);
                        let _ = db.mark_album_photo_downloaded(
                            photo.id,
                            &dl.relative_path,
                            &dl.sha256,
                            dl.size_bytes,
                        );
                        downloaded += 1;
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let _ = db.mark_album_photo_failed(photo.id, &e.to_string());
                        failed += 1;
                    }
                }
            }

            let mut snap = self.last_snapshot.lock().await;
            snap.mode = "repair".into();
            snap.state = "running".into();
            snap.files_queued = total;
            snap.files_downloaded = downloaded;
            snap.files_skipped = skipped;
            snap.files_failed = failed;
            snap.bytes_downloaded = bytes_total;
            let _ = app.emit("sync:progress", snap.clone());
        }

        for watt in wall_tasks {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            wait_while_paused(&mut pause_rx, &cancel).await;
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            if watt.url.is_none() {
                let _ = db.mark_wall_attachment_failed(
                    watt.id,
                    "Нет сохранённой ссылки — запустите досинхронизацию стены/закладок",
                );
                failed += 1;
            } else {
                match download_wall_attachment_atomic(
                    &dl_client,
                    &settings.archive_root,
                    &watt,
                    max_bytes,
                    &cancel,
                )
                .await
                {
                    Ok(dl) => {
                        bytes_total = bytes_total.saturating_add(dl.size_bytes.max(0) as u64);
                        let _ = db.mark_wall_attachment_downloaded(
                            watt.id,
                            &dl.relative_path,
                            &dl.sha256,
                            dl.size_bytes,
                            Some(dl.ext.as_str()),
                        );
                        downloaded += 1;
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let _ = db.mark_wall_attachment_failed(watt.id, &e.to_string());
                        failed += 1;
                    }
                }
            }

            let mut snap = self.last_snapshot.lock().await;
            snap.mode = "repair".into();
            snap.state = "running".into();
            snap.files_queued = total;
            snap.files_downloaded = downloaded;
            snap.files_skipped = skipped;
            snap.files_failed = failed;
            snap.bytes_downloaded = bytes_total;
            let _ = app.emit("sync:progress", snap.clone());
        }

        emit_log(
            app,
            "info",
            &format!(
                "Докачка завершена: загружено {downloaded}, пропущено {skipped}, ошибок {failed}."
            ),
        );
        Ok(())
    }

    pub async fn start_wall(
        &self,
        app: AppHandle,
        auth: AuthManager,
        vk: VkApiClient,
        db: Database,
        settings: AppSettings,
        req: StartWallSyncRequest,
    ) -> Result<(), AppError> {
        let mode = req.mode.trim().to_ascii_lowercase();
        if mode != "wall" && mode != "fave" {
            return Err(AppError::Other(
                "Некорректный режим синхронизации (ожидается wall или fave)".into(),
            ));
        }
        let token = auth.get_token().await?;

        {
            let mut guard = self.inner.lock().await;
            if guard.is_some() {
                return Err(AppError::Other("Другая загрузка уже выполняется".into()));
            }
            let cancel = CancellationToken::new();
            let (pause_tx, pause_rx) = watch::channel(false);
            *guard = Some(RunningJob {
                cancel: cancel.clone(),
                pause_tx,
            });

            {
                let mut snap = self.last_snapshot.lock().await;
                *snap = SyncProgressEvent::idle();
                snap.mode = mode.clone();
                snap.state = "running".into();
                snap.peer_total = 1;
                let _ = app.emit("sync:progress", snap.clone());
            }

            let engine_ref = self.clone();
            tokio::spawn(async move {
                let res = engine_ref
                    .run_wall_pipeline(
                        &app,
                        &vk,
                        &db,
                        &settings,
                        &token,
                        mode,
                        req,
                        cancel.clone(),
                        pause_rx,
                    )
                    .await;

                let final_state = match &res {
                    Ok(()) => {
                        if cancel.is_cancelled() {
                            "stopped"
                        } else {
                            "completed"
                        }
                    }
                    Err(AppError::Cancelled) => {
                        emit_log(&app, "info", "Загрузка стены/закладок остановлена.");
                        "stopped"
                    }
                    Err(err) => {
                        emit_log(&app, "error", &err.to_string());
                        "error"
                    }
                };

                let mut guard = engine_ref.inner.lock().await;
                *guard = None;
                let mut snap = engine_ref.last_snapshot.lock().await;
                snap.state = final_state.into();
                snap.eta_seconds = None;
                let _ = app.emit("sync:progress", snap.clone());
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_wall_pipeline(
        &self,
        app: &AppHandle,
        vk: &VkApiClient,
        db: &Database,
        settings: &AppSettings,
        token: &str,
        mode: String,
        req: StartWallSyncRequest,
        cancel: CancellationToken,
        mut pause_rx: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        let (owner_id, source_title) = if mode == "fave" {
            (0i64, "Закладки ВКонтакте".to_string())
        } else {
            vk.resolve_owner(token, req.owner_input.as_deref()).await?
        };

        db.upsert_wall_source(&mode, owner_id, &source_title, None, None)?;
        emit_log(
            app,
            "info",
            &format!(
                "Начата архивация: {} ({})",
                source_title,
                if mode == "fave" { "закладки" } else { "стена" }
            ),
        );

        let dl_client = build_download_client()?;
        let max_bytes = settings.max_file_size_mb * 1024 * 1024;
        let page_size = 100i64;
        let max_posts = req.max_posts.unwrap_or(i64::MAX).max(1);

        let mut offset = 0i64;
        let mut total_posts = 0i64;
        let mut files_queued = 0i64;
        let mut files_downloaded = 0i64;
        let mut files_failed = 0i64;
        let mut bytes_downloaded = 0u64;

        loop {
            if cancel.is_cancelled() || total_posts >= max_posts {
                break;
            }
            wait_while_paused(&mut pause_rx, &cancel).await;
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }

            let resp = {
                let mut captcha_sol: Option<(String, String)> = None;
                let mut attempts = 0u8;
                loop {
                    let cap_ref = captcha_sol
                        .as_ref()
                        .map(|(s, k)| (s.as_str(), k.as_str()));
                    let call_res = if mode == "fave" {
                        vk.get_fave_page_with_captcha(token, offset, page_size, cap_ref)
                            .await
                    } else {
                        vk.get_wall_page_with_captcha(token, owner_id, offset, page_size, cap_ref)
                            .await
                    };
                    match call_res {
                        Ok(v) => break v,
                        Err(AppError::VkApi {
                            code: 14,
                            captcha_sid: Some(sid),
                            captcha_img: Some(img),
                            ..
                        }) if attempts < 3 => {
                            attempts += 1;
                            if let Some(key) =
                                self.prompt_captcha(app, sid.clone(), img, &cancel).await?
                            {
                                captcha_sol = Some((sid, key));
                                continue;
                            } else {
                                return Err(AppError::Cancelled);
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            };

            let authors = build_author_name_map(&resp);
            let items = resp
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                break;
            }

            let mut parsed_posts = Vec::new();
            for item in &items {
                if total_posts + (parsed_posts.len() as i64) >= max_posts {
                    break;
                }
                let parsed = if mode == "fave" {
                    parse_fave_item_value(item, &authors)
                } else {
                    parse_wall_post_value("wall", owner_id, item, &authors)
                };
                if let Some(p) = parsed {
                    parsed_posts.push(p);
                }
            }

            total_posts += parsed_posts.len() as i64;
            let pending_atts = db.upsert_wall_posts_batch(&parsed_posts, req.full_rescan)?;
            db.update_wall_source_stats(&mode, owner_id)?;

            if req.download_media && !pending_atts.is_empty() {
                files_queued += pending_atts.len() as i64;
                for att in pending_atts {
                    if cancel.is_cancelled() {
                        return Err(AppError::Cancelled);
                    }
                    wait_while_paused(&mut pause_rx, &cancel).await;
                    if cancel.is_cancelled() {
                        return Err(AppError::Cancelled);
                    }
                    match download_wall_attachment_atomic(
                        &dl_client,
                        &settings.archive_root,
                        &att,
                        max_bytes,
                        &cancel,
                    )
                    .await
                    {
                        Ok(dl) => {
                            bytes_downloaded =
                                bytes_downloaded.saturating_add(dl.size_bytes.max(0) as u64);
                            let _ = db.mark_wall_attachment_downloaded(
                                att.id,
                                &dl.relative_path,
                                &dl.sha256,
                                dl.size_bytes,
                                Some(dl.ext.as_str()),
                            );
                            files_downloaded += 1;
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let _ = db.mark_wall_attachment_failed(att.id, &e.to_string());
                            files_failed += 1;
                        }
                    }

                    let mut snap = self.last_snapshot.lock().await;
                    snap.mode = mode.clone();
                    snap.state = "running".into();
                    snap.current_peer_id = Some(owner_id);
                    snap.current_peer_title = Some(source_title.clone());
                    snap.peer_index = 1;
                    snap.peer_total = 1;
                    snap.messages_synced = total_posts;
                    snap.files_queued = files_queued;
                    snap.files_downloaded = files_downloaded;
                    snap.files_failed = files_failed;
                    snap.bytes_downloaded = bytes_downloaded;
                    let _ = app.emit("sync:progress", snap.clone());
                }
            } else {
                let mut snap = self.last_snapshot.lock().await;
                snap.mode = mode.clone();
                snap.state = "running".into();
                snap.current_peer_id = Some(owner_id);
                snap.current_peer_title = Some(source_title.clone());
                snap.peer_index = 1;
                snap.peer_total = 1;
                snap.messages_synced = total_posts;
                snap.files_queued = files_queued;
                snap.files_downloaded = files_downloaded;
                snap.files_failed = files_failed;
                snap.bytes_downloaded = bytes_downloaded;
                let _ = app.emit("sync:progress", snap.clone());
            }

            offset += items.len() as i64;
            if (items.len() as i64) < page_size {
                break;
            }
        }

        db.update_wall_source_stats(&mode, owner_id)?;
        emit_log(
            app,
            "info",
            &format!(
                "Завершено «{source_title}»: записей {total_posts}, скачано файлов {files_downloaded}, ошибок {files_failed}."
            ),
        );
        Ok(())
    }
}

fn build_author_name_map(resp: &Value) -> HashMap<i64, String> {
    let mut map = HashMap::new();
    if let Some(profiles) = resp.get("profiles").and_then(|v| v.as_array()) {
        for p in profiles {
            if let Some(id) = p.get("id").and_then(|v| v.as_i64()) {
                let first = p.get("first_name").and_then(|v| v.as_str()).unwrap_or("");
                let last = p.get("last_name").and_then(|v| v.as_str()).unwrap_or("");
                let full = format!("{first} {last}").trim().to_string();
                if !full.is_empty() {
                    map.insert(id, full);
                }
            }
        }
    }
    if let Some(groups) = resp.get("groups").and_then(|v| v.as_array()) {
        for g in groups {
            if let Some(id) = g.get("id").and_then(|v| v.as_i64()) {
                if let Some(name) = g.get("name").and_then(|v| v.as_str()) {
                    if !name.is_empty() {
                        map.insert(-id, name.to_string());
                    }
                }
            }
        }
    }
    map
}

fn extract_wall_attachments(atts: &[Value]) -> Vec<WallAttachmentInput> {
    let mut out = Vec::new();
    for (idx, att) in atts.iter().enumerate() {
        let kind = att.get("type").and_then(|v| v.as_str()).unwrap_or("other");
        match kind {
            "photo" => {
                if let Some(photo) = att.get("photo") {
                    let pid = photo.get("id").and_then(|v| v.as_i64()).unwrap_or(idx as i64);
                    let oid = photo.get("owner_id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let (url, w, h) = pick_best_photo(photo);
                    let status = if url.is_some() { "pending" } else { "metadata_only" };
                    out.push(WallAttachmentInput {
                        att_key: format!("photo_{idx}_{oid}_{pid}"),
                        att_type: "photo".into(),
                        title: photo
                            .get("text")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string()),
                        ext: Some("jpg".into()),
                        url,
                        width: w,
                        height: h,
                        metadata_json: None,
                        download_status: status.into(),
                    });
                }
            }
            "doc" => {
                if let Some(doc) = att.get("doc") {
                    let did = doc.get("id").and_then(|v| v.as_i64()).unwrap_or(idx as i64);
                    let oid = doc.get("owner_id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let url = doc
                        .get("url")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    let title = doc
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let ext = doc
                        .get("ext")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let status = if url.is_some() { "pending" } else { "metadata_only" };
                    out.push(WallAttachmentInput {
                        att_key: format!("doc_{idx}_{oid}_{did}"),
                        att_type: "doc".into(),
                        title,
                        ext,
                        url,
                        width: None,
                        height: None,
                        metadata_json: None,
                        download_status: status.into(),
                    });
                }
            }
            "link" => {
                if let Some(link) = att.get("link") {
                    let link_url = link
                        .get("url")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let title = link
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    out.push(WallAttachmentInput {
                        att_key: format!("link_{idx}"),
                        att_type: "link".into(),
                        title,
                        ext: None,
                        url: link_url,
                        width: None,
                        height: None,
                        metadata_json: Some(link.to_string()),
                        download_status: "metadata_only".into(),
                    });
                }
            }
            "video" => {
                if let Some(video) = att.get("video") {
                    let vid = video.get("id").and_then(|v| v.as_i64()).unwrap_or(idx as i64);
                    let oid = video.get("owner_id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let title = video
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    out.push(WallAttachmentInput {
                        att_key: format!("video_{idx}_{oid}_{vid}"),
                        att_type: "video".into(),
                        title,
                        ext: None,
                        url: Some(format!("https://vk.com/video{oid}_{vid}")),
                        width: None,
                        height: None,
                        metadata_json: Some(video.to_string()),
                        download_status: "metadata_only".into(),
                    });
                }
            }
            other => {
                if let Some(inner) = att.get(other) {
                    let title = inner
                        .get("title")
                        .or_else(|| inner.get("question"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    out.push(WallAttachmentInput {
                        att_key: format!("{other}_{idx}"),
                        att_type: other.to_string(),
                        title,
                        ext: None,
                        url: None,
                        width: None,
                        height: None,
                        metadata_json: Some(inner.to_string()),
                        download_status: "metadata_only".into(),
                    });
                }
            }
        }
    }
    out
}

fn parse_wall_post_value(
    source_kind: &str,
    default_owner_id: i64,
    item: &Value,
    authors: &HashMap<i64, String>,
) -> Option<WallPostInput> {
    let post_id = item.get("id").and_then(|v| v.as_i64())?;
    let owner_id = item
        .get("owner_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(default_owner_id);
    let from_id = item
        .get("from_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(owner_id);
    let author_name = authors
        .get(&from_id)
        .or_else(|| authors.get(&owner_id))
        .cloned()
        .unwrap_or_else(|| format!("id{from_id}"));
    let date = item.get("date").and_then(|v| v.as_i64()).unwrap_or(0);
    let text = item
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let likes_count = item
        .pointer("/likes/count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let reposts_count = item
        .pointer("/reposts/count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let comments_count = item
        .pointer("/comments/count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let views_count = item
        .pointer("/views/count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let mut atts = item
        .get("attachments")
        .and_then(|v| v.as_array())
        .map(|a| extract_wall_attachments(a))
        .unwrap_or_default();

    let copy_history_json = item.get("copy_history").and_then(|ch| {
        let arr = ch.as_array()?;
        if arr.is_empty() {
            return None;
        }
        // Also collect attachments from reposted posts so photos in reposts are saved
        for (ri, repost) in arr.iter().enumerate() {
            if let Some(ratts) = repost.get("attachments").and_then(|v| v.as_array()) {
                for mut a in extract_wall_attachments(ratts) {
                    a.att_key = format!("repost{ri}_{}", a.att_key);
                    atts.push(a);
                }
            }
        }
        Some(ch.to_string())
    });

    Some(WallPostInput {
        source_kind: source_kind.to_string(),
        owner_id: if source_kind == "fave" { 0 } else { default_owner_id },
        post_id,
        from_id,
        author_name,
        date,
        text,
        url: Some(format!("https://vk.com/wall{owner_id}_{post_id}")),
        item_type: "post".into(),
        likes_count,
        reposts_count,
        comments_count,
        views_count,
        copy_history_json,
        added_date: None,
        attachments: atts,
    })
}

fn deterministic_fave_id(key: &str) -> i64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(key.as_bytes());
    let raw = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    (raw & 0x7FFF_FFFF_FFFF_FFFF) as i64
}

fn parse_fave_item_value(item: &Value, authors: &HashMap<i64, String>) -> Option<WallPostInput> {
    let added_date = item.get("added_date").and_then(|v| v.as_i64());
    let item_type = item
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("post")
        .to_string();

    if item_type == "post" {
        if let Some(post) = item.get("post") {
            let mut parsed = parse_wall_post_value("fave", 0, post, authors)?;
            let real_owner = post.get("owner_id").and_then(|v| v.as_i64()).unwrap_or(0);
            let real_pid = post.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            parsed.post_id = deterministic_fave_id(&format!("post:{real_owner}:{real_pid}"));
            parsed.added_date = added_date;
            return Some(parsed);
        }
    }

    if item_type == "link" {
        if let Some(link) = item.get("link") {
            let title = link
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Ссылка")
                .to_string();
            let desc = link
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let url = link
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let mut text = title.clone();
            if !desc.is_empty() {
                text.push('\n');
                text.push_str(desc);
            }
            let synth_id = deterministic_fave_id(&format!(
                "link:{}:{}",
                url.as_deref().unwrap_or(""),
                title
            ));
            let mut atts = Vec::new();
            if let Some(photo) = link.get("photo") {
                let (purl, w, h) = pick_best_photo(photo);
                if purl.is_some() {
                    atts.push(WallAttachmentInput {
                        att_key: "link_photo_0".into(),
                        att_type: "photo".into(),
                        title: Some(title),
                        ext: Some("jpg".into()),
                        url: purl,
                        width: w,
                        height: h,
                        metadata_json: None,
                        download_status: "pending".into(),
                    });
                }
            }
            return Some(WallPostInput {
                source_kind: "fave".into(),
                owner_id: 0,
                post_id: synth_id,
                from_id: 0,
                author_name: link
                    .get("caption")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Закладка")
                    .to_string(),
                date: added_date.unwrap_or(0),
                text,
                url,
                item_type: "link".into(),
                likes_count: 0,
                reposts_count: 0,
                comments_count: 0,
                views_count: 0,
                copy_history_json: None,
                added_date,
                attachments: atts,
            });
        }
    }

    if let Some(inner) = item.get(&item_type) {
        let oid = inner.get("owner_id").and_then(|v| v.as_i64()).unwrap_or(0);
        let iid = inner
            .get("id")
            .and_then(|v| v.as_i64())
            .or(added_date)
            .unwrap_or(0);
        let title = inner
            .get("title")
            .or_else(|| inner.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let url = inner
            .get("url")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let date = inner
            .get("date")
            .and_then(|v| v.as_i64())
            .or(added_date)
            .unwrap_or(0);
        let author_name = authors
            .get(&oid)
            .cloned()
            .unwrap_or_else(|| item_type.clone());
        return Some(WallPostInput {
            source_kind: "fave".into(),
            owner_id: 0,
            post_id: deterministic_fave_id(&format!("{item_type}:{oid}:{iid}")),
            from_id: oid,
            author_name,
            date,
            text: title,
            url,
            item_type,
            likes_count: 0,
            reposts_count: 0,
            comments_count: 0,
            views_count: 0,
            copy_history_json: None,
            added_date,
            attachments: Vec::new(),
        });
    }

    None
}

fn read_header_16(path: &Path) -> [u8; 16] {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = File::open(path) {
        let _ = f.read(&mut buf);
    }
    buf
}

fn extract_preview_from_meta(meta_json: Option<&str>) -> Option<String> {
    let raw = meta_json?;
    let val: Value = serde_json::from_str(raw).ok()?;
    extract_video_preview_url(&val)
}

fn build_heic_meta(existing_meta: Option<&str>, original_heic_path: Option<&str>) -> String {
    let mut obj = existing_meta
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    if let Some(map) = obj.as_object_mut() {
        map.insert("convertedFromHeic".into(), Value::Bool(true));
        if let Some(orig) = original_heic_path {
            map.insert("originalHeicPath".into(), Value::String(orig.to_string()));
        }
    }
    obj.to_string()
}

async fn wait_while_paused(pause_rx: &mut watch::Receiver<bool>, cancel: &CancellationToken) {
    while *pause_rx.borrow() && !cancel.is_cancelled() {
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = pause_rx.changed() => {
                if res.is_err() {
                    break;
                }
            }
        }
    }
}

fn emit_log(app: &AppHandle, level: &str, message: &str) {
    let _ = app.emit(
        "sync:log",
        SyncLogEvent {
            level: level.to_string(),
            message: redact_sensitive(message),
            timestamp: chrono::Utc::now().timestamp(),
        },
    );
}
