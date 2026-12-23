pub mod auth;
pub mod commands;
pub mod db;
pub mod error;
pub mod importer;
pub mod protocol;
pub mod settings;
pub mod sync;
pub mod updater;
pub mod vk;
pub mod whisper;

use crate::auth::bridge::AuthBridgeManager;
use crate::auth::AuthManager;
use crate::commands::AppState;
use crate::db::Database;
use crate::protocol::handle_archive_protocol;
use crate::settings::load_settings;
use crate::sync::engine::SyncEngine;
use crate::sync::scheduler::AutoSyncScheduler;
use crate::vk::client::VkApiClient;
use crate::whisper::WhisperManager;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, WindowEvent};

pub fn run() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .without_time()
        .init();

    let initial_settings = load_settings();
    let db = Database::open(&initial_settings.db_path())
        .expect("Failed to open archive SQLite database");
    let settings_arc = Arc::new(RwLock::new(initial_settings));
    let db_arc = Arc::new(RwLock::new(db));
    let vk_client = VkApiClient::new().expect("Failed to create VK HTTP client");
    let sync_engine = SyncEngine::new();
    let auth_mgr = AuthManager::new();
    let auth_bridge = AuthBridgeManager::new();
    let scheduler = AutoSyncScheduler::new();
    let whisper = WhisperManager::new();
    let tray_available = Arc::new(AtomicBool::new(false));
    let quitting = Arc::new(AtomicBool::new(false));

    let proto_settings = settings_arc.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .register_asynchronous_uri_scheme_protocol("archive", move |_ctx, request, responder| {
            let s = proto_settings.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let resp = handle_archive_protocol(&s, request);
                responder.respond(resp);
            });
        })
        .manage(AppState {
            settings: settings_arc,
            db: db_arc,
            auth: auth_mgr,
            bridge: auth_bridge,
            vk: vk_client,
            sync: sync_engine,
            scheduler,
            whisper,
            tray_available,
            quitting,
        })
        .setup(|app| {
            let state = app.state::<AppState>();
            state.scheduler.spawn(
                app.handle().clone(),
                state.settings.clone(),
                state.db.clone(),
                state.auth.clone(),
                state.vk.clone(),
                state.sync.clone(),
            );

            let show_i = MenuItem::with_id(app, "show", "Показать VK Archive", true, None::<&str>)?;
            let sync_i =
                MenuItem::with_id(app, "sync_now", "Синхронизировать сейчас", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &sync_i, &quit_i])?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&menu)
                .tooltip("VK Archive")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                    "sync_now" => {
                        let st = app.state::<AppState>();
                        st.scheduler.trigger_now();
                    }
                    "quit" => {
                        let st = app.state::<AppState>();
                        st.quitting.store(true, Ordering::SeqCst);
                        let sync = st.sync.clone();
                        let bridge = st.bridge.clone();
                        let sched = st.scheduler.clone();
                        let whisper = st.whisper.clone();
                        let app_handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            sched.stop();
                            whisper.stop().await;
                            sync.stop().await;
                            bridge.stop().await;
                            app_handle.exit(0);
                        });
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                });

            #[cfg(not(target_os = "macos"))]
            {
                tray_builder = tray_builder.show_menu_on_left_click(false);
            }

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            match tray_builder.build(app) {
                Ok(_) => {
                    state.tray_available.store(true, Ordering::SeqCst);
                }
                Err(err) => {
                    tracing::warn!("System tray unavailable: {err}");
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                let minimize_to_tray = state
                    .settings
                    .read()
                    .map(|s| s.minimize_to_tray)
                    .unwrap_or(false);
                let has_tray = state.tray_available.load(Ordering::SeqCst);
                let is_quitting = state.quitting.load(Ordering::SeqCst);

                if minimize_to_tray && has_tray && !is_quitting {
                    api.prevent_close();
                    let _ = window.hide();
                    return;
                }

                let sync = state.sync.clone();
                let bridge = state.bridge.clone();
                let sched = state.scheduler.clone();
                let whisper = state.whisper.clone();
                tauri::async_runtime::spawn(async move {
                    sched.stop();
                    whisper.stop().await;
                    sync.stop().await;
                    bridge.stop().await;
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::auth_get_status,
            commands::auth_restore_from_keychain,
            commands::auth_login_token,
            commands::auth_check_permissions,
            commands::auth_logout,
            commands::settings_get,
            commands::settings_update,
            commands::autosync_get_status,
            commands::autosync_trigger_now,
            commands::whisper_get_status,
            commands::whisper_download_model,
            commands::whisper_transcribe_start,
            commands::whisper_transcribe_stop,
            commands::archive_open_folder,
            commands::vk_list_conversations,
            commands::vk_resolve_peer,
            commands::vk_list_photo_albums,
            commands::sync_start,
            commands::sync_albums_start,
            commands::sync_wall_start,
            commands::archive_list_wall_sources,
            commands::archive_get_wall_posts,
            commands::archive_export_wall,
            commands::sync_pause,
            commands::sync_resume,
            commands::sync_stop,
            commands::sync_get_status,
            commands::sync_submit_captcha,
            commands::archive_list_peers,
            commands::archive_list_albums,
            commands::archive_get_album_photos,
            commands::archive_find_duplicates,
            commands::archive_resolve_duplicates,
            commands::archive_verify_integrity,
            commands::archive_reset_integrity_items,
            commands::sync_repair_missing,
            commands::archive_get_messages,
            commands::archive_get_message_context,
            commands::archive_search_fts,
            commands::archive_list_voice_messages,
            commands::archive_export_transcripts,
            commands::archive_get_analytics,
            commands::archive_export_dialog,
            commands::import_vk_zip,
            commands::open_external_url,
            commands::auth_start_browser_bridge,
            commands::auth_stop_browser_bridge,
            commands::update_check,
            commands::update_download_and_verify,
            commands::update_launch_installer,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
