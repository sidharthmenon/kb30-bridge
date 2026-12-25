//! The bridge engine: listens for VISCA over IP per camera and forwards Panasonic AW commands
//! over HTTP. No Tauri types here, so the whole engine runs under `cargo test`, and
//! `firmware/` compiles this same file for the ESP32-C3 boards.

use crate::visca::{self, CamState, Endpoint, Outcome, Packet, Tuning};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraCfg {
    pub name: String,
    /// IPv4 address on this computer that the KB30 targets for this camera.
    pub listen: String,
    /// Camera IPv4 address, optionally `ip:port` (HTTP port, default 80).
    pub camera: String,
    pub user: String,
    pub password: String,
    pub enabled: bool,
}

impl Default for CameraCfg {
    fn default() -> Self {
        CameraCfg {
            name: String::new(),
            listen: String::new(),
            camera: String::new(),
            user: String::new(),
            password: String::new(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// UDP port the KB30 sends VISCA over IP to.
    pub port: u16,
    /// Minimum spacing between HTTP commands to one camera.
    pub min_interval_ms: u64,
    /// When set, packets from any other address are ignored.
    pub kb30_ip: String,
    pub pan_max: u8,
    pub tilt_max: u8,
    pub zoom_max: u8,
    pub focus_max: u8,
    pub preset_offset: i16,
    /// Log what would be sent, send nothing.
    pub dry_run: bool,
    /// Start the bridge when the app opens.
    pub autostart: bool,
    pub cameras: Vec<CameraCfg>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: 52381,
            min_interval_ms: 130,
            kb30_ip: String::new(),
            pan_max: 24,
            tilt_max: 20,
            zoom_max: 7,
            focus_max: 7,
            preset_offset: -1,
            dry_run: false,
            autostart: true,
            cameras: Vec::new(),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.port == 0 {
            return Err("Port must be between 1 and 65535".into());
        }
        if !(20..=2000).contains(&self.min_interval_ms) {
            return Err("Command interval must be between 20 and 2000 ms".into());
        }
        for (label, value, top) in [
            ("Pan max", self.pan_max, 127),
            ("Tilt max", self.tilt_max, 127),
            ("Zoom max", self.zoom_max, 15),
            ("Focus max", self.focus_max, 15),
        ] {
            if !(1..=top).contains(&value) {
                return Err(format!("{label} must be between 1 and {top}"));
            }
        }
        if !(-255..=99).contains(&self.preset_offset) {
            return Err("Preset offset must be between -255 and 99".into());
        }
        let kb30 = self.kb30_ip.trim();
        if !kb30.is_empty() && kb30.parse::<Ipv4Addr>().is_err() {
            return Err(format!("KB30 IP \"{kb30}\" is not an IPv4 address"));
        }
        let mut used = Vec::new();
        for c in self.cameras.iter().filter(|c| c.enabled) {
            let listen = parse_listen(&c.listen)?;
            parse_camera(&c.camera)?;
            if used.contains(&listen) {
                return Err(format!(
                    "Two enabled cameras use Listen IP {listen}; each camera needs its own"
                ));
            }
            used.push(listen);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusField {
    /// The UDP listener for this camera.
    Listen,
    /// Traffic from the controller.
    Kb30,
    /// HTTP link to the camera.
    Camera,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Event {
    Log { camera: String, text: String, raw: bool },
    Status { index: usize, field: StatusField, ok: bool, text: String },
}

fn parse_listen(text: &str) -> Result<Ipv4Addr, String> {
    let text = text.trim();
    text.parse().map_err(|_| format!("Listen IP \"{text}\" is not an IPv4 address"))
}

/// `ip` or `ip:port`. IPv4 literals only: this text ends up in a URL the app fetches.
fn parse_camera(text: &str) -> Result<SocketAddrV4, String> {
    let text = text.trim();
    text.parse::<SocketAddrV4>()
        .or_else(|_| text.parse::<Ipv4Addr>().map(|ip| SocketAddrV4::new(ip, 80)))
        .map_err(|_| format!("Camera IP \"{text}\" is not an IPv4 address (or ip:port)"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

type Emit = Arc<dyn Fn(Event) + Send + Sync>;

/// Identity of one camera for logging and status.
#[derive(Clone)]
struct Cam {
    index: usize,
    name: String,
    emit: Emit,
}

impl Cam {
    fn log(&self, text: impl Into<String>) {
        (self.emit)(Event::Log { camera: self.name.clone(), text: text.into(), raw: false });
    }
    fn raw(&self, text: impl Into<String>) {
        (self.emit)(Event::Log { camera: self.name.clone(), text: text.into(), raw: true });
    }
    fn status(&self, field: StatusField, ok: bool, text: impl Into<String>) {
        (self.emit)(Event::Status { index: self.index, field, ok, text: text.into() });
    }
}

/// Panasonic "stop" for each motion slot, indexed by `visca::Slot as usize`.
const STOPS: [&str; 3] = ["PTS5050", "Z50", "F50"];
/// Discrete commands waiting for one camera. Bounded: the input is whatever arrives on the LAN.
const MAX_ONESHOTS: usize = 32;

#[derive(Default)]
struct Queue {
    /// Latest wanted value per motion slot; a newer value replaces an unsent older one.
    motion: [Option<String>; 3],
    oneshots: VecDeque<(Endpoint, String)>,
    stop: bool,
}

impl Queue {
    /// Next command to send: (motion slot if any, endpoint, command).
    fn next(&mut self) -> Option<(Option<usize>, Endpoint, String)> {
        if let Some((endpoint, cmd)) = self.oneshots.pop_front() {
            return Some((None, endpoint, cmd));
        }
        self.motion
            .iter_mut()
            .enumerate()
            .find_map(|(slot, cmd)| cmd.take().map(|cmd| (Some(slot), Endpoint::Ptz, cmd)))
    }
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

pub struct Engine {
    stop: Arc<AtomicBool>,
    queues: Vec<Arc<Shared>>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn start(config: Config, on_event: impl Fn(Event) + Send + Sync + 'static) -> Engine {
        let emit: Emit = Arc::new(on_event);
        let mut engine = Engine {
            stop: Arc::new(AtomicBool::new(false)),
            queues: Vec::new(),
            threads: Vec::new(),
        };
        // A filter that cannot be read must not turn into "accept anyone".
        let kb30 = match config.kb30_ip.trim() {
            "" => None,
            text => Some(text.parse::<IpAddr>().unwrap_or_else(|_| {
                emit(Event::Log {
                    camera: "bridge".into(),
                    text: format!("KB30 IP \"{text}\" is not valid; ignoring all packets"),
                    raw: false,
                });
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            })),
        };
        let tuning = Tuning {
            pan_max: config.pan_max,
            tilt_max: config.tilt_max,
            zoom_max: config.zoom_max,
            focus_max: config.focus_max,
            preset_offset: config.preset_offset,
        };

        for (index, c) in config.cameras.iter().enumerate() {
            let name = match c.name.trim() {
                "" => format!("Camera {}", index + 1),
                name => name.to_string(),
            };
            let cam = Cam { index, name, emit: emit.clone() };
            if !c.enabled {
                continue;
            }
            let (socket, target) = match bind(c, config.port) {
                Ok(bound) => bound,
                Err(text) => {
                    cam.status(StatusField::Listen, false, text);
                    continue;
                }
            };
            let on = socket.local_addr().map_or(String::new(), |addr| format!(" on {addr}"));
            cam.status(StatusField::Listen, true, format!("listening{on}"));

            let shared = Arc::new(Shared::default());
            engine.queues.push(shared.clone());
            let sender = Sender {
                http: CamHttp::new(target, &c.user, &c.password),
                cam: cam.clone(),
                shared: shared.clone(),
                interval: Duration::from_millis(config.min_interval_ms),
                dry_run: config.dry_run,
                last_status: None,
            };
            engine.threads.push(std::thread::spawn(move || sender.run()));
            let (stop, tuning) = (engine.stop.clone(), tuning.clone());
            engine
                .threads
                .push(std::thread::spawn(move || listen(socket, cam, shared, stop, tuning, kb30)));
        }
        engine
    }

    /// Tells every camera to stop moving, whatever it was last told.
    #[allow(dead_code)] // only the ESP32-C3 firmware calls it
    pub fn halt(&self) {
        for shared in &self.queues {
            lock(&shared.queue).motion = STOPS.map(|stop| Some(stop.to_string()));
            shared.wake.notify_all();
        }
    }

    /// Stops all threads; cameras still moving are told to stop first.
    pub fn stop(self) {}
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for shared in &self.queues {
            lock(&shared.queue).stop = true;
            shared.wake.notify_all();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn bind(c: &CameraCfg, port: u16) -> Result<(UdpSocket, SocketAddrV4), String> {
    let target = parse_camera(&c.camera)?;
    let ip = parse_listen(&c.listen)?;
    let socket = UdpSocket::bind((ip, port)).map_err(|e| match e.kind() {
        ErrorKind::AddrNotAvailable => format!("{ip} is not an address of this computer"),
        ErrorKind::AddrInUse => format!("port {port} on {ip} is already in use"),
        _ => format!("cannot listen on {ip}: {e}"),
    })?;
    // Short timeout so the thread notices `stop`.
    socket
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| format!("cannot listen on {ip}: {e}"))?;
    Ok((socket, target))
}

/// Receives VISCA from the controller, answers it, and queues camera commands.
fn listen(
    socket: UdpSocket,
    cam: Cam,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    tuning: Tuning,
    kb30: Option<IpAddr>,
) {
    let mut state = CamState::default();
    let mut buf = [0u8; 512];
    let mut seen_at: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let (len, src) = match socket.recv_from(&mut buf) {
            Ok(received) => received,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            // Windows surfaces an ICMP "port unreachable" for an earlier reply as an error here.
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let data = &buf[..len];
        if kb30.is_some_and(|allowed| allowed != src.ip()) {
            cam.raw(format!("ignored packet from {}", src.ip()));
            continue;
        }
        if seen_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            seen_at = Some(Instant::now());
            cam.status(StatusField::Kb30, true, src.ip().to_string());
        }
        cam.raw(format!("rx {}", hex(data)));
        let send = |bytes: Vec<u8>| {
            let _ = socket.send_to(&bytes, src);
        };

        match visca::parse(data) {
            None => cam.raw("not VISCA, ignored"),
            // Sequence number reset is the only control command the bridge needs to honour.
            Some(Packet::Control { seq, payload }) if payload == [0x01] => {
                send(visca::control_reply(seq, &[0x01]));
            }
            Some(Packet::Control { .. }) => cam.raw("unknown control command, ignored"),
            Some(Packet::Visca { framing, messages }) => {
                for message in messages {
                    let done = || {
                        send(visca::frame_reply(&framing, &visca::ack(message)));
                        send(visca::frame_reply(&framing, &visca::completion(message)));
                    };
                    match visca::translate(message, &tuning, &mut state) {
                        Outcome::Motion(slot, cmd) => {
                            done();
                            lock(&shared.queue).motion[slot as usize] = Some(cmd);
                            shared.wake.notify_all();
                        }
                        Outcome::OneShot(endpoint, cmd) => {
                            done();
                            let mut queue = lock(&shared.queue);
                            if queue.oneshots.len() < MAX_ONESHOTS {
                                queue.oneshots.push_back((endpoint, cmd));
                                shared.wake.notify_all();
                            } else {
                                cam.log(format!("camera is behind, dropped {cmd}"));
                            }
                        }
                        Outcome::Reply(payload) => send(visca::frame_reply(&framing, &payload)),
                        Outcome::Skip(why) => {
                            done();
                            cam.log(format!("{why}: {}", hex(message)));
                        }
                        Outcome::UnknownInquiry => {
                            send(visca::frame_reply(&framing, &visca::syntax_error(message)));
                            cam.log(format!("unknown inquiry: {}", hex(message)));
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Delivery {
    /// The camera received the command.
    Done,
    /// No reply: the command may or may not have arrived.
    Lost,
    /// Login or HTTP error, or dry run. Sending it again would not help.
    Refused,
}

/// Sends queued commands to one camera, one per interval.
struct Sender {
    http: CamHttp,
    cam: Cam,
    shared: Arc<Shared>,
    interval: Duration,
    dry_run: bool,
    last_status: Option<(bool, String)>,
}

impl Sender {
    fn run(mut self) {
        // What the camera was last told per motion slot, so shutdown can halt it.
        let mut moving = [false; 3];
        // Slot whose stop got no reply. A camera must not keep moving because one request was
        // lost, so that stop is repeated, ahead of everything else, until the camera answers.
        let mut lost_stop: Option<usize> = None;
        loop {
            let mut repeat = lost_stop.take();
            let job = {
                let mut queue = lock(&self.shared.queue);
                // Newer movement on that axis makes the old stop obsolete.
                repeat = repeat.filter(|slot| queue.motion[*slot].is_none());
                loop {
                    if queue.stop {
                        break None;
                    }
                    if let Some(slot) = repeat {
                        break Some((Some(slot), Endpoint::Ptz, STOPS[slot].to_string()));
                    }
                    if let Some(job) = queue.next() {
                        break Some(job);
                    }
                    queue = self.shared.wake.wait(queue).unwrap_or_else(PoisonError::into_inner);
                }
            };
            let Some((slot, endpoint, cmd)) = job else { break };
            let started = Instant::now();
            // Repeats fail silently: a camera left unplugged must not flood the log.
            let delivery = self.deliver(endpoint, &cmd, repeat.is_some());
            if let Some(slot) = slot {
                if cmd != STOPS[slot] {
                    // Assume it moves even if the reply was lost: an extra stop is harmless.
                    moving[slot] = !self.dry_run;
                } else if delivery == Delivery::Done {
                    moving[slot] = false;
                } else if delivery == Delivery::Lost {
                    lost_stop = Some(slot);
                    if repeat.is_some() {
                        // Lost twice, so the camera is away. Presets pressed meanwhile must not
                        // all run when it comes back.
                        for (_, cmd) in lock(&self.shared.queue).oneshots.drain(..) {
                            self.cam.log(format!("{cmd} not sent: no reply from camera"));
                        }
                    }
                }
            }
            std::thread::sleep(self.interval.saturating_sub(started.elapsed()));
        }
        for (slot, stop) in STOPS.iter().enumerate() {
            if moving[slot] {
                self.deliver(Endpoint::Ptz, stop, false);
                std::thread::sleep(self.interval);
            }
        }
    }

    /// `quiet` keeps a failure out of the log.
    fn deliver(&mut self, endpoint: Endpoint, cmd: &str, quiet: bool) -> Delivery {
        // Same URLs as the Bitfocus companion module (src/index.js).
        let (path, label) = match endpoint {
            Endpoint::Ptz => (format!("/cgi-bin/aw_ptz?cmd=%23{cmd}&res=1"), format!("#{cmd}")),
            Endpoint::Cam => (format!("/cgi-bin/aw_cam?cmd={cmd}&res=1"), cmd.to_string()),
        };
        if self.dry_run {
            self.cam.log(format!("dry run, not sent: {label}"));
            return Delivery::Refused;
        }
        match self.http.get(&path) {
            Ok(body) => {
                let body = body.trim();
                // Panasonic error replies: eR1 unsupported, eR2 busy, eR3 out of range.
                if body.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("er")) {
                    self.cam.log(format!("{label} rejected by camera: {body}"));
                } else {
                    self.cam.log(format!("{label} -> {body}"));
                }
                self.camera_status(true, "camera OK".to_string());
                Delivery::Done
            }
            Err(e) => {
                if !quiet {
                    self.cam.log(format!("{label} failed: {e}"));
                }
                self.camera_status(false, e.to_string());
                match e {
                    CamError::NoReply(_) => Delivery::Lost,
                    CamError::LoginRejected | CamError::Http(_) => Delivery::Refused,
                }
            }
        }
    }

    fn camera_status(&mut self, ok: bool, text: String) {
        let status = Some((ok, text.clone()));
        if self.last_status != status {
            self.last_status = status;
            self.cam.status(StatusField::Camera, ok, text);
        }
    }
}

#[derive(Debug)]
enum CamError {
    NoReply(String),
    LoginRejected,
    Http(u16),
}

impl std::fmt::Display for CamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CamError::NoReply(why) => write!(f, "no reply from camera ({why})"),
            CamError::LoginRejected => write!(f, "login rejected by camera (check user and password)"),
            CamError::Http(code) => write!(f, "camera returned HTTP {code}"),
        }
    }
}

enum Auth {
    None,
    Basic(String),
    Digest(Box<digest_auth::WwwAuthenticateHeader>),
}

/// HTTP client for one camera. Credentials are sent only after the camera asks for them.
struct CamHttp {
    agent: ureq::Agent,
    base: String,
    user: String,
    password: String,
    auth: Auth,
}

impl CamHttp {
    fn new(camera: SocketAddrV4, user: &str, password: &str) -> CamHttp {
        CamHttp {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(1))
                .timeout(Duration::from_secs(2))
                .build(),
            base: format!("http://{camera}"),
            user: user.to_string(),
            password: password.to_string(),
            auth: Auth::None,
        }
    }

    fn get(&mut self, path: &str) -> Result<String, CamError> {
        for first_try in [true, false] {
            let mut request = self.agent.get(&format!("{}{}", self.base, path));
            match &mut self.auth {
                Auth::None => {}
                Auth::Basic(header) => request = request.set("Authorization", header),
                Auth::Digest(prompt) => {
                    let context =
                        digest_auth::AuthContext::new(self.user.as_str(), self.password.as_str(), path);
                    let answer = prompt.respond(&context).map_err(|_| CamError::LoginRejected)?;
                    request = request.set("Authorization", &answer.to_header_string());
                }
            }
            match request.call() {
                Ok(response) => {
                    return response.into_string().map_err(|e| CamError::NoReply(e.to_string()))
                }
                // First 401 with credentials on hand: learn the scheme (or a fresh nonce), retry once.
                Err(ureq::Error::Status(401, response)) if first_try && !self.user.is_empty() => {
                    let challenge = response.header("WWW-Authenticate").unwrap_or_default();
                    let is_digest =
                        challenge.trim_start().get(..6).is_some_and(|s| s.eq_ignore_ascii_case("digest"));
                    self.auth = match digest_auth::parse(challenge) {
                        Ok(prompt) if is_digest => Auth::Digest(Box::new(prompt)),
                        _ => Auth::Basic(format!(
                            "Basic {}",
                            base64::engine::general_purpose::STANDARD
                                .encode(format!("{}:{}", self.user, self.password))
                        )),
                    };
                }
                Err(ureq::Error::Status(401, _)) => return Err(CamError::LoginRejected),
                Err(ureq::Error::Status(code, _)) => return Err(CamError::Http(code)),
                Err(ureq::Error::Transport(t)) => return Err(CamError::NoReply(t.kind().to_string())),
            }
        }
        Err(CamError::LoginRejected)
    }
}

/// Asks the camera for its power state. Used by the UI's Test button.
pub fn test_camera(camera: &str, user: &str, password: &str) -> Result<String, String> {
    let mut http = CamHttp::new(parse_camera(camera)?, user, password);
    let body = http.get("/cgi-bin/aw_ptz?cmd=%23O&res=1").map_err(|e| e.to_string())?;
    Ok(match body.trim() {
        "p1" => "camera OK, power on".to_string(),
        "p0" => "camera OK, in standby".to_string(),
        other => format!("camera answered: {other}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, UdpSocket};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    // ---- fake Panasonic camera: a real HTTP listener on 127.0.0.1 ----

    #[derive(Debug, Clone)]
    struct Request {
        path: String,
        authorization: Option<String>,
    }

    struct FakeCamera {
        addr: String,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    impl FakeCamera {
        fn paths(&self) -> Vec<String> {
            self.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect()
        }
    }

    /// Status line that makes the fake camera close the connection without answering.
    const HANG_UP: &str = "";

    /// `respond` returns (status line, extra header lines, body).
    fn fake_camera(
        respond: impl Fn(&Request) -> (&'static str, String, String) + Send + 'static,
    ) -> FakeCamera {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                let authorization = text
                    .lines()
                    .find_map(|l| l.strip_prefix("Authorization: ").or(l.strip_prefix("authorization: ")))
                    .map(str::to_string);
                let request = Request { path, authorization };
                let (status, headers, body) = respond(&request);
                seen.lock().unwrap().push(request);
                if status == HANG_UP {
                    continue;
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        FakeCamera { addr, requests }
    }

    /// Camera that accepts everything and echoes like a Panasonic (`#PTS7550` -> `pTS7550`).
    fn open_camera() -> FakeCamera {
        fake_camera(|r| {
            let cmd = r.path.split("cmd=").nth(1).unwrap_or("").split('&').next().unwrap_or("");
            let body = match cmd.strip_prefix("%23") {
                Some("O") => "p1".to_string(),
                Some(c) => format!("{}{}", c[..1].to_lowercase(), &c[1..]),
                None => cmd.to_string(),
            };
            ("200 OK", String::new(), body)
        })
    }

    // ---- fake KB30: a UDP socket ----

    struct Controller {
        socket: UdpSocket,
        target: SocketAddr,
    }

    impl Controller {
        fn new(target: SocketAddr) -> Controller {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_read_timeout(Some(Duration::from_millis(600))).unwrap();
            Controller { socket, target }
        }
        fn send(&self, bytes: &[u8]) {
            self.socket.send_to(bytes, self.target).unwrap();
        }
        /// Sends a VISCA message with a Sony VISCA-over-IP header.
        fn send_sony(&self, kind: [u8; 2], seq: u8, message: &[u8]) {
            let mut d = vec![kind[0], kind[1], 0, message.len() as u8, 0, 0, 0, seq];
            d.extend_from_slice(message);
            self.send(&d);
        }
        fn recv(&self) -> Option<Vec<u8>> {
            let mut buf = [0u8; 64];
            self.socket.recv_from(&mut buf).ok().map(|(n, _)| buf[..n].to_vec())
        }
    }

    // ---- harness ----

    type Events = Arc<Mutex<Vec<Event>>>;

    fn config_for(cameras: &[&FakeCamera]) -> Config {
        Config {
            port: 0, // any free port; tests read it back with local_addr()
            min_interval_ms: 30,
            cameras: cameras
                .iter()
                .enumerate()
                .map(|(i, c)| CameraCfg {
                    name: format!("Cam {}", i + 1),
                    listen: "127.0.0.1".into(),
                    camera: c.addr.clone(),
                    ..CameraCfg::default()
                })
                .collect(),
            ..Config::default()
        }
    }

    fn start(config: Config) -> (Engine, Events) {
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let engine = Engine::start(config, move |e| sink.lock().unwrap().push(e));
        (engine, events)
    }

    fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Where camera `index` listens, read from the status the engine reports at start.
    fn listening(events: &Events, index: usize) -> Option<SocketAddr> {
        statuses(events, StatusField::Listen)
            .into_iter()
            .find(|(i, ok, _)| *i == index && *ok)
            .and_then(|(_, _, text)| text.strip_prefix("listening on ")?.parse().ok())
    }

    fn log_text(events: &Events) -> String {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Log { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    const COMMAND: [u8; 2] = [0x01, 0x00];
    const INQUIRY: [u8; 2] = [0x01, 0x10];
    const RIGHT_HALF: [u8; 9] = [0x81, 0x01, 0x06, 0x01, 12, 10, 0x02, 0x03, 0xFF];
    const STOP: [u8; 9] = [0x81, 0x01, 0x06, 0x01, 12, 10, 0x03, 0x03, 0xFF];

    // ---- end to end ----

    #[test]
    fn joystick_packet_reaches_camera_and_controller_gets_ack_then_completion() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).expect("listening"));

        kb30.send_sony(COMMAND, 7, &RIGHT_HALF);

        assert_eq!(kb30.recv().unwrap(), [0x01, 0x11, 0, 3, 0, 0, 0, 7, 0x90, 0x41, 0xFF]);
        assert_eq!(kb30.recv().unwrap(), [0x01, 0x11, 0, 3, 0, 0, 0, 7, 0x90, 0x51, 0xFF]);
        wait_for("camera request", || !cam.paths().is_empty());
        assert_eq!(cam.paths(), ["/cgi-bin/aw_ptz?cmd=%23PTS7550&res=1"]);
        engine.stop();
    }

    #[test]
    fn raw_visca_without_header_is_answered_raw() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send(&[0x81, 0x01, 0x06, 0x04, 0xFF]); // home

        assert_eq!(kb30.recv().unwrap(), [0x90, 0x41, 0xFF]);
        assert_eq!(kb30.recv().unwrap(), [0x90, 0x51, 0xFF]);
        wait_for("camera request", || !cam.paths().is_empty());
        assert_eq!(cam.paths(), ["/cgi-bin/aw_ptz?cmd=%23APC80008000&res=1"]);
        engine.stop();
    }

    #[test]
    fn camera_commands_go_to_aw_cam_endpoint() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &[0x81, 0x01, 0x04, 0x38, 0x03, 0xFF]); // manual focus

        wait_for("camera request", || !cam.paths().is_empty());
        assert_eq!(cam.paths(), ["/cgi-bin/aw_cam?cmd=OAF:0&res=1"]);
        engine.stop();
    }

    #[test]
    fn burst_of_joystick_packets_collapses_and_ends_on_stop() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        for speed in 1..=50u8 {
            kb30.send_sony(COMMAND, speed, &[0x81, 0x01, 0x06, 0x01, speed % 24 + 1, 10, 0x02, 0x03, 0xFF]);
        }
        kb30.send_sony(COMMAND, 51, &STOP);

        wait_for("stop to reach camera", || {
            cam.paths().last().map(String::as_str) == Some("/cgi-bin/aw_ptz?cmd=%23PTS5050&res=1")
        });
        std::thread::sleep(Duration::from_millis(150)); // nothing may follow the stop
        let paths = cam.paths();
        assert_eq!(paths.last().unwrap(), "/cgi-bin/aw_ptz?cmd=%23PTS5050&res=1");
        assert!(paths.len() < 15, "51 packets should collapse, got {} requests", paths.len());
        engine.stop();
    }

    #[test]
    fn commands_to_one_camera_are_spaced_by_the_interval() {
        let cam = open_camera();
        let mut config = config_for(&[&cam]);
        config.min_interval_ms = 120;
        let (engine, events) = start(config);
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        let began = Instant::now();
        for n in 1..=3u8 {
            kb30.send_sony(COMMAND, n, &[0x81, 0x01, 0x04, 0x3F, 0x02, n, 0xFF]);
        }
        wait_for("three requests", || cam.paths().len() == 3);

        assert!(began.elapsed() >= Duration::from_millis(240), "took {:?}", began.elapsed());
        engine.stop();
    }

    #[test]
    fn discrete_commands_arrive_once_each_in_order() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        for n in 1..=4u8 {
            kb30.send_sony(COMMAND, n, &[0x81, 0x01, 0x04, 0x3F, 0x02, n, 0xFF]); // recall preset n
        }

        wait_for("four requests", || cam.paths().len() >= 4);
        std::thread::sleep(Duration::from_millis(100));
        let expected: Vec<String> =
            (0..4).map(|n| format!("/cgi-bin/aw_ptz?cmd=%23R{n:02}&res=1")).collect();
        assert_eq!(cam.paths(), expected);
        engine.stop();
    }

    #[test]
    fn each_listener_drives_its_own_camera() {
        let (a, b) = (open_camera(), open_camera());
        // Same IP, but port 0 gives every camera its own port, like separate IPs do in real use.
        let (engine, events) = start(config_for(&[&a, &b]));
        assert_ne!(listening(&events, 0), listening(&events, 1));

        Controller::new(listening(&events, 1).unwrap()).send_sony(COMMAND, 1, &RIGHT_HALF);

        wait_for("camera B request", || !b.paths().is_empty());
        assert_eq!(b.paths(), ["/cgi-bin/aw_ptz?cmd=%23PTS7550&res=1"]);
        assert_eq!(a.paths(), Vec::<String>::new());
        engine.stop();
    }

    // ---- replies that never touch the camera ----

    #[test]
    fn inquiry_is_answered_locally_without_a_camera_request() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(INQUIRY, 3, &[0x81, 0x09, 0x04, 0x00, 0xFF]); // power?

        assert_eq!(kb30.recv().unwrap(), [0x01, 0x11, 0, 4, 0, 0, 0, 3, 0x90, 0x50, 0x02, 0xFF]);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(cam.paths(), Vec::<String>::new());
        engine.stop();
    }

    #[test]
    fn unknown_inquiry_gets_syntax_error_and_a_log_line() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(INQUIRY, 4, &[0x81, 0x09, 0x7E, 0x7E, 0x00, 0xFF]);

        assert_eq!(kb30.recv().unwrap(), [0x01, 0x11, 0, 4, 0, 0, 0, 4, 0x90, 0x60, 0x02, 0xFF]);
        // The reply goes out before the log line is written, so wait for the line.
        wait_for("unknown inquiry in the log", || log_text(&events).contains("81 09 7E 7E 00 FF"));
        engine.stop();
    }

    #[test]
    fn unmapped_command_is_acked_logged_and_not_forwarded() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 5, &[0x81, 0x01, 0x04, 0x33, 0x02, 0xFF]); // backlight on

        assert_eq!(kb30.recv().unwrap()[8..], [0x90, 0x41, 0xFF]);
        assert_eq!(kb30.recv().unwrap()[8..], [0x90, 0x51, 0xFF]);
        // The reply goes out before the log line is written, so wait for the line.
        wait_for("unmapped command in the log", || {
            log_text(&events).contains("unmapped: 81 01 04 33 02 FF")
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(cam.paths(), Vec::<String>::new());
        engine.stop();
    }

    #[test]
    fn sony_sequence_reset_gets_control_reply() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send(&[0x02, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0x01]);

        assert_eq!(kb30.recv().unwrap(), [0x02, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0x01]);
        engine.stop();
    }

    #[test]
    fn noise_on_the_port_is_ignored_and_the_bridge_keeps_working() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send(&[0x00, 0x11, 0x22]);
        kb30.send(&[0xFF; 40]);
        kb30.send_sony(COMMAND, 9, &RIGHT_HALF);

        assert_eq!(kb30.recv().unwrap()[8..], [0x90, 0x41, 0xFF]);
        engine.stop();
    }

    // ---- options ----

    #[test]
    fn dry_run_logs_the_request_but_sends_nothing() {
        let cam = open_camera();
        let mut config = config_for(&[&cam]);
        config.dry_run = true;
        let (engine, events) = start(config);
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);

        wait_for("dry-run log line", || log_text(&events).contains("PTS7550"));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(cam.paths(), Vec::<String>::new());
        engine.stop();
    }

    #[test]
    fn packets_from_other_senders_are_ignored_when_kb30_ip_is_set() {
        let cam = open_camera();
        let mut config = config_for(&[&cam]);
        config.kb30_ip = "10.9.9.9".into(); // the test sends from 127.0.0.1
        let (engine, events) = start(config);
        let stranger = Controller::new(listening(&events, 0).unwrap());

        stranger.send_sony(COMMAND, 1, &RIGHT_HALF);

        assert_eq!(stranger.recv(), None);
        assert_eq!(cam.paths(), Vec::<String>::new());
        engine.stop();
    }

    #[test]
    fn packets_from_the_configured_kb30_ip_are_accepted() {
        let cam = open_camera();
        let mut config = config_for(&[&cam]);
        config.kb30_ip = "127.0.0.1".into();
        let (engine, events) = start(config);
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);

        assert!(kb30.recv().is_some());
        engine.stop();
    }

    #[test]
    fn disabled_camera_is_not_listened_for() {
        let cam = open_camera();
        let mut config = config_for(&[&cam]);
        config.cameras[0].enabled = false;
        let (engine, events) = start(config);

        assert_eq!(listening(&events, 0), None);
        engine.stop();
    }

    // ---- status ----

    fn statuses(events: &Events, wanted: StatusField) -> Vec<(usize, bool, String)> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Status { index, field, ok, text } if *field == wanted => {
                    Some((*index, *ok, text.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn address_missing_on_this_computer_is_a_status_and_other_cameras_still_work() {
        let (a, b) = (open_camera(), open_camera());
        let mut config = config_for(&[&a, &b]);
        config.cameras[0].listen = "192.0.2.77".into(); // TEST-NET-1, never a local address
        let (engine, events) = start(config);

        assert_eq!(listening(&events, 0), None);
        let listen = statuses(&events, StatusField::Listen);
        assert!(listen.iter().any(|(i, ok, text)| *i == 0 && !ok && text.contains("192.0.2.77")), "{listen:?}");
        assert!(listen.iter().any(|(i, ok, _)| *i == 1 && *ok), "{listen:?}");

        Controller::new(listening(&events, 1).unwrap()).send_sony(COMMAND, 1, &RIGHT_HALF);
        wait_for("camera B request", || !b.paths().is_empty());
        engine.stop();
    }

    #[test]
    fn first_packet_from_controller_reports_kb30_seen() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);

        wait_for("kb30 status", || !statuses(&events, StatusField::Kb30).is_empty());
        assert_eq!(statuses(&events, StatusField::Kb30)[0], (0, true, "127.0.0.1".to_string()));
        engine.stop();
    }

    #[test]
    fn unreachable_camera_is_reported_then_recovery_is_reported() {
        // Reserve a port, then close it: nothing listens there.
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let dead_cam = FakeCamera { addr: dead, requests: Arc::default() };
        let (engine, events) = start(config_for(&[&dead_cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);

        wait_for("camera failure status", || {
            statuses(&events, StatusField::Camera).iter().any(|(_, ok, _)| !ok)
        });
        engine.stop();

        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        Controller::new(listening(&events, 0).unwrap()).send_sony(COMMAND, 1, &RIGHT_HALF);
        wait_for("camera OK status", || {
            statuses(&events, StatusField::Camera).iter().any(|(_, ok, _)| *ok)
        });
        engine.stop();
    }

    #[test]
    fn camera_error_reply_is_logged_as_rejected() {
        let cam = fake_camera(|_| ("200 OK", String::new(), "eR1:PTS".to_string()));
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);

        wait_for("rejection log", || log_text(&events).contains("rejected"));
        assert!(log_text(&events).contains("eR1:PTS"));
        engine.stop();
    }

    // ---- lost stops ----

    const LEFT_HALF: [u8; 9] = [0x81, 0x01, 0x06, 0x01, 12, 10, 0x01, 0x03, 0xFF];
    const RECALL_5: [u8; 7] = [0x81, 0x01, 0x04, 0x3F, 0x02, 5, 0xFF];

    /// Camera that never answers while `lost(path)` is true.
    fn flaky_camera(lost: impl Fn(&str) -> bool + Send + 'static) -> FakeCamera {
        fake_camera(move |r| {
            let status = if lost(&r.path) { HANG_UP } else { "200 OK" };
            (status, String::new(), "ok".to_string())
        })
    }

    /// Camera that loses the first pan/tilt stop, slowly; the receiver fires once it is in flight.
    fn camera_losing_first_stop() -> (FakeCamera, std::sync::mpsc::Receiver<()>) {
        let (in_flight, stop_in_flight) = std::sync::mpsc::channel();
        let stops = std::sync::atomic::AtomicUsize::new(0);
        let cam = flaky_camera(move |path| {
            if !path.contains("PTS5050") || stops.fetch_add(1, Ordering::Relaxed) > 0 {
                return false;
            }
            let _ = in_flight.send(());
            std::thread::sleep(Duration::from_millis(150));
            true
        });
        (cam, stop_in_flight)
    }

    /// Commands the camera was sent, without the URL around them.
    fn sent(cam: &FakeCamera) -> Vec<String> {
        cam.paths()
            .iter()
            .map(|p| p.split("cmd=").nth(1).unwrap().trim_end_matches("&res=1").replace("%23", "#"))
            .collect()
    }

    #[test]
    fn stop_without_reply_is_sent_again_until_the_camera_answers() {
        let (cam, _) = camera_losing_first_stop();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);
        wait_for("movement", || cam.paths().len() == 1);
        kb30.send_sony(COMMAND, 2, &STOP);

        wait_for("second stop", || cam.paths().len() == 3);
        std::thread::sleep(Duration::from_millis(150)); // answered now, so no third stop
        assert_eq!(sent(&cam), ["#PTS7550", "#PTS5050", "#PTS5050"]);
        engine.stop();
    }

    #[test]
    fn newer_movement_replaces_a_lost_stop() {
        let (cam, stop_in_flight) = camera_losing_first_stop();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &STOP);
        stop_in_flight.recv_timeout(Duration::from_secs(3)).unwrap();
        kb30.send_sony(COMMAND, 2, &LEFT_HALF);

        wait_for("new movement", || cam.paths().len() == 2);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(sent(&cam), ["#PTS5050", "#PTS2550"]);
        engine.stop();
    }

    #[test]
    fn lost_stop_goes_out_before_a_preset_pressed_meanwhile() {
        // The other way round the late stop could cancel the preset move.
        let (cam, stop_in_flight) = camera_losing_first_stop();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &STOP);
        stop_in_flight.recv_timeout(Duration::from_secs(3)).unwrap();
        kb30.send_sony(COMMAND, 2, &RECALL_5);

        wait_for("stop and preset", || cam.paths().len() == 3);
        assert_eq!(sent(&cam), ["#PTS5050", "#PTS5050", "#R04"]);
        engine.stop();
    }

    #[test]
    fn presets_pressed_while_the_camera_is_away_are_dropped_not_sent_late() {
        let away = Arc::new(AtomicBool::new(true));
        let gone = away.clone();
        let cam = flaky_camera(move |_| gone.load(Ordering::Relaxed));
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &STOP);
        wait_for("stop being repeated", || cam.paths().len() >= 3);
        kb30.send_sony(COMMAND, 2, &RECALL_5);
        wait_for("dropped preset in the log", || log_text(&events).contains("R04 not sent"));
        away.store(false, Ordering::Relaxed);
        let before = cam.paths().len();
        wait_for("answered stop", || cam.paths().len() > before);
        std::thread::sleep(Duration::from_millis(150));

        assert!(sent(&cam).iter().all(|c| c == "#PTS5050"), "{:?}", sent(&cam));
        // Repeats are silent: a camera left unplugged must not flood the log.
        assert_eq!(log_text(&events).matches("#PTS5050 failed").count(), 1);
        engine.stop();
    }

    #[test]
    fn stop_refused_by_login_is_not_repeated() {
        let cam = basic_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        kb30.send_sony(COMMAND, 1, &STOP);

        wait_for("refused stop", || cam.paths().len() == 1);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(cam.paths().len(), 1);
        engine.stop();
    }

    #[test]
    fn halt_stops_every_axis() {
        let cam = open_camera();
        let (engine, _) = start(config_for(&[&cam]));

        engine.halt();

        wait_for("three stops", || cam.paths().len() == 3);
        assert_eq!(sent(&cam), ["#PTS5050", "#Z50", "#F50"]);
        engine.stop();
    }

    // ---- shutdown ----

    #[test]
    fn stopping_the_engine_halts_a_camera_left_moving() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());
        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);
        kb30.send_sony(COMMAND, 2, &[0x81, 0x01, 0x04, 0x07, 0x27, 0xFF]); // zoom tele
        wait_for("both movements sent", || cam.paths().len() == 2);

        engine.stop();

        let paths = cam.paths();
        assert!(paths.contains(&"/cgi-bin/aw_ptz?cmd=%23PTS5050&res=1".to_string()), "{paths:?}");
        assert!(paths.contains(&"/cgi-bin/aw_ptz?cmd=%23Z50&res=1".to_string()), "{paths:?}");
        assert_eq!(paths.len(), 4, "{paths:?}"); // focus never moved, so no F50
    }

    #[test]
    fn stopping_the_engine_sends_nothing_to_a_camera_at_rest() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let kb30 = Controller::new(listening(&events, 0).unwrap());
        kb30.send_sony(COMMAND, 1, &RIGHT_HALF);
        kb30.send_sony(COMMAND, 2, &STOP);
        wait_for("stop sent", || {
            cam.paths().last().map(String::as_str) == Some("/cgi-bin/aw_ptz?cmd=%23PTS5050&res=1")
        });
        let before = cam.paths().len();

        engine.stop();

        assert_eq!(cam.paths().len(), before);
    }

    #[test]
    fn stopped_engine_releases_its_port() {
        let cam = open_camera();
        let (engine, events) = start(config_for(&[&cam]));
        let addr = listening(&events, 0).unwrap();

        engine.stop();

        assert!(UdpSocket::bind(addr).is_ok());
    }

    // ---- camera login ----

    #[test]
    fn test_camera_reports_power_state() {
        let cam = open_camera();
        let answer = test_camera(&cam.addr, "", "").unwrap();
        assert!(answer.contains("power on"), "{answer}");
        assert_eq!(cam.paths(), ["/cgi-bin/aw_ptz?cmd=%23O&res=1"]);
    }

    #[test]
    fn test_camera_reports_no_reply() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let err = test_camera(&dead, "", "").unwrap_err();
        assert!(err.contains("no reply"), "{err}");
    }

    #[test]
    fn test_camera_rejects_addresses_that_are_not_ipv4() {
        for bad in ["", "camera.local", "http://10.0.0.1", "10.0.0.1/evil", "10.0.0.1:port", "::1"] {
            assert!(test_camera(bad, "", "").is_err(), "{bad:?} accepted");
        }
    }

    fn basic_camera() -> FakeCamera {
        // "user:pass" in base64
        fake_camera(|r| match r.authorization.as_deref() {
            Some("Basic dXNlcjpwYXNz") => ("200 OK", String::new(), "p1".to_string()),
            _ => ("401 Unauthorized", "WWW-Authenticate: Basic realm=\"cam\"\r\n".to_string(), String::new()),
        })
    }

    #[test]
    fn basic_auth_challenge_is_answered() {
        let cam = basic_camera();
        assert!(test_camera(&cam.addr, "user", "pass").is_ok());
    }

    #[test]
    fn wrong_password_is_reported_as_login_rejected() {
        let cam = basic_camera();
        let err = test_camera(&cam.addr, "user", "wrong").unwrap_err();
        assert!(err.contains("login rejected"), "{err}");
    }

    #[test]
    fn missing_credentials_are_reported_as_login_rejected() {
        let cam = basic_camera();
        let err = test_camera(&cam.addr, "", "").unwrap_err();
        assert!(err.contains("login rejected"), "{err}");
    }

    #[test]
    fn digest_auth_challenge_is_answered_for_the_requested_path() {
        let cam = fake_camera(|r| match r.authorization.as_deref() {
            Some(a) if a.starts_with("Digest ") => ("200 OK", String::new(), "p1".to_string()),
            _ => (
                "401 Unauthorized",
                "WWW-Authenticate: Digest realm=\"cam\", nonce=\"abc123\", qop=\"auth\"\r\n".to_string(),
                String::new(),
            ),
        });

        assert!(test_camera(&cam.addr, "user", "pass").is_ok());

        let auth = cam.requests.lock().unwrap().last().unwrap().authorization.clone().unwrap();
        assert!(auth.contains("username=\"user\""), "{auth}");
        assert!(auth.contains("uri=\"/cgi-bin/aw_ptz?cmd=%23O&res=1\""), "{auth}");
        assert!(auth.contains("nonce=\"abc123\""), "{auth}");
        assert!(!auth.contains("pass"), "password leaked into header: {auth}");
    }

    #[test]
    fn login_is_reused_so_later_commands_need_no_second_challenge() {
        let cam = basic_camera();
        let mut config = config_for(&[&cam]);
        config.cameras[0].user = "user".into();
        config.cameras[0].password = "pass".into();
        let (engine, events) = start(config);
        let kb30 = Controller::new(listening(&events, 0).unwrap());

        for n in 1..=3u8 {
            kb30.send_sony(COMMAND, n, &[0x81, 0x01, 0x04, 0x3F, 0x02, n, 0xFF]);
        }

        // 1 challenge + 3 accepted requests
        wait_for("three accepted requests", || {
            cam.requests.lock().unwrap().iter().filter(|r| r.authorization.is_some()).count() == 3
        });
        assert_eq!(cam.requests.lock().unwrap().len(), 4);
        engine.stop();
    }

    // ---- config ----

    fn valid_config() -> Config {
        Config {
            cameras: vec![
                CameraCfg { listen: "192.168.0.201".into(), camera: "192.168.0.10".into(), ..CameraCfg::default() },
                CameraCfg { listen: "192.168.0.202".into(), camera: "192.168.0.11:8080".into(), ..CameraCfg::default() },
            ],
            ..Config::default()
        }
    }

    fn rejected(change: impl Fn(&mut Config)) -> String {
        let mut c = valid_config();
        change(&mut c);
        c.validate().expect_err("should be rejected")
    }

    #[test]
    fn valid_config_passes() {
        assert_eq!(valid_config().validate(), Ok(()));
        assert_eq!(Config::default().validate(), Ok(()));
    }

    #[test]
    fn config_rejects_bad_addresses() {
        assert!(rejected(|c| c.cameras[0].listen = "192.168.0".into()).contains("Listen IP"));
        assert!(rejected(|c| c.cameras[0].listen = "".into()).contains("Listen IP"));
        assert!(rejected(|c| c.cameras[1].camera = "cam.local".into()).contains("Camera IP"));
        assert!(rejected(|c| c.cameras[1].camera = "http://192.168.0.11/x".into()).contains("Camera IP"));
        assert!(rejected(|c| c.kb30_ip = "kb30".into()).contains("KB30 IP"));
    }

    #[test]
    fn config_rejects_two_enabled_cameras_on_one_listen_address() {
        let err = rejected(|c| c.cameras[1].listen = "192.168.0.201".into());
        assert!(err.contains("192.168.0.201"), "{err}");
    }

    #[test]
    fn config_allows_a_disabled_camera_to_share_a_listen_address() {
        let mut c = valid_config();
        c.cameras[1].listen = "192.168.0.201".into();
        c.cameras[1].enabled = false;
        assert_eq!(c.validate(), Ok(()));
    }

    #[test]
    fn config_rejects_out_of_range_numbers() {
        assert!(rejected(|c| c.port = 0).contains("Port"));
        assert!(rejected(|c| c.min_interval_ms = 5).contains("interval"));
        assert!(rejected(|c| c.min_interval_ms = 5000).contains("interval"));
        assert!(rejected(|c| c.pan_max = 0).contains("max"));
        assert!(rejected(|c| c.zoom_max = 16).contains("max"));
        assert!(rejected(|c| c.preset_offset = 300).contains("Preset offset"));
    }

    #[test]
    fn config_file_with_missing_fields_loads_with_defaults() {
        let c: Config = serde_json::from_str(r#"{"cameras":[{"camera":"10.0.0.5"}]}"#).unwrap();
        assert_eq!(c.port, 52381);
        assert_eq!(c.min_interval_ms, 130);
        assert!(c.cameras[0].enabled);
        assert_eq!(c.cameras[0].camera, "10.0.0.5");
    }
}
