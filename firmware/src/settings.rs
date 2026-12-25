//! What the board remembers: network, page password and the bridge settings.
//! No hardware code, so it is tested on the computer.

use crate::bridge::{CameraCfg, Config};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub wifi_ssid: String,
    /// Empty for an open network.
    pub wifi_password: String,
    /// Fixed address of this board; the KB30 targets it.
    pub ip: String,
    pub netmask: String,
    /// Only needed when the camera or KB30 is in another subnet.
    pub gateway: String,
    /// Not full power (20): measured on a small C3 board, the router never answered it at 20,
    /// while it joined within seconds at 10 from the same spot.
    pub tx_power_dbm: u8,
    pub page_password: String,
    pub bridge: Config,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            wifi_ssid: String::new(),
            wifi_password: String::new(),
            ip: String::new(),
            netmask: "255.255.255.0".into(),
            gateway: String::new(),
            tx_power_dbm: 10,
            page_password: String::new(),
            bridge: Config { cameras: vec![CameraCfg::default()], ..Config::default() },
        }
    }
}

impl Settings {
    /// Settings as shown in the browser: passwords left out.
    pub fn without_passwords(&self) -> Settings {
        let mut shown = self.clone();
        shown.wifi_password.clear();
        shown.page_password.clear();
        for camera in &mut shown.bridge.cameras {
            camera.password.clear();
        }
        shown
    }

    /// Checks settings sent by the browser and fills in what it was not shown.
    pub fn updated(&self, mut new: Settings) -> Result<Settings, String> {
        for address in [&mut new.ip, &mut new.netmask, &mut new.gateway] {
            *address = address.trim().to_string();
        }
        if new.wifi_password.is_empty() && new.wifi_ssid == self.wifi_ssid {
            new.wifi_password = self.wifi_password.clone();
        }
        if new.page_password.is_empty() {
            new.page_password = self.page_password.clone();
        }
        new.bridge.cameras.truncate(1);
        let camera = new.bridge.cameras.first_mut().ok_or("A camera is needed")?;
        camera.listen = "0.0.0.0".into(); // every address of this board, and it has only one
        camera.enabled = true;
        camera.password = self.camera_password(&camera.camera, &camera.user, &camera.password);
        new.validate()?;
        Ok(new)
    }

    fn validate(&self) -> Result<(), String> {
        if !(1..=32).contains(&self.wifi_ssid.len()) {
            return Err("WiFi name must have 1 to 32 characters".into());
        }
        if !self.wifi_password.is_empty() && !(8..=63).contains(&self.wifi_password.len()) {
            return Err("WiFi password must have 8 to 63 characters, or none for an open network".into());
        }
        let mask = parse_ip("Subnet mask", &self.netmask)?.to_bits();
        if mask.leading_ones() + mask.trailing_zeros() != 32 || !(1..=30).contains(&mask.leading_ones()) {
            return Err(format!("Subnet mask \"{}\" is not valid", self.netmask));
        }
        let ip = parse_ip("Board IP", &self.ip)?;
        let host = ip.to_bits() & !mask;
        if host == 0 || host == !mask || ip.is_loopback() || ip.is_multicast() {
            return Err(format!("Board IP {ip} cannot be used by a device"));
        }
        if !self.gateway.is_empty() {
            let gateway = parse_ip("Gateway", &self.gateway)?;
            if gateway == ip || gateway.to_bits() & mask != ip.to_bits() & mask {
                return Err(format!("Gateway {gateway} must be another address in the board's subnet"));
            }
        }
        if !(2..=20).contains(&self.tx_power_dbm) {
            return Err("WiFi transmit power must be between 2 and 20 dBm".into());
        }
        if self.page_password.len() < 8 {
            return Err("Page password must have at least 8 characters".into());
        }
        self.bridge.validate()?;
        if self.bridge.cameras.iter().any(|c| c.camera.trim().split(':').next() == Some(&self.ip)) {
            return Err(format!("Board IP {ip} is the camera's address; the board needs its own"));
        }
        Ok(())
    }

    /// Number of leading one bits in the subnet mask.
    pub fn prefix(&self) -> u8 {
        self.netmask.parse::<Ipv4Addr>().map_or(24, |mask| mask.to_bits().leading_ones() as u8)
    }

    /// Password to use for a camera entered in the browser. The saved one is used only for the
    /// camera and user it was saved for, so the page cannot send it to another address.
    pub fn camera_password(&self, camera: &str, user: &str, typed: &str) -> String {
        if !typed.is_empty() {
            return typed.to_string();
        }
        let saved = self.bridge.cameras.first();
        saved
            .filter(|c| c.camera.trim() == camera.trim() && c.user == user)
            .map_or(String::new(), |c| c.password.clone())
    }

    /// Checks an HTTP `Authorization` header against the page password. Any user name will do.
    pub fn login_ok(&self, authorization: Option<&str>) -> bool {
        let password = || {
            let (scheme, encoded) = authorization?.split_once(' ')?;
            if !scheme.eq_ignore_ascii_case("basic") {
                return None;
            }
            let decoded = base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok()?;
            Some(String::from_utf8(decoded).ok()?.split_once(':')?.1.to_string())
        };
        !self.page_password.is_empty() && password().as_ref() == Some(&self.page_password)
    }
}

fn parse_ip(label: &str, text: &str) -> Result<Ipv4Addr, String> {
    text.parse().map_err(|_| format!("{label} \"{text}\" is not an IPv4 address"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> Settings {
        Settings {
            wifi_ssid: "Hall".into(),
            wifi_password: "hallpass1".into(),
            ip: "192.168.0.201".into(),
            gateway: "192.168.0.1".into(),
            page_password: "page-pass".into(),
            bridge: Config {
                cameras: vec![CameraCfg {
                    name: "Cam A".into(),
                    listen: "0.0.0.0".into(),
                    camera: "192.168.0.10".into(),
                    user: "admin".into(),
                    password: "cam-pass".into(),
                    enabled: true,
                }],
                ..Config::default()
            },
            ..Settings::default()
        }
    }

    /// What the browser sends back after `change`, starting from what it was shown.
    fn save(change: impl Fn(&mut Settings)) -> Result<Settings, String> {
        let mut form = saved().without_passwords();
        change(&mut form);
        saved().updated(form)
    }

    #[test]
    fn browser_never_receives_a_password() {
        let json = serde_json::to_string(&saved().without_passwords()).unwrap();
        for secret in ["hallpass1", "page-pass", "cam-pass"] {
            assert!(!json.contains(secret), "{secret} in {json}");
        }
        assert!(json.contains("192.168.0.201"), "{json}");
    }

    #[test]
    fn blank_passwords_keep_the_saved_ones() {
        assert_eq!(save(|_| {}), Ok(saved()));
    }

    #[test]
    fn typed_passwords_replace_the_saved_ones() {
        let s = save(|f| {
            f.wifi_password = "new-wifi-pass".into();
            f.page_password = "new-page-pass".into();
            f.bridge.cameras[0].password = "new-cam-pass".into();
        })
        .unwrap();
        assert_eq!(s.wifi_password, "new-wifi-pass");
        assert_eq!(s.page_password, "new-page-pass");
        assert_eq!(s.bridge.cameras[0].password, "new-cam-pass");
    }

    #[test]
    fn another_network_with_blank_password_is_an_open_network() {
        assert_eq!(save(|f| f.wifi_ssid = "Guest".into()).unwrap().wifi_password, "");
    }

    #[test]
    fn saved_camera_password_never_goes_to_another_camera_or_user() {
        let s = saved();
        assert_eq!(s.camera_password("192.168.0.10", "admin", ""), "cam-pass");
        assert_eq!(s.camera_password("192.168.0.66", "admin", ""), "");
        assert_eq!(s.camera_password("192.168.0.10", "other", ""), "");
        assert_eq!(s.camera_password("192.168.0.66", "admin", "typed"), "typed");
        assert_eq!(save(|f| f.bridge.cameras[0].camera = "192.168.0.66".into()).unwrap().bridge.cameras[0].password, "");
    }

    #[test]
    fn board_always_serves_one_enabled_camera_on_its_own_address() {
        let s = save(|f| {
            f.bridge.cameras[0].listen = "10.1.1.1".into();
            f.bridge.cameras[0].enabled = false;
            f.bridge.cameras.push(CameraCfg::default());
        })
        .unwrap();
        assert_eq!(s.bridge.cameras.len(), 1);
        assert_eq!(s.bridge.cameras[0].listen, "0.0.0.0");
        assert!(s.bridge.cameras[0].enabled);
    }

    #[test]
    fn first_setup_needs_a_page_password() {
        let mut form = saved();
        form.page_password = String::new();
        assert!(Settings::default().updated(form.clone()).unwrap_err().contains("Page password"));
        form.page_password = "short".into();
        assert!(Settings::default().updated(form).unwrap_err().contains("Page password"));
    }

    #[test]
    fn values_that_would_cut_the_board_off_are_rejected() {
        let rejected = |change: fn(&mut Settings)| save(change).expect_err("should be rejected");
        assert!(rejected(|f| f.wifi_ssid = "".into()).contains("WiFi name"));
        assert!(rejected(|f| f.wifi_ssid = "x".repeat(33)).contains("WiFi name"));
        assert!(rejected(|f| f.wifi_password = "short".into()).contains("WiFi password"));
        assert!(rejected(|f| f.wifi_password = "x".repeat(64)).contains("WiFi password"));
        assert!(rejected(|f| f.ip = "".into()).contains("Board IP"));
        assert!(rejected(|f| f.ip = "192.168.0".into()).contains("Board IP"));
        assert!(rejected(|f| f.ip = "0.0.0.0".into()).contains("Board IP"));
        assert!(rejected(|f| f.ip = "192.168.0.255".into()).contains("Board IP"));
        assert!(rejected(|f| f.ip = "192.168.0.10".into()).contains("camera"));
        assert!(rejected(|f| f.netmask = "255.0.255.0".into()).contains("Subnet mask"));
        assert!(rejected(|f| f.gateway = "router".into()).contains("Gateway"));
        assert!(rejected(|f| f.gateway = "10.0.0.1".into()).contains("Gateway"));
        assert!(rejected(|f| f.tx_power_dbm = 1).contains("power"));
        assert!(rejected(|f| f.tx_power_dbm = 21).contains("power"));
        assert!(rejected(|f| f.bridge.cameras.clear()).contains("camera"));
        assert!(rejected(|f| f.bridge.cameras[0].camera = "cam.local".into()).contains("Camera IP"));
        assert!(rejected(|f| f.bridge.min_interval_ms = 5).contains("interval"));
    }

    #[test]
    fn gateway_may_be_left_out() {
        assert_eq!(save(|f| f.gateway = "".into()).unwrap().gateway, "");
    }

    #[test]
    fn addresses_are_stored_without_stray_spaces() {
        let s = save(|f| {
            f.ip = " 192.168.0.201 ".into();
            f.gateway = " 192.168.0.1".into();
        })
        .unwrap();
        assert_eq!((s.ip.as_str(), s.gateway.as_str()), ("192.168.0.201", "192.168.0.1"));
    }

    #[test]
    fn page_login() {
        let s = saved();
        assert!(s.login_ok(Some("Basic YWRtaW46cGFnZS1wYXNz"))); // admin:page-pass
        assert!(s.login_ok(Some("basic OnBhZ2UtcGFzcw=="))); // :page-pass
        assert!(!s.login_ok(Some("Basic YWRtaW46d3Jvbmc="))); // admin:wrong
        assert!(!s.login_ok(Some("Basic !!!")));
        assert!(!s.login_ok(Some("Bearer page-pass")));
        assert!(!s.login_ok(Some("")));
        assert!(!s.login_ok(None));
    }

    #[test]
    fn nobody_logs_in_while_no_page_password_is_set() {
        assert!(!Settings::default().login_ok(Some("Basic YWRtaW46"))); // admin:<empty>
    }

    #[test]
    fn settings_survive_saving_and_older_files_get_defaults() {
        let text = serde_json::to_string(&saved()).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), saved());
        let old: Settings = serde_json::from_str(r#"{"wifi_ssid":"Hall"}"#).unwrap();
        assert_eq!((old.tx_power_dbm, old.bridge.port), (10, 52381));
    }
}
