#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use serde_json::{Map, Value};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tollgate_core::{Device, Eero, EventEntry, Schedule};
mod prefs_sync;
use prefs_sync::PrefsSync;

type E<'a> = State<'a, Arc<Eero>>;

fn desktop_scheduler_enabled(e: &Eero) -> bool {
    e.prefs().get("desktop_scheduler_enabled").and_then(Value::as_bool).unwrap_or(true)
}

#[tauri::command]
async fn status(e: E<'_>) -> Result<bool, String> {
    Ok(e.status().await)
}

#[tauri::command]
async fn login(e: E<'_>, user: String) -> Result<(), String> {
    e.login(user).await
}

#[tauri::command]
async fn verify(e: E<'_>, code: String) -> Result<(), String> {
    e.verify(code).await
}

#[tauri::command]
async fn logout(e: E<'_>) -> Result<(), String> {
    e.logout().await;
    Ok(())
}

#[tauri::command]
async fn devices(e: E<'_>) -> Result<Vec<Device>, String> {
    e.list().await
}

#[tauri::command]
async fn device_action(e: E<'_>, mac: String, action: String) -> Result<(), String> {
    e.apply_with_source(&mac, &action, "manual").await
}

#[tauri::command]
async fn pause_for(e: E<'_>, mac: String, minutes: i64) -> Result<(), String> {
    if !desktop_scheduler_enabled(e.inner()) {
        return Err("Timed pauses run on the server. Use the web app instead.".into());
    }
    e.pause_for(mac, minutes).await
}

#[tauri::command]
fn get_schedules(e: E<'_>) -> Vec<Schedule> {
    e.schedules()
}

#[tauri::command]
fn set_schedules(e: E<'_>, items: Vec<Schedule>) -> Result<(), String> {
    e.set_schedules(items)
}

#[tauri::command]
async fn get_server_schedules(sync: State<'_, Arc<PrefsSync>>) -> Result<Vec<Schedule>, String> {
    sync.schedules().await
}

#[tauri::command]
fn get_events(e: E<'_>, limit: Option<usize>) -> Vec<EventEntry> {
    e.events(limit.unwrap_or(200))
}

#[tauri::command]
fn clear_events(e: E<'_>) -> Result<(), String> {
    e.clear_events()
}

#[tauri::command]
async fn get_server_events(sync: State<'_, Arc<PrefsSync>>, limit: Option<usize>) -> Result<Vec<EventEntry>, String> {
    sync.events(limit.unwrap_or(200)).await
}

#[tauri::command]
async fn open_server_web_app(sync: State<'_, Arc<PrefsSync>>) -> Result<(), String> {
    let url = sync.server_url().await?;
    std::process::Command::new("explorer.exe").arg(url).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn get_prefs(e: E<'_>, sync: State<'_, Arc<PrefsSync>>) -> Result<Map<String, Value>, String> {
    let mut prefs = e.prefs();
    sync.merge(&mut prefs).await;
    let sync_status = sync.status().await;
    if sync_status.configured && sync_status.error.is_none() {
        for key in ["nicks", "groups"] {
            let value = prefs.get(key).cloned().unwrap_or(Value::Null);
            if e.prefs().get(key) != Some(&value) { e.set_pref(key, value)?; }
        }
    }
    Ok(prefs)
}

#[tauri::command]
async fn set_pref(e: E<'_>, sync: State<'_, Arc<PrefsSync>>, key: String, value: Value) -> Result<(), String> {
    sync.set(&key, &value).await?;
    e.set_pref(&key, value)
}

#[tauri::command]
async fn prefs_sync_status(sync: State<'_, Arc<PrefsSync>>) -> Result<prefs_sync::Status, String> {
    Ok(sync.status().await)
}

#[tauri::command]
async fn configure_prefs_sync(sync: State<'_, Arc<PrefsSync>>, url: String, password: String) -> Result<(), String> {
    sync.configure(url, password).await
}

#[tauri::command]
async fn disconnect_prefs_sync(sync: State<'_, Arc<PrefsSync>>) -> Result<(), String> {
    sync.disconnect().await
}

fn show(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn tray(app: &tauri::App) -> tauri::Result<()> {
    let auto = CheckMenuItem::with_id(app, "auto", "Start with Windows", true, app.autolaunch().is_enabled().unwrap_or(false), None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&MenuItem::with_id(app, "show", "Show", true, None::<&str>)?, &auto, &MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?],
    )?;
    TrayIconBuilder::new()
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("Tollgate")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, ev| match ev.id.as_ref() {
            "show" => show(app),
            "auto" => {
                let a = app.autolaunch();
                let _ = if a.is_enabled().unwrap_or(false) { a.disable() } else { a.enable() };
                let _ = auto.set_checked(a.is_enabled().unwrap_or(false));
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                show(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .on_window_event(|w, ev| {
            if let WindowEvent::CloseRequested { api, .. } = ev {
                api.prevent_close();
                let _ = w.hide();
            }
        })
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            let sync = Arc::new(PrefsSync::new(dir.join("prefs-sync.json")));
            app.manage(sync);
            let eero = Arc::new(Eero::new(dir));
            app.manage(eero.clone());
            let handle = app.handle().clone();
            let control = eero.clone();
            tauri::async_runtime::spawn(tollgate_core::scheduler_when(eero, move |ev| {
                let _ = handle.emit("schedule-ran", ev);
            }, move || desktop_scheduler_enabled(&control)));
            tray(app)?;
            if !std::env::args().any(|a| a == "--hidden") {
                show(app.handle());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![status, login, verify, logout, devices, device_action, pause_for, get_schedules, set_schedules, get_server_schedules, get_events, clear_events, get_server_events, open_server_web_app, get_prefs, set_pref, prefs_sync_status, configure_prefs_sync, disconnect_prefs_sync])
        .run(tauri::generate_context!())
        .expect("failed to run Tollgate");
}
