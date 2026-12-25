mod bridge;
mod visca;

use bridge::{Config, Engine, Event};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};

#[derive(Default)]
struct Bridge {
    config: Config,
    engine: Option<Engine>,
}

type Shared = Mutex<Bridge>;

fn lock(shared: &Shared) -> MutexGuard<'_, Bridge> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("config.json"))
}

fn load_config(app: &AppHandle) -> Config {
    let Ok(path) = config_path(app) else { return Config::default() };
    let Ok(text) = std::fs::read_to_string(&path) else { return Config::default() };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        // Keep the unreadable file: the next save would otherwise overwrite the camera list.
        let kept = path.with_file_name("config.unreadable.json");
        let _ = std::fs::rename(&path, &kept);
        eprintln!("config not readable ({e}); kept as {}", kept.display());
        Config::default()
    })
}

fn write_config(app: &AppHandle, config: &Config) -> Result<(), String> {
    let path = config_path(app)?;
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    // The file can hold camera passwords: owner-only on Unix. Windows profiles are per-user already.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn start_engine(app: &AppHandle, config: Config) -> Engine {
    println!("bridge starting: {} camera(s), UDP port {}", config.cameras.len(), config.port);
    let handle = app.clone();
    Engine::start(config, move |event| {
        if let Event::Log { camera, text, raw: false } = &event {
            println!("[{camera}] {text}");
        }
        let _ = handle.emit("bridge", event);
    })
}

/// Stops the running engine, if any (blocks until its ports are free). Returns whether one ran.
fn stop_engine(bridge: &mut Bridge) -> bool {
    match bridge.engine.take() {
        Some(engine) => {
            engine.stop();
            true
        }
        None => false,
    }
}

#[tauri::command]
fn get_config(state: State<Shared>) -> Config {
    lock(&state).config.clone()
}

#[tauri::command]
fn is_running(state: State<Shared>) -> bool {
    lock(&state).engine.is_some()
}

/// Validates and stores the settings; a running bridge restarts with them.
#[tauri::command(async)]
fn save_config(app: AppHandle, state: State<Shared>, config: Config) -> Result<(), String> {
    config.validate()?;
    write_config(&app, &config)?;
    let mut bridge = lock(&state);
    bridge.config = config.clone();
    if stop_engine(&mut bridge) {
        bridge.engine = Some(start_engine(&app, config));
    }
    Ok(())
}

#[tauri::command(async)]
fn start_bridge(app: AppHandle, state: State<Shared>) -> Result<(), String> {
    let mut bridge = lock(&state);
    bridge.config.validate()?;
    stop_engine(&mut bridge);
    bridge.engine = Some(start_engine(&app, bridge.config.clone()));
    Ok(())
}

#[tauri::command(async)]
fn stop_bridge(state: State<Shared>) {
    stop_engine(&mut lock(&state));
}

#[tauri::command(async)]
fn test_camera(camera: String, user: String, password: String) -> Result<String, String> {
    bridge::test_camera(&camera, &user, &password)
}

#[derive(Serialize)]
struct LocalIp {
    name: String,
    ip: String,
    netmask: String,
}

/// IPv4 addresses of this computer, for the Listen IP choices and the setup help.
#[tauri::command]
fn list_local_ips() -> Vec<LocalIp> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() => Some(LocalIp {
                name: iface.name,
                ip: v4.ip.to_string(),
                netmask: v4.netmask.to_string(),
            }),
            _ => None,
        })
        .collect()
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(Shared::default())
        .setup(|app| {
            let handle = app.handle().clone();
            lock(&app.state::<Shared>()).config = load_config(&handle);

            let show = MenuItem::with_id(app, "show", "Show window", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let mut tray = TrayIconBuilder::new()
                .tooltip("KB30 Bridge")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_window(app),
                    "quit" => app.exit(0),
                    _ => {}
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            Ok(())
        })
        // Closing the window must not stop camera control: hide it, keep running in the tray.
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            is_running,
            save_config,
            start_bridge,
            stop_bridge,
            test_camera,
            list_local_ips
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // Every way out (tray Quit, Cmd+Q, OS shutdown) halts cameras that are still moving.
            RunEvent::Exit => {
                stop_engine(&mut lock(&app.state::<Shared>()));
            }
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => show_window(app),
            _ => {}
        });
}
