use crate::auth::AuthManager;
use crate::db::Database;
use crate::settings::AppSettings;
use crate::sync::engine::{
    AlbumSyncTarget, StartAlbumSyncRequest, StartSyncRequest, SyncEngine,
};
use crate::vk::client::VkApiClient;
use chrono::Utc;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoSyncStatusDto {
    pub enabled: bool,
    pub interval_min: u32,
    pub include_albums: bool,
    pub running: bool,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub last_result: Option<String>,
}

#[derive(Clone)]
pub struct AutoSyncScheduler {
    status: Arc<Mutex<AutoSyncStatusDto>>,
    notify: Arc<Notify>,
    manual_trigger: Arc<AtomicBool>,
    cancel: CancellationToken,
}

impl Default for AutoSyncScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoSyncScheduler {
    pub fn new() -> Self {
        Self {
            status: Arc::new(Mutex::new(AutoSyncStatusDto {
                enabled: false,
                interval_min: 60,
                include_albums: false,
                running: false,
                last_run_at: None,
                next_run_at: None,
                last_result: None,
            })),
            notify: Arc::new(Notify::new()),
            manual_trigger: Arc::new(AtomicBool::new(false)),
            cancel: CancellationToken::new(),
        }
    }

    pub async fn status(&self) -> AutoSyncStatusDto {
        self.status.lock().await.clone()
    }

    pub fn notify_settings_changed(&self) {
        self.notify.notify_one();
    }

    pub fn trigger_now(&self) {
        self.manual_trigger.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub fn stop(&self) {
        self.cancel.cancel();
        self.notify.notify_waiters();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &self,
        app: AppHandle,
        settings_lock: Arc<RwLock<AppSettings>>,
        db_lock: Arc<RwLock<Database>>,
        auth: AuthManager,
        vk: VkApiClient,
        sync: SyncEngine,
    ) {
        let sched = self.clone();
        tauri::async_runtime::spawn(async move {
            sched
                .run_loop(app, settings_lock, db_lock, auth, vk, sync)
                .await;
        });
    }

    async fn run_loop(
        &self,
        app: AppHandle,
        settings_lock: Arc<RwLock<AppSettings>>,
        db_lock: Arc<RwLock<Database>>,
        auth: AuthManager,
        vk: VkApiClient,
        sync: SyncEngine,
    ) {
        loop {
            if self.cancel.is_cancelled() {
                break;
            }

            let settings = match settings_lock.read() {
                Ok(g) => g.clone(),
                Err(_) => break,
            };

            let manual = self.manual_trigger.swap(false, Ordering::SeqCst);
            let now = Utc::now().timestamp();
            let interval_secs = i64::from(settings.auto_sync_interval_min.clamp(5, 1440)) * 60;

            let should_run_now = {
                let mut st = self.status.lock().await;
                st.enabled = settings.auto_sync_enabled;
                st.interval_min = settings.auto_sync_interval_min;
                st.include_albums = settings.auto_sync_include_albums;

                if manual {
                    true
                } else if settings.auto_sync_enabled {
                    match st.next_run_at {
                        Some(next_ts) if now >= next_ts => true,
                        Some(_) => false,
                        None => {
                            st.next_run_at = Some(now + interval_secs);
                            let _ = app.emit("autosync:status", st.clone());
                            false
                        }
                    }
                } else {
                    st.next_run_at = None;
                    let _ = app.emit("autosync:status", st.clone());
                    false
                }
            };

            if should_run_now {
                self.execute_cycle(&app, &settings, &db_lock, &auth, &vk, &sync)
                    .await;
                let next_ts = if settings.auto_sync_enabled {
                    Some(Utc::now().timestamp() + interval_secs)
                } else {
                    None
                };
                let mut st = self.status.lock().await;
                st.running = false;
                st.last_run_at = Some(Utc::now().timestamp());
                st.next_run_at = next_ts;
                let _ = app.emit("autosync:status", st.clone());
                continue;
            }

            let wait_secs = {
                let st = self.status.lock().await;
                if let Some(next_ts) = st.next_run_at {
                    (next_ts - Utc::now().timestamp()).clamp(1, 30) as u64
                } else {
                    60
                }
            };

            tokio::select! {
                _ = self.cancel.cancelled() => break,
                _ = self.notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(wait_secs)) => {},
            }
        }
    }

    async fn execute_cycle(
        &self,
        app: &AppHandle,
        settings: &AppSettings,
        db_lock: &Arc<RwLock<Database>>,
        auth: &AuthManager,
        vk: &VkApiClient,
        sync: &SyncEngine,
    ) {
        {
            let mut st = self.status.lock().await;
            st.running = true;
            let _ = app.emit("autosync:status", st.clone());
        }

        if auth.get_token().await.is_err() {
            let mut st = self.status.lock().await;
            st.last_result = Some("Пропущено: не выполнен вход в аккаунт ВКонтакте".into());
            return;
        }

        let cur = sync.status().await;
        if matches!(cur.state.as_str(), "running" | "paused" | "stopping") {
            let mut st = self.status.lock().await;
            st.last_result = Some("Пропущено: уже выполняется другая синхронизация".into());
            return;
        }

        let db_opt = db_lock.read().ok().map(|g| g.clone());
        let Some(db) = db_opt else {
            let mut st = self.status.lock().await;
            st.last_result = Some("Ошибка доступа к базе данных".into());
            return;
        };

        let peers = db.list_peers().unwrap_or_default();
        let peer_ids: Vec<i64> = peers.into_iter().map(|p| p.peer_id).collect();
        let mut summary_parts = Vec::new();
        let mut aborted_state: Option<String> = None;

        if !peer_ids.is_empty() {
            let count = peer_ids.len();
            let req = StartSyncRequest {
                peer_ids,
                enabled_media_types: settings.enabled_media_types.clone(),
                full_rescan: false,
            };
            match sync
                .start(
                    app.clone(),
                    auth.clone(),
                    vk.clone(),
                    db.clone(),
                    settings.clone(),
                    req,
                )
                .await
            {
                Ok(()) => {
                    let final_state = self.wait_sync_idle(sync).await;
                    if final_state == "completed" {
                        summary_parts.push(format!("диалогов: {count}"));
                    } else {
                        aborted_state = Some(final_state);
                    }
                }
                Err(e) => {
                    aborted_state = Some(format!("ошибка диалогов: {e}"));
                }
            }
        }

        if aborted_state.is_none() && settings.auto_sync_include_albums && !self.cancel.is_cancelled() {
            let albums = db.list_archived_albums().unwrap_or_default();
            if !albums.is_empty() {
                let mut by_owner: BTreeMap<i64, (String, Vec<AlbumSyncTarget>)> = BTreeMap::new();
                for al in albums {
                    let entry = by_owner
                        .entry(al.owner_id)
                        .or_insert_with(|| (al.owner_name.clone(), Vec::new()));
                    entry.1.push(AlbumSyncTarget {
                        album_id: al.album_id,
                        title: al.title,
                        description: al.description,
                        size: al.size,
                        cover_url: al.cover_url,
                    });
                }
                let mut synced_albums = 0usize;
                for (owner_id, (owner_name, list)) in by_owner {
                    if self.cancel.is_cancelled() {
                        break;
                    }
                    let count = list.len();
                    let req = StartAlbumSyncRequest {
                        owner_id,
                        owner_name,
                        albums: list,
                        full_rescan: false,
                    };
                    if sync
                        .start_albums(
                            app.clone(),
                            auth.clone(),
                            vk.clone(),
                            db.clone(),
                            settings.clone(),
                            req,
                        )
                        .await
                        .is_ok()
                    {
                        let st = self.wait_sync_idle(sync).await;
                        if st == "completed" {
                            synced_albums += count;
                        } else {
                            aborted_state = Some(st);
                            break;
                        }
                    }
                }
                if synced_albums > 0 {
                    summary_parts.push(format!("альбомов: {synced_albums}"));
                }
            }
        }

        let mut st = self.status.lock().await;
        st.last_result = Some(if let Some(err_state) = aborted_state {
            if err_state == "stopped" {
                "Досинхронизация остановлена".into()
            } else if err_state == "error" {
                "Досинхронизация завершилась с ошибкой (см. журнал)".into()
            } else {
                format!("Досинхронизация не завершена ({err_state})")
            }
        } else if summary_parts.is_empty() {
            "Нет сохранённых диалогов для досинхронизации".into()
        } else {
            format!("Досинхронизация выполнена ({})", summary_parts.join(", "))
        });
    }

    async fn wait_sync_idle(&self, sync: &SyncEngine) -> String {
        loop {
            if self.cancel.is_cancelled() {
                return "stopped".into();
            }
            let st = sync.status().await;
            if !matches!(st.state.as_str(), "running" | "paused" | "stopping") {
                return st.state;
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return "stopped".into(),
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_scheduler_with_default_idle_state() {
        let sched = AutoSyncScheduler::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let st = rt.block_on(sched.status());
        assert!(!st.enabled);
        assert_eq!(st.interval_min, 60);
        assert!(!st.running);
        assert!(st.last_run_at.is_none());
    }
}
