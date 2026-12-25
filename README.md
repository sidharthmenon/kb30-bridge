# KB30 ⇄ Panasonic Bridge

Lets a **Lumens VS-KB30** joystick controller drive **Panasonic AW-HE40 / AW-UE40** cameras.

The two do not share a control protocol: the KB30 speaks VISCA / Pelco / VISCA over IP, the
cameras speak Panasonic's own AW protocol (HTTP). This desktop app sits between them. To the KB30
it looks like VISCA-over-IP cameras; every command is translated into a Panasonic HTTP request.

```
KB30 --VISCA over IP (UDP 52381)--> this app --HTTP /cgi-bin/aw_ptz, aw_cam--> camera
 CAM 1 -> 192.168.0.201 (extra IP on this computer) -------------------------> camera A
 CAM 2 -> 192.168.0.202 (extra IP on this computer) -------------------------> camera B
```

The same bridge also runs on a small **ESP32-C3 board, one per camera**, so no computer has to stay
on: see [ESP32-C3 boards](#esp32-c3-boards). The rest of this page up to there is about the desktop app.

## What works (v1)

| KB30 control | Camera action |
|---|---|
| Joystick | Pan / tilt, variable speed |
| Zoom rocker | Zoom, variable speed |
| Focus near / far | Manual focus |
| Auto / Manual focus, One Push AF | Focus mode, one-shot autofocus |
| Number + CALL / PRESET / RESET | Recall / save / clear preset |
| F-key set to Home | Centre position |
| F-key set to Power | Power on / standby |

Not mapped yet: iris/shutter knob, exposure mode, white balance, R/B gain, BLC, camera OSD menu,
P/T reset. The app acknowledges these so the KB30 stays happy and shows them in the log as
`unmapped`.

## Setup

The computer running the app, the KB30 and the cameras must be on the same network.

### 1. One extra IP address per camera

The KB30's VISCA-IP camera entry has an IP field only, no port. So each camera needs its own
address on this computer (the "Listen IP"). Pick unused addresses in your camera subnet, for
example `192.168.0.201`, `192.168.0.202`. They must not belong to any other device and should be
outside the router's automatic (DHCP) range: if another device has the address, the app still shows
"waiting for KB30" but the KB30's packets go to that device.

**macOS**

- Permanent: System Settings → Network → ⋯ → Add Service → choose the same interface →
  Details → TCP/IP → Configure IPv4: Manually → enter the address and subnet mask.
- Until next restart: `sudo ifconfig en0 alias 192.168.0.201 netmask 255.255.255.255`

**Windows**

- The adapter must use a manual (static) IP. Then: Control Panel → Network Connections →
  adapter → Properties → IPv4 → Advanced → IP addresses → Add.
- Or in an Administrator terminal:
  `netsh interface ipv4 add address "Ethernet" 192.168.0.201 255.255.255.0`

With one camera only, you can skip this and use the computer's normal address as Listen IP.

When a Listen IP is missing, the camera row says so and **How to fix** shows these steps with your
values filled in.

### 2. Cameras in the app

**Add camera**, then fill in:

- **Listen IP** — the extra address from step 1.
- **Camera IP** — the Panasonic camera's address (`ip` or `ip:port`; port 80 if omitted).
- **User / Password** — only if the camera has user authentication on. Leave empty otherwise.

Press **Test** to check the camera answers, then **Save**.

### 3. KB30

For each camera: SETUP → CAMERA SETTING → choose a CAM number → Protocol **VISCAIP** → IP address =
that camera's **Listen IP**. Select the camera with its number + CAM.

### 4. Firewall and permissions

Allow the app to receive incoming connections when the system asks (UDP port 52381).

macOS also asks to let the app "find devices on your local network": click **Allow**, or it cannot
reach the cameras (Test shows "no reply from camera"). Change it later under System Settings →
Privacy & Security → Local Network.

## First run with real hardware

The KB30 manual does not document its VISCA-over-IP details, so expect one round of tuning:

1. Tick **Dry run** and **Show raw packets**, Save, Start.
2. Touch every control on the KB30 and watch the log.
   - Nothing appears: the KB30 is not reaching this computer. Check the Listen IP, the firewall,
     and that the KB30 camera entry uses VISCAIP. If still nothing, it may use another port.
   - `unmapped: …` or `unknown inquiry: …` lines: copy the log (**Copy**) — those hex bytes are
     exactly what is needed to add the missing translation.
3. Untick Dry run, Save. Then tune:
   - **Command interval** — raise if the camera lags behind the stick, lower for snappier response.
   - **Pan / Tilt / Zoom / Focus max** — the largest speed value the KB30 sends. If full stick does
     not reach full camera speed, lower the number.
   - **Preset offset** — if KB30 preset 1 recalls the wrong Panasonic preset.

## Good to know

- Closing the window keeps the bridge running; the tray / menu-bar icon reopens it. **Quit** is in
  the tray menu. Quitting or stopping tells any moving camera to stop first.
- Settings live in the app's config folder (`config.json`). Camera passwords are stored there in
  plain text, readable only by your user account.
- If **KB30 IP** is set, packets from any other address are ignored.
- When the camera does not answer a stop, the stop is repeated until it does. Presets pressed while
  the camera is away are dropped and logged, not run later.

## Build

Needs [Rust](https://rustup.rs), Node.js, and the
[Tauri prerequisites](https://tauri.app/start/prerequisites/) for your OS.

```bash
npm install
npm run tauri dev      # run from source
npm run tauri build    # installer in src-tauri/target/release/bundle/
```

Build on the OS you want the installer for (macOS build on a Mac, Windows build on Windows).

The macOS build is ad-hoc signed (`signingIdentity: "-"` in `tauri.conf.json`). Keep it: for an
unsigned bundle macOS blocks camera access even after you click Allow.

```bash
cd src-tauri && cargo test    # protocol and engine tests, no hardware needed
```

## ESP32-C3 boards

```
KB30 --VISCA over IP (UDP 52381)--> board 1 (192.168.0.201) --HTTP--> camera A
                                --> board 2 (192.168.0.202) --HTTP--> camera B
```

Each board has its own address, so no extra IP addresses on a computer are needed. It runs the same
engine as the desktop app and has its own settings page.

Needed per camera: an ESP32-C3 board with 4 MB flash and a USB power supply. The WiFi must be
2.4 GHz and on the same network as the KB30 and the cameras. Guest networks often block this.

### Flash

Once per computer:

```bash
rustup toolchain install nightly-2026-10-19 --profile minimal --component rust-src
cargo install --locked ldproxy espflash
```

Then connect a board over USB, and:

```bash
cd firmware && cargo run --release
```

The first build downloads ESP-IDF (a few GB into `firmware/.embuild`) and takes a while. Keep the
pinned Rust version: newer ones [cannot build for this chip yet](https://github.com/rust-lang/rust/issues/164555).

### Set up

1. Power the board. A new board opens the WiFi network **KB30-Bridge-XXXX**, password `kb30setup`.
2. Join it and open `http://192.168.71.1`.
3. Fill in camera IP, WiFi, **Board IP** and a page password, then **Save and restart**. Choose the
   Board IP like a Listen IP: unused, and outside the router's automatic (DHCP) range.
4. Rejoin your normal WiFi and open `http://<Board IP>`. Any user name works with the page password.
   Press **Test** to check the camera.
5. On the KB30, use the Board IP as that camera's IP address.

**Moving from the desktop app:** give the board the Listen IP its camera uses now, and the KB30 needs
no change. First quit the app and remove that address from the computer; two devices on one address
disturb each other.

**Back into setup:** hold **BOOT** for 5 seconds while the board runs. The hotspot opens again with
your settings kept and no page password needed. Switching the board off and on leaves setup without
changes. Holding BOOT while plugging in does something else (USB flash mode).

### If something is wrong

- **Board does not join the WiFi**: check name and password through setup, and that the network is
  2.4 GHz.
- **Slow replies or dropouts**: check **WiFi signal** on the board's page. Below about -70 dBm, move the
  board closer to the router or use a board with an external antenna. Keep **WiFi power** at 10:
  small boards may fail to connect at full power (20).
- **Camera keeps moving after the stick is released**: the stop was lost on its way from the KB30 to
  the board. The board cannot notice that; touch the stick again. WiFi loses a packet now and then
  even with a good signal, so use wired Ethernet where this must not happen.
- **Movement stutters or lags**: look at the WiFi signal on the page and measure with the bench test
  below. If delays regularly exceed 150 ms, a wired W5500 Ethernet module is the fix. The firmware
  does not support it yet; GPIO 3 to 7 and 10 are left free for it.
- **Anything else**: `cd firmware && espflash monitor` shows the board's messages over USB.

When the WiFi drops, the board stops the camera as soon as it is back. It also sends a stop when it
starts, in case it lost power during a move.

WiFi, camera and page passwords are stored unencrypted on the board, and the page uses plain HTTP.
Use a page password you use nowhere else.

### Test

In the `firmware` folder:

```bash
cargo +stable test --target aarch64-apple-darwin   # no board needed; use your computer's target
python3 e2e.py 192.168.0.201                       # with a board, takes about a minute
```

`e2e.py` plays both KB30 and camera, and measures the delay over your WiFi. Set the board's Camera IP
to `<this computer>:8080` first.

## Layout

- `src-tauri/src/visca.rs` — VISCA framing and the VISCA → Panasonic translation table.
- `src-tauri/src/bridge.rs` — engine: UDP listeners, command pacing, HTTP to cameras.
- `src-tauri/src/lib.rs` — app shell: commands, config file, tray.
- `src/` — the window (plain HTML/CSS/JS).
- `firmware/` — ESP32-C3 firmware. Compiles `visca.rs` and `bridge.rs` from above, so a fix there
  reaches both. `device.rs` is the hardware side, `settings.rs` and `journal.rs` run on any computer.

Panasonic command reference: [bitfocus/companion-module-panasonic-cameras](https://github.com/bitfocus/companion-module-panasonic-cameras).
