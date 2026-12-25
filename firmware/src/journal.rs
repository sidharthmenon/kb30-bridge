//! Recent log lines and latest status, kept in memory for the settings page.

use crate::bridge::{Event, StatusField};
use serde::Serialize;
use std::collections::VecDeque;
use std::time::Instant;

const MAX_LINES: usize = 120;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Line {
    pub n: u32,
    pub text: String,
    pub raw: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    pub ok: bool,
    pub text: String,
    pub age_s: u64,
}

#[derive(Default)]
pub struct Journal {
    lines: VecDeque<Line>,
    last: u32,
    statuses: [Option<(bool, String, Instant)>; 3],
    /// Raw packets arrive many times a second and would push out everything else,
    /// so they are kept only while someone looks at them.
    pub keep_raw: bool,
}

impl Journal {
    pub fn record(&mut self, event: Event) {
        match event {
            // One camera per board, so its name would only repeat on every line.
            Event::Log { text, raw, .. } => {
                if raw && !self.keep_raw {
                    return;
                }
                if self.lines.len() == MAX_LINES {
                    self.lines.pop_front();
                }
                self.last += 1;
                self.lines.push_back(Line { n: self.last, text, raw });
            }
            Event::Status { field, ok, text, .. } => {
                self.statuses[field as usize] = Some((ok, text, Instant::now()));
            }
        }
    }

    /// Lines after number `after`; all of them if the board restarted since.
    pub fn since(&self, after: u32) -> Vec<Line> {
        let after = if after > self.last { 0 } else { after };
        self.lines.iter().filter(|line| line.n > after).cloned().collect()
    }

    pub fn status(&self, field: StatusField) -> Option<Status> {
        let (ok, text, at) = self.statuses[field as usize].as_ref()?;
        Some(Status { ok: *ok, text: text.clone(), age_s: at.elapsed().as_secs() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(text: &str, raw: bool) -> Event {
        Event::Log { camera: "Cam".into(), text: text.into(), raw }
    }

    fn texts(lines: Vec<Line>) -> Vec<String> {
        lines.into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn page_gets_only_lines_it_has_not_seen() {
        let mut j = Journal::default();
        for t in ["a", "b", "c"] {
            j.record(log(t, false));
        }
        assert_eq!(texts(j.since(0)), ["a", "b", "c"]);
        assert_eq!(texts(j.since(2)), ["c"]);
        assert_eq!(texts(j.since(3)), Vec::<String>::new());
    }

    #[test]
    fn page_open_across_a_restart_gets_the_new_log() {
        let mut j = Journal::default();
        j.record(log("fresh", false));
        assert_eq!(texts(j.since(57)), ["fresh"]);
    }

    #[test]
    fn oldest_lines_are_forgotten_so_memory_stays_bounded() {
        let mut j = Journal::default();
        for i in 1..=(MAX_LINES + 5) {
            j.record(log(&i.to_string(), false));
        }
        let lines = j.since(0);
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!((lines[0].text.as_str(), lines[0].n), ("6", 6));
    }

    #[test]
    fn raw_packets_are_kept_only_on_request() {
        let mut j = Journal::default();
        j.record(log("rx 1", true));
        j.keep_raw = true;
        j.record(log("rx 2", true));
        assert_eq!(texts(j.since(0)), ["rx 2"]);
        assert!(j.since(0)[0].raw);
    }

    #[test]
    fn latest_status_per_field() {
        let mut j = Journal::default();
        assert_eq!(j.status(StatusField::Camera), None);
        let status = |ok, text: &str| Event::Status { index: 0, field: StatusField::Camera, ok, text: text.into() };
        j.record(status(true, "camera OK"));
        j.record(status(false, "no reply"));
        assert_eq!(j.status(StatusField::Camera), Some(Status { ok: false, text: "no reply".into(), age_s: 0 }));
        assert_eq!(j.status(StatusField::Kb30), None);
        assert!(j.since(0).is_empty());
    }
}
