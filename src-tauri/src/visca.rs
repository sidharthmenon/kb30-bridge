//! VISCA side of the bridge: datagram framing and the VISCA -> Panasonic AW translation table.
//! Pure functions, no I/O. Input is untrusted LAN traffic, so nothing here may panic.

/// How a datagram arrived, so the reply can go back in the same form.
#[derive(Debug, Clone, PartialEq)]
pub enum Framing {
    /// Bare VISCA bytes, no header.
    Raw,
    /// Sony VISCA over IP: 8-byte header carrying this sequence number.
    Sony { seq: [u8; 4] },
}

#[derive(Debug, PartialEq)]
pub enum Packet<'a> {
    /// One or more VISCA messages (each `8x ... FF`).
    Visca { framing: Framing, messages: Vec<&'a [u8]> },
    /// Sony control command (payload type 0x0200), e.g. `01` = reset sequence number.
    Control { seq: [u8; 4], payload: &'a [u8] },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Slot {
    PanTilt,
    Zoom,
    Focus,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Endpoint {
    /// `/cgi-bin/aw_ptz?cmd=%23<CMD>&res=1`
    Ptz,
    /// `/cgi-bin/aw_cam?cmd=<CMD>&res=1`
    Cam,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Continuous movement; only the latest value per slot matters.
    Motion(Slot, String),
    /// Discrete command; must be delivered once, in order.
    OneShot(Endpoint, String),
    /// Inquiry answered locally; payload goes back to the controller as is.
    Reply(Vec<u8>),
    /// Understood as a command but not forwarded (unmapped, or out of range). Still ACKed.
    Skip(String),
    /// Inquiry with no canned answer.
    UnknownInquiry,
}

/// Calibration knobs: the largest speed value the controller sends for each axis,
/// and the shift between controller preset numbers and Panasonic preset indexes.
#[derive(Debug, Clone)]
pub struct Tuning {
    pub pan_max: u8,
    pub tilt_max: u8,
    pub zoom_max: u8,
    pub focus_max: u8,
    pub preset_offset: i16,
}

/// What the bridge believes about a camera, used for toggles and inquiry answers.
#[derive(Debug, Clone)]
pub struct CamState {
    pub autofocus: bool,
    pub power: bool,
}

impl Default for CamState {
    fn default() -> Self {
        CamState { autofocus: true, power: true }
    }
}

const TYPE_COMMAND: [u8; 2] = [0x01, 0x00];
const TYPE_INQUIRY: [u8; 2] = [0x01, 0x10];
const TYPE_REPLY: [u8; 2] = [0x01, 0x11];
const TYPE_DEVICE_SETTING: [u8; 2] = [0x01, 0x20];
const TYPE_CONTROL: [u8; 2] = [0x02, 0x00];
const TYPE_CONTROL_REPLY: [u8; 2] = [0x02, 0x01];
const HEADER: usize = 8;

pub fn parse(datagram: &[u8]) -> Option<Packet<'_>> {
    if let (Some(kind), Some(seq), Some(body)) =
        (datagram.get(..2), datagram.get(4..HEADER), datagram.get(HEADER..))
    {
        let seq = [seq[0], seq[1], seq[2], seq[3]];
        if kind == TYPE_CONTROL {
            return (!body.is_empty()).then_some(Packet::Control { seq, payload: body });
        }
        if kind == TYPE_COMMAND || kind == TYPE_INQUIRY || kind == TYPE_DEVICE_SETTING {
            let messages = split_messages(body);
            return (!messages.is_empty())
                .then_some(Packet::Visca { framing: Framing::Sony { seq }, messages });
        }
    }
    let messages = split_messages(datagram);
    (!messages.is_empty()).then_some(Packet::Visca { framing: Framing::Raw, messages })
}

/// Complete VISCA messages only: each starts `8x` and ends `FF`.
fn split_messages(bytes: &[u8]) -> Vec<&[u8]> {
    bytes
        .split_inclusive(|b| *b == 0xFF)
        .filter(|m| m.len() >= 2 && m[0] & 0xF0 == 0x80 && m[m.len() - 1] == 0xFF)
        .collect()
}

fn with_header(kind: [u8; 2], seq: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(&kind);
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(&seq);
    out.extend_from_slice(payload);
    out
}

/// Wraps a VISCA reply payload for the wire.
pub fn frame_reply(framing: &Framing, payload: &[u8]) -> Vec<u8> {
    match framing {
        Framing::Raw => payload.to_vec(),
        Framing::Sony { seq } => with_header(TYPE_REPLY, *seq, payload),
    }
}

/// Reply to a Sony control command.
pub fn control_reply(seq: [u8; 4], payload: &[u8]) -> Vec<u8> {
    with_header(TYPE_CONTROL_REPLY, seq, payload)
}

/// First reply byte: device `x` answers as `(x + 8) << 4`. Anything but 1..=7 answers as device 1.
fn reply_address(message: &[u8]) -> u8 {
    match message.first().map(|b| b & 0x0F) {
        Some(x @ 1..=7) => (x + 8) << 4,
        _ => 0x90,
    }
}

/// `z0 41 FF` for the device addressed by `message`.
pub fn ack(message: &[u8]) -> Vec<u8> {
    vec![reply_address(message), 0x41, 0xFF]
}

/// `z0 51 FF`.
pub fn completion(message: &[u8]) -> Vec<u8> {
    vec![reply_address(message), 0x51, 0xFF]
}

/// `z0 60 02 FF` (syntax error).
pub fn syntax_error(message: &[u8]) -> Vec<u8> {
    vec![reply_address(message), 0x60, 0x02, 0xFF]
}

/// Controller speed `value` out of `max` -> Panasonic magnitude 1..=49 (rounded half up).
fn magnitude(value: u8, max: u8) -> i32 {
    let max = i32::from(max.max(1));
    let value = i32::from(value).clamp(0, max);
    ((value * 49 * 2 + max) / (2 * max)).clamp(1, 49)
}

/// Zoom/focus drive byte: `00` stop, `02`/`03` standard speed, `2p`/`3p` variable speed p.
/// Returns the Panasonic value 01..=99 where `2x` (tele / far) is above 50.
fn lens_speed(byte: u8, max: u8) -> Option<i32> {
    let step = |p: u8| magnitude(p.saturating_add(1), max.saturating_add(1));
    match byte {
        0x00 => Some(50),
        0x02 => Some(50 + step(max / 2)),
        0x03 => Some(50 - step(max / 2)),
        0x20..=0x2F => Some(50 + step(byte & 0x0F)),
        0x30..=0x3F => Some(50 - step(byte & 0x0F)),
        _ => None,
    }
}

pub fn translate(message: &[u8], tuning: &Tuning, state: &mut CamState) -> Outcome {
    let ptz = |cmd: String| Outcome::OneShot(Endpoint::Ptz, cmd);
    let cam = |cmd: &str| Outcome::OneShot(Endpoint::Cam, cmd.to_string());
    let unmapped = || Outcome::Skip("unmapped".to_string());
    // Everything after the address byte, without the FF terminator.
    let body = match message {
        [_, body @ .., 0xFF] => body,
        _ => return unmapped(),
    };
    let reply = |data: &[u8]| {
        let mut r = vec![reply_address(message), 0x50];
        r.extend_from_slice(data);
        r.push(0xFF);
        Outcome::Reply(r)
    };

    match *body {
        // Pan-tilt drive: speeds, then direction per axis (01 left/up, 02 right/down, 03 stop).
        [0x01, 0x06, 0x01, pan_speed, tilt_speed, pan_dir, tilt_dir] => {
            let pan = match pan_dir {
                0x01 => 50 - magnitude(pan_speed, tuning.pan_max),
                0x02 => 50 + magnitude(pan_speed, tuning.pan_max),
                _ => 50,
            };
            let tilt = match tilt_dir {
                0x01 => 50 + magnitude(tilt_speed, tuning.tilt_max),
                0x02 => 50 - magnitude(tilt_speed, tuning.tilt_max),
                _ => 50,
            };
            Outcome::Motion(Slot::PanTilt, format!("PTS{pan:02}{tilt:02}"))
        }
        [0x01, 0x04, 0x07, b] => match lens_speed(b, tuning.zoom_max) {
            Some(v) => Outcome::Motion(Slot::Zoom, format!("Z{v:02}")),
            None => unmapped(),
        },
        [0x01, 0x04, 0x08, b] => match lens_speed(b, tuning.focus_max) {
            Some(v) => Outcome::Motion(Slot::Focus, format!("F{v:02}")),
            None => unmapped(),
        },
        // Focus mode: 02 auto, 03 manual, 10 toggle.
        [0x01, 0x04, 0x38, mode @ (0x02 | 0x03 | 0x10)] => {
            state.autofocus = match mode {
                0x02 => true,
                0x03 => false,
                _ => !state.autofocus,
            };
            cam(if state.autofocus { "OAF:1" } else { "OAF:0" })
        }
        [0x01, 0x04, 0x18, 0x01] => cam("OSE:69:1"),
        // Preset: 00 clear, 01 save, 02 recall.
        [0x01, 0x04, 0x3F, op @ 0x00..=0x02, number] => {
            let index = i16::from(number) + tuning.preset_offset;
            if !(0..=99).contains(&index) {
                return Outcome::Skip(format!(
                    "preset {number} maps to Panasonic index {index}, outside 0-99"
                ));
            }
            let letter = ['C', 'M', 'R'][usize::from(op)];
            ptz(format!("{letter}{index:02}"))
        }
        [0x01, 0x06, 0x04] => ptz("APC80008000".to_string()),
        [0x01, 0x04, 0x00, power @ (0x02 | 0x03)] => {
            state.power = power == 0x02;
            ptz(format!("O{}", u8::from(state.power)))
        }

        // Inquiries, answered from what the bridge knows.
        [0x09, 0x04, 0x00] => reply(&[if state.power { 0x02 } else { 0x03 }]),
        [0x09, 0x04, 0x38] => reply(&[if state.autofocus { 0x02 } else { 0x03 }]),
        // Version: vendor 0001, model 0511, ROM 0100, max socket 02.
        [0x09, 0x00, 0x02] => reply(&[0x00, 0x01, 0x05, 0x11, 0x01, 0x00, 0x02]),
        [0x09, 0x04, 0x47] => reply(&[0; 4]),
        [0x09, 0x06, 0x12] => reply(&[0; 8]),
        [0x09, ..] => Outcome::UnknownInquiry,

        _ => unmapped(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuning() -> Tuning {
        Tuning { pan_max: 24, tilt_max: 20, zoom_max: 7, focus_max: 7, preset_offset: -1 }
    }

    fn tr(message: &[u8]) -> Outcome {
        translate(message, &tuning(), &mut CamState::default())
    }

    fn ptz(cmd: &str) -> Outcome {
        Outcome::OneShot(Endpoint::Ptz, cmd.into())
    }

    // ---- framing ----

    #[test]
    fn parses_sony_command_with_header() {
        let d = [0x01, 0x00, 0x00, 0x05, 0, 0, 0, 7, 0x81, 0x01, 0x06, 0x04, 0xFF];
        assert_eq!(
            parse(&d),
            Some(Packet::Visca {
                framing: Framing::Sony { seq: [0, 0, 0, 7] },
                messages: vec![&d[8..]],
            })
        );
    }

    #[test]
    fn parses_sony_inquiry_with_header() {
        let d = [0x01, 0x10, 0x00, 0x05, 0, 0, 1, 0, 0x81, 0x09, 0x04, 0x00, 0xFF];
        assert_eq!(
            parse(&d),
            Some(Packet::Visca {
                framing: Framing::Sony { seq: [0, 0, 1, 0] },
                messages: vec![&d[8..]],
            })
        );
    }

    #[test]
    fn parses_sony_control_reset() {
        let d = [0x02, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0x01];
        assert_eq!(parse(&d), Some(Packet::Control { seq: [0, 0, 0, 0], payload: &d[8..] }));
    }

    #[test]
    fn parses_raw_visca_without_header() {
        let d = [0x81, 0x01, 0x06, 0x04, 0xFF];
        assert_eq!(parse(&d), Some(Packet::Visca { framing: Framing::Raw, messages: vec![&d[..]] }));
    }

    #[test]
    fn splits_several_raw_messages_in_one_datagram() {
        let d = [0x81, 0x01, 0x06, 0x04, 0xFF, 0x81, 0x09, 0x04, 0x00, 0xFF];
        assert_eq!(
            parse(&d),
            Some(Packet::Visca { framing: Framing::Raw, messages: vec![&d[..5], &d[5..]] })
        );
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        let cases: [&[u8]; 9] = [
            &[],
            &[0xFF],
            &[0x81],
            &[0x81, 0x01, 0x06],                           // no terminator
            &[0x01, 0x00],                                 // header cut short
            &[0x01, 0x00, 0x00, 0x05, 0, 0, 0, 1],         // header, no payload
            &[0x01, 0x00, 0xFF, 0xFF, 0, 0, 0, 1, 0x81],   // length lies, no terminator
            &[0x02, 0x00, 0x00, 0x01, 0, 0, 0],            // control cut short
            &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99],
        ];
        for c in cases {
            assert_eq!(parse(c), None, "{c:02X?}");
        }
    }

    #[test]
    fn translate_survives_every_short_or_odd_message() {
        // Every prefix of every known command, plus byte noise, must return without panicking.
        let known: [&[u8]; 6] = [
            &[0x81, 0x01, 0x06, 0x01, 0x0C, 0x0A, 0x02, 0x03, 0xFF],
            &[0x81, 0x01, 0x04, 0x07, 0x27, 0xFF],
            &[0x81, 0x01, 0x04, 0x3F, 0x02, 0x05, 0xFF],
            &[0x81, 0x01, 0x04, 0x38, 0x10, 0xFF],
            &[0x81, 0x09, 0x06, 0x12, 0xFF],
            &[0x81, 0x01, 0x04, 0x00, 0x02, 0xFF],
        ];
        for k in known {
            for n in 0..=k.len() {
                tr(&k[..n]);
            }
        }
        for b in 0..=255u8 {
            tr(&[0x81, 0x01, b, b, b, b, b, b, 0xFF]);
            tr(&[b, b, b]);
        }
    }

    #[test]
    fn sony_reply_carries_reply_type_length_and_same_sequence() {
        let out = frame_reply(&Framing::Sony { seq: [0, 0, 0, 7] }, &[0x90, 0x41, 0xFF]);
        assert_eq!(out, [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 7, 0x90, 0x41, 0xFF]);
    }

    #[test]
    fn raw_reply_is_bare_payload() {
        assert_eq!(frame_reply(&Framing::Raw, &[0x90, 0x51, 0xFF]), [0x90, 0x51, 0xFF]);
    }

    #[test]
    fn control_reply_uses_control_reply_type() {
        assert_eq!(control_reply([0, 0, 0, 9], &[0x01]), [0x02, 0x01, 0x00, 0x01, 0, 0, 0, 9, 0x01]);
    }

    #[test]
    fn ack_completion_and_error_address_the_sender_device() {
        let m = [0x81, 0x01, 0x06, 0x04, 0xFF];
        assert_eq!(ack(&m), [0x90, 0x41, 0xFF]);
        assert_eq!(completion(&m), [0x90, 0x51, 0xFF]);
        assert_eq!(syntax_error(&m), [0x90, 0x60, 0x02, 0xFF]);
        // serial-style address 2 answers as device 2
        assert_eq!(ack(&[0x82, 0x01, 0x06, 0x04, 0xFF]), [0xA0, 0x41, 0xFF]);
        // broadcast and empty input fall back to device 1
        assert_eq!(ack(&[0x88, 0x30, 0x01, 0xFF]), [0x90, 0x41, 0xFF]);
        assert_eq!(ack(&[]), [0x90, 0x41, 0xFF]);
    }

    // ---- pan / tilt ----

    fn drive(pan_speed: u8, tilt_speed: u8, pan_dir: u8, tilt_dir: u8) -> Outcome {
        tr(&[0x81, 0x01, 0x06, 0x01, pan_speed, tilt_speed, pan_dir, tilt_dir, 0xFF])
    }

    fn pt(cmd: &str) -> Outcome {
        Outcome::Motion(Slot::PanTilt, cmd.into())
    }

    #[test]
    fn joystick_right_at_half_speed() {
        assert_eq!(drive(12, 10, 0x02, 0x03), pt("PTS7550"));
    }

    #[test]
    fn joystick_stop() {
        assert_eq!(drive(12, 10, 0x03, 0x03), pt("PTS5050"));
    }

    #[test]
    fn joystick_full_speed_reaches_panasonic_limits() {
        assert_eq!(drive(24, 20, 0x01, 0x01), pt("PTS0199")); // left + up
        assert_eq!(drive(24, 20, 0x02, 0x02), pt("PTS9901")); // right + down
    }

    #[test]
    fn joystick_slowest_speed_still_moves() {
        assert_eq!(drive(1, 1, 0x02, 0x01), pt("PTS5252"));
    }

    #[test]
    fn joystick_speed_above_configured_max_is_clamped() {
        assert_eq!(drive(0x7F, 0x7F, 0x02, 0x01), pt("PTS9999"));
    }

    #[test]
    fn joystick_zero_speed_with_direction_moves_at_minimum() {
        assert_eq!(drive(0, 0, 0x01, 0x02), pt("PTS4949"));
    }

    #[test]
    fn joystick_unknown_direction_byte_means_stop_on_that_axis() {
        assert_eq!(drive(12, 10, 0x07, 0x01), pt("PTS5075"));
    }

    // ---- zoom / focus ----

    fn zoom(b: u8) -> Outcome {
        tr(&[0x81, 0x01, 0x04, 0x07, b, 0xFF])
    }

    fn focus(b: u8) -> Outcome {
        tr(&[0x81, 0x01, 0x04, 0x08, b, 0xFF])
    }

    #[test]
    fn zoom_stop_tele_wide() {
        assert_eq!(zoom(0x00), Outcome::Motion(Slot::Zoom, "Z50".into()));
        assert_eq!(zoom(0x27), Outcome::Motion(Slot::Zoom, "Z99".into())); // tele, fastest
        assert_eq!(zoom(0x37), Outcome::Motion(Slot::Zoom, "Z01".into())); // wide, fastest
        assert_eq!(zoom(0x20), Outcome::Motion(Slot::Zoom, "Z56".into())); // tele, slowest
        assert_eq!(zoom(0x30), Outcome::Motion(Slot::Zoom, "Z44".into())); // wide, slowest
    }

    #[test]
    fn zoom_standard_speed_is_mid_speed() {
        assert_eq!(zoom(0x02), Outcome::Motion(Slot::Zoom, "Z75".into()));
        assert_eq!(zoom(0x03), Outcome::Motion(Slot::Zoom, "Z25".into()));
    }

    #[test]
    fn focus_stop_far_near() {
        assert_eq!(focus(0x00), Outcome::Motion(Slot::Focus, "F50".into()));
        assert_eq!(focus(0x27), Outcome::Motion(Slot::Focus, "F99".into())); // far
        assert_eq!(focus(0x37), Outcome::Motion(Slot::Focus, "F01".into())); // near
        assert_eq!(focus(0x02), Outcome::Motion(Slot::Focus, "F75".into()));
        assert_eq!(focus(0x03), Outcome::Motion(Slot::Focus, "F25".into()));
    }

    // ---- focus mode ----

    #[test]
    fn focus_auto_and_manual() {
        assert_eq!(tr(&[0x81, 0x01, 0x04, 0x38, 0x02, 0xFF]), Outcome::OneShot(Endpoint::Cam, "OAF:1".into()));
        assert_eq!(tr(&[0x81, 0x01, 0x04, 0x38, 0x03, 0xFF]), Outcome::OneShot(Endpoint::Cam, "OAF:0".into()));
    }

    #[test]
    fn focus_toggle_flips_tracked_mode_each_time() {
        let mut s = CamState::default(); // starts in auto
        let toggle = [0x81, 0x01, 0x04, 0x38, 0x10, 0xFF];
        assert_eq!(translate(&toggle, &tuning(), &mut s), Outcome::OneShot(Endpoint::Cam, "OAF:0".into()));
        assert_eq!(translate(&toggle, &tuning(), &mut s), Outcome::OneShot(Endpoint::Cam, "OAF:1".into()));
    }

    #[test]
    fn one_push_autofocus() {
        assert_eq!(tr(&[0x81, 0x01, 0x04, 0x18, 0x01, 0xFF]), Outcome::OneShot(Endpoint::Cam, "OSE:69:1".into()));
    }

    // ---- presets ----

    fn preset(op: u8, n: u8) -> Outcome {
        tr(&[0x81, 0x01, 0x04, 0x3F, op, n, 0xFF])
    }

    #[test]
    fn preset_recall_save_clear_apply_offset() {
        assert_eq!(preset(0x02, 5), ptz("R04"));
        assert_eq!(preset(0x01, 5), ptz("M04"));
        assert_eq!(preset(0x00, 5), ptz("C04"));
        assert_eq!(preset(0x02, 100), ptz("R99"));
    }

    #[test]
    fn preset_outside_panasonic_range_is_skipped_not_sent() {
        assert!(matches!(preset(0x02, 0), Outcome::Skip(_))); // 0 - 1 = -1
        assert!(matches!(preset(0x02, 101), Outcome::Skip(_))); // 100 > 99
    }

    #[test]
    fn preset_offset_is_configurable() {
        let t = Tuning { preset_offset: 0, ..tuning() };
        let out = translate(&[0x81, 0x01, 0x04, 0x3F, 0x02, 0x05, 0xFF], &t, &mut CamState::default());
        assert_eq!(out, ptz("R05"));
    }

    // ---- home / power ----

    #[test]
    fn home_goes_to_panasonic_centre() {
        assert_eq!(tr(&[0x81, 0x01, 0x06, 0x04, 0xFF]), ptz("APC80008000"));
    }

    #[test]
    fn power_on_and_standby() {
        assert_eq!(tr(&[0x81, 0x01, 0x04, 0x00, 0x02, 0xFF]), ptz("O1"));
        assert_eq!(tr(&[0x81, 0x01, 0x04, 0x00, 0x03, 0xFF]), ptz("O0"));
    }

    // ---- inquiries ----

    #[test]
    fn power_inquiry_reports_tracked_power() {
        let mut s = CamState::default();
        let inq = [0x81, 0x09, 0x04, 0x00, 0xFF];
        assert_eq!(translate(&inq, &tuning(), &mut s), Outcome::Reply(vec![0x90, 0x50, 0x02, 0xFF]));
        translate(&[0x81, 0x01, 0x04, 0x00, 0x03, 0xFF], &tuning(), &mut s); // standby
        assert_eq!(translate(&inq, &tuning(), &mut s), Outcome::Reply(vec![0x90, 0x50, 0x03, 0xFF]));
    }

    #[test]
    fn focus_mode_inquiry_reports_tracked_mode() {
        let mut s = CamState::default();
        let inq = [0x81, 0x09, 0x04, 0x38, 0xFF];
        assert_eq!(translate(&inq, &tuning(), &mut s), Outcome::Reply(vec![0x90, 0x50, 0x02, 0xFF]));
        translate(&[0x81, 0x01, 0x04, 0x38, 0x03, 0xFF], &tuning(), &mut s); // manual
        assert_eq!(translate(&inq, &tuning(), &mut s), Outcome::Reply(vec![0x90, 0x50, 0x03, 0xFF]));
    }

    #[test]
    fn version_and_position_inquiries_get_well_formed_answers() {
        // version: y0 50 + 7 data bytes + FF
        match tr(&[0x81, 0x09, 0x00, 0x02, 0xFF]) {
            Outcome::Reply(r) => {
                assert_eq!(r.len(), 10);
                assert_eq!((r[0], r[1], r[9]), (0x90, 0x50, 0xFF));
            }
            o => panic!("{o:?}"),
        }
        // zoom position: 4 nibbles
        assert_eq!(tr(&[0x81, 0x09, 0x04, 0x47, 0xFF]), Outcome::Reply(vec![0x90, 0x50, 0, 0, 0, 0, 0xFF]));
        // pan/tilt position: 4 + 4 nibbles
        assert_eq!(
            tr(&[0x81, 0x09, 0x06, 0x12, 0xFF]),
            Outcome::Reply(vec![0x90, 0x50, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF])
        );
    }

    #[test]
    fn unknown_inquiry_is_reported_as_such() {
        assert_eq!(tr(&[0x81, 0x09, 0x7E, 0x7E, 0x00, 0xFF]), Outcome::UnknownInquiry);
    }

    #[test]
    fn unmapped_command_is_skipped() {
        assert!(matches!(tr(&[0x81, 0x01, 0x04, 0x33, 0x02, 0xFF]), Outcome::Skip(_))); // backlight
        assert!(matches!(tr(&[0x81, 0x01, 0x06, 0x05, 0xFF]), Outcome::Skip(_))); // pan/tilt reset
    }
}
