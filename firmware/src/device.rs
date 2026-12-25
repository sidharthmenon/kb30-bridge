//! Hardware side of the board: flash storage, WiFi, BOOT button and the settings page.

use crate::bridge::{self, Engine, Event, StatusField};
use crate::journal::Journal;
use crate::settings::Settings;
use anyhow::{anyhow, Result};
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::gpio::{PinDriver, Pull};
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::hal::reset::restart;
use esp_idf_svc::http::server::{Configuration as HttpConfiguration, EspHttpServer};
use esp_idf_svc::http::Method;
use esp_idf_svc::io::{Read, Write};
use esp_idf_svc::ipv4::{
    ClientConfiguration as IpClient, ClientSettings, Configuration as IpConfiguration, Mask, Subnet,
};
use esp_idf_svc::netif::{EspNetif, NetifConfiguration, NetifStack};
use esp_idf_svc::nvs::{EspDefaultNvs, EspDefaultNvsPartition, EspNvs};
use esp_idf_svc::sys;
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, ClientConfiguration, Configuration as WifiConfiguration,
    EspWifi, PowerSaveMode, WifiDriver,
};
use serde::Deserialize;
use serde_json::json;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Protects the setup hotspot, which only opens on a new board or after holding BOOT.
const HOTSPOT_PASSWORD: &str = "kb30setup";
const BUTTON_HOLD: Duration = Duration::from_secs(5);
const RECONNECT_EVERY: Duration = Duration::from_secs(5);
/// Settings are well under 1 KB; anything much larger is not from our page.
const MAX_BODY: usize = 4096;
const STACK: usize = 12 * 1024;

const KEY_SETTINGS: &str = "settings";
const KEY_OPEN_HOTSPOT: &str = "hotspot";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Everything the settings page needs.
struct App {
    saved: Settings,
    /// Running the setup hotspot instead of the bridge.
    setup: bool,
    store: Mutex<EspDefaultNvs>,
    journal: Mutex<Journal>,
    restart: AtomicBool,
}

impl App {
    fn note(&self, text: &str) {
        self.record(Event::Log { camera: "board".into(), text: text.into(), raw: false });
    }

    fn record(&self, event: Event) {
        if let Event::Log { text, raw: false, .. } = &event {
            log::info!("{text}");
        }
        lock(&self.journal).record(event);
    }
}

pub fn run() -> Result<()> {
    let peripherals = Peripherals::take()?;
    let events = EspSystemEventLoop::take()?;
    let flash = EspDefaultNvsPartition::take()?;
    let store: EspDefaultNvs = EspNvs::new(flash.clone(), "kb30", true)?;

    let saved = load(&store);
    let hotspot_requested = store.get_u8(KEY_OPEN_HOTSPOT)?.is_some();
    if hotspot_requested {
        // One time only: switching the board off and on returns to normal operation.
        store.remove(KEY_OPEN_HOTSPOT)?;
    }
    let app = Arc::new(App {
        setup: hotspot_requested || saved.is_none(),
        saved: saved.unwrap_or_default(),
        store: Mutex::new(store),
        journal: Mutex::default(),
        restart: AtomicBool::new(false),
    });

    let button = PinDriver::input(peripherals.pins.gpio9, Pull::Up)?;
    let mut held_since: Option<Instant> = None;
    // True once BOOT has been held long enough or the page saved new settings.
    let mut must_restart = || {
        if button.is_low() {
            if held_since.get_or_insert_with(Instant::now).elapsed() >= BUTTON_HOLD {
                if let Err(e) = lock(&app.store).set_u8(KEY_OPEN_HOTSPOT, 1) {
                    log::error!("cannot store the hotspot request: {e}");
                }
                return true;
            }
        } else {
            held_since = None;
        }
        app.restart.load(Ordering::Relaxed)
    };

    if app.setup {
        let _wifi = open_hotspot(peripherals.modem, events, flash)?;
        let _server = serve(&app)?;
        while !must_restart() {
            std::thread::sleep(Duration::from_millis(100));
        }
    } else {
        let mut wifi = join_network(&app.saved, peripherals.modem, events, flash)?;
        let _server = serve(&app)?;
        let sink = app.clone();
        let engine = Engine::start(app.saved.bridge.clone(), move |event| sink.record(event));
        // A crash or power dip may have left the camera moving.
        engine.halt();

        let mut was_connected = false;
        let mut tried_at: Option<Instant> = None;
        while !must_restart() {
            let connected = wifi.is_connected().unwrap_or(false);
            if connected != was_connected {
                was_connected = connected;
                if connected {
                    app.note(&format!("WiFi connected, board is at {}", app.saved.ip));
                } else {
                    // The stick may be released while nothing gets through. This stop is
                    // repeated until the camera answers again.
                    engine.halt();
                    app.note("WiFi lost, reconnecting");
                    tried_at = None;
                }
            }
            if !connected && tried_at.is_none_or(|at| at.elapsed() >= RECONNECT_EVERY) {
                tried_at = Some(Instant::now());
                // Fails while an attempt is still running; the next round tries again.
                let _ = wifi.connect();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        engine.stop();
    }
    log::info!("restarting");
    std::thread::sleep(Duration::from_secs(1)); // the page is still waiting for its answer
    restart()
}

fn load(store: &EspDefaultNvs) -> Option<Settings> {
    let size = store.blob_len(KEY_SETTINGS).ok()??;
    let mut buffer = vec![0; size];
    let bytes = store.get_blob(KEY_SETTINGS, &mut buffer).ok()??;
    serde_json::from_slice(bytes).inspect_err(|e| log::error!("saved settings not readable: {e}")).ok()
}

// ---------- WiFi ----------

fn open_hotspot(
    modem: Modem<'static>,
    events: EspSystemEventLoop,
    flash: EspDefaultNvsPartition,
) -> Result<EspWifi<'static>> {
    let mut wifi = EspWifi::new(modem, events, Some(flash))?;
    let mac = wifi.ap_netif().get_mac()?;
    let name = format!("KB30-Bridge-{:02X}{:02X}", mac[4], mac[5]);
    wifi.set_configuration(&WifiConfiguration::AccessPoint(AccessPointConfiguration {
        ssid: name.as_str().try_into().map_err(|_| anyhow!("hotspot name too long"))?,
        password: HOTSPOT_PASSWORD.try_into().map_err(|_| anyhow!("hotspot password too long"))?,
        auth_method: AuthMethod::WPA2Personal,
        ..Default::default()
    }))?;
    wifi.start()?;
    set_transmit_power(Settings::default().tx_power_dbm)?;
    let address = wifi.ap_netif().get_ip_info()?.ip;
    log::info!("setup: join WiFi \"{name}\" with password \"{HOTSPOT_PASSWORD}\", open http://{address}");
    Ok(wifi)
}

/// Prepares and starts WiFi; the caller keeps it connected.
fn join_network(
    settings: &Settings,
    modem: Modem<'static>,
    events: EspSystemEventLoop,
    flash: EspDefaultNvsPartition,
) -> Result<EspWifi<'static>> {
    let address = IpConfiguration::Client(IpClient::Fixed(ClientSettings {
        ip: settings.ip.parse()?,
        subnet: Subnet {
            gateway: settings.gateway.parse().unwrap_or(Ipv4Addr::UNSPECIFIED),
            mask: Mask(settings.prefix()),
        },
        dns: None,
        secondary_dns: None,
    }));
    let mut wifi = EspWifi::wrap_all(
        WifiDriver::new(modem, events, Some(flash))?,
        EspNetif::new_with_conf(&NetifConfiguration {
            ip_configuration: Some(address),
            ..NetifConfiguration::wifi_default_client()
        })?,
        EspNetif::new(NetifStack::Ap)?,
    )?;
    let open = settings.wifi_password.is_empty();
    wifi.set_configuration(&WifiConfiguration::Client(ClientConfiguration {
        ssid: settings.wifi_ssid.as_str().try_into().map_err(|_| anyhow!("WiFi name too long"))?,
        password: settings.wifi_password.as_str().try_into().map_err(|_| anyhow!("WiFi password too long"))?,
        auth_method: if open { AuthMethod::None } else { AuthMethod::WPA2Personal },
        ..Default::default()
    }))?;
    wifi.start()?;
    // Power saving delays incoming packets by up to hundreds of milliseconds.
    wifi.set_power_save(PowerSaveMode::None)?;
    set_transmit_power(settings.tx_power_dbm)?;
    Ok(wifi)
}

/// Only takes effect once WiFi is started.
fn set_transmit_power(dbm: u8) -> Result<()> {
    // Unit is a quarter dBm.
    sys::esp!(unsafe { sys::esp_wifi_set_max_tx_power(dbm as i8 * 4) })?;
    Ok(())
}

fn signal_strength() -> Option<i32> {
    let mut dbm = 0;
    sys::esp!(unsafe { sys::esp_wifi_sta_get_rssi(&mut dbm) }).ok().map(|_| dbm)
}

// ---------- settings page ----------

struct Reply {
    status: u16,
    kind: &'static str,
    body: String,
}

impl Reply {
    fn json(status: u16, body: serde_json::Value) -> Reply {
        Reply { status, kind: "application/json", body: body.to_string() }
    }
    /// Outcome of an action, as the page shows it.
    fn result(outcome: Result<String, String>) -> Reply {
        match outcome {
            Ok(text) => Reply::json(200, json!({ "ok": true, "text": text })),
            Err(text) => Reply::json(400, json!({ "ok": false, "text": text })),
        }
    }
}

fn serve(app: &Arc<App>) -> Result<EspHttpServer<'static>> {
    // The camera test runs on the server's stack.
    let config = HttpConfiguration { stack_size: STACK, max_open_sockets: 4, ..Default::default() };
    let mut server = EspHttpServer::new(&config)?;
    route(&mut server, app, "/", Method::Get, |_, _, _| Reply {
        status: 200,
        kind: "text/html; charset=utf-8",
        body: include_str!("page.html").into(),
    })?;
    route(&mut server, app, "/styles.css", Method::Get, |_, _, _| Reply {
        status: 200,
        kind: "text/css",
        body: include_str!("../../src/styles.css").into(),
    })?;
    route(&mut server, app, "/api/settings", Method::Get, |app, _, _| {
        Reply::json(200, json!({ "setup": app.setup, "settings": app.saved.without_passwords() }))
    })?;
    route(&mut server, app, "/api/state", Method::Get, state)?;
    route(&mut server, app, "/api/settings", Method::Post, |app, _, body| Reply::result(save(app, body)))?;
    route(&mut server, app, "/api/test", Method::Post, |app, _, body| Reply::result(test(app, body)))?;
    Ok(server)
}

/// Registers a handler behind the page login. It gets the request's URI and body.
fn route(
    server: &mut EspHttpServer<'static>,
    app: &Arc<App>,
    path: &str,
    method: Method,
    handler: fn(&App, &str, &[u8]) -> Reply,
) -> Result<()> {
    let app = app.clone();
    server.fn_handler::<anyhow::Error, _>(path, method, move |mut request| {
        let login = request.header("Authorization").map(str::to_string);
        // Setup mode needs no login: it takes physical access, and is the way back in
        // when the page password is forgotten.
        if !app.setup && !app.saved.login_ok(login.as_deref()) {
            if login.is_some() {
                std::thread::sleep(Duration::from_secs(1)); // slows down password guessing
            }
            let ask = [("WWW-Authenticate", "Basic realm=\"KB30 bridge\"")];
            request.into_response(401, None, &ask)?.write_all(b"Login needed")?;
            return Ok(());
        }
        let mut body = Vec::new();
        if method == Method::Post {
            // Other websites cannot send this type here without the browser asking first.
            let is_json = request.header("Content-Type").is_some_and(|t| t.starts_with("application/json"));
            let size = request.header("Content-Length").and_then(|n| n.parse().ok()).unwrap_or(0);
            if !is_json || size > MAX_BODY {
                request.into_status_response(400)?.write_all(b"Bad request")?;
                return Ok(());
            }
            body.resize(size, 0);
            request.read_exact(&mut body).map_err(|e| anyhow!("request body: {e:?}"))?;
        }
        let reply = handler(&app, request.uri(), &body);
        let headers = [("Content-Type", reply.kind), ("Cache-Control", "no-store")];
        request.into_response(reply.status, None, &headers)?.write_all(reply.body.as_bytes())?;
        Ok(())
    })?;
    Ok(())
}

/// `/api/state?after=<last line number seen>&raw=<0|1>`
fn state(app: &App, uri: &str, _: &[u8]) -> Reply {
    let query = uri.split_once('?').map_or("", |(_, query)| query);
    let value = |name: &str| query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='));
    let mut journal = lock(&app.journal);
    journal.keep_raw = value("raw") == Some("1");
    Reply::json(
        200,
        json!({
            "listen": journal.status(StatusField::Listen),
            "kb30": journal.status(StatusField::Kb30),
            "camera": journal.status(StatusField::Camera),
            "signal_dbm": signal_strength(),
            "free_memory": unsafe { sys::esp_get_free_heap_size() },
            "log": journal.since(value("after").and_then(|n| n.parse().ok()).unwrap_or(0)),
        }),
    )
}

fn save(app: &App, body: &[u8]) -> Result<String, String> {
    let form = serde_json::from_slice(body).map_err(|e| format!("Settings not understood: {e}"))?;
    let settings = app.saved.updated(form)?;
    let text = serde_json::to_vec(&settings).map_err(|e| e.to_string())?;
    lock(&app.store).set_blob(KEY_SETTINGS, &text).map_err(|e| format!("Cannot store settings: {e}"))?;
    app.restart.store(true, Ordering::Relaxed);
    Ok(format!("Saved. The board restarts at http://{}", settings.ip))
}

#[derive(Deserialize)]
struct TestForm {
    camera: String,
    user: String,
    password: String,
}

fn test(app: &App, body: &[u8]) -> Result<String, String> {
    if app.setup {
        return Err("Save first; the camera can be tested once the board is on your WiFi".into());
    }
    let form: TestForm = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let password = app.saved.camera_password(&form.camera, &form.user, &form.password);
    bridge::test_camera(&form.camera, &form.user, &password)
}
