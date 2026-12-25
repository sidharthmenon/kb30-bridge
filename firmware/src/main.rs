//! KB30 to Panasonic bridge for one camera, running on an ESP32-C3.
//! The engine is the desktop app's own source, compiled here unchanged.
#![cfg_attr(not(target_os = "espidf"), allow(dead_code))]

#[path = "../../src-tauri/src/bridge.rs"]
mod bridge;
#[path = "../../src-tauri/src/visca.rs"]
mod visca;

#[cfg(target_os = "espidf")]
mod device;
mod journal;
mod settings;

#[cfg(target_os = "espidf")]
fn main() {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();
    if let Err(e) = device::run() {
        log::error!("{e:?}; restarting");
        std::thread::sleep(std::time::Duration::from_secs(5));
        esp_idf_svc::hal::reset::restart();
    }
}

#[cfg(not(target_os = "espidf"))]
fn main() {
    println!("This program runs on an ESP32-C3. On a computer only its tests run: see README.md");
}
