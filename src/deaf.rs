//! A coordinator nobody can reach ( David, 2026-12-26: "you should get every single message" ): its `tg-wait` died
//! with its session's background shells, so events pile up unread and nothing inside the session can wake it. The
//! wait refreshes the seat's heartbeat, so a coordinator with neither a heartbeat nor any activity in its session for
//! some minutes is deaf, and the supervisor's phone is told, once.

use std::collections::HashMap;

/// How long a coordinator may be silent. The quota poller reads sessions every 2 minutes, so less would call a working
/// one deaf.
pub const DEAF_AFTER_MS: i64 = 5 * 60_000;

/// Checks further apart than this mean this machine slept: every heartbeat is old, and says nothing.
const GAP_MS: i64 = 3 * 60_000;

#[derive(Debug, Default)]
pub struct DeafWatch {
    /// When the checks began: the seats get DEAF_AFTER_MS from then to be heard.
    since: Option<i64>,
    last_check: i64,
    /// The silence a seat was told of: the time it was last heard.
    told: HashMap<String, i64>,
}

impl DeafWatch {
    /// `seats`: each coordinator and its last heartbeat. `active`: when each session was last seen at work.
    /// The seats to tell of now, with the time each was last heard.
    pub fn check(
        &mut self,
        seats: &[(String, i64)],
        active: &HashMap<String, i64>,
        now: i64,
    ) -> Vec<(String, i64)> {
        if self.since.is_none() || now - self.last_check > GAP_MS {
            self.since = Some(now);
        }
        self.last_check = now;
        self.told.retain(|s, _| seats.iter().any(|(n, _)| n == s));
        if self.since.is_some_and(|s| now - s < DEAF_AFTER_MS) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (seat, beat) in seats {
            // Long gone when the server started: no news.
            if now - beat > crate::types::SEAT_DROP_AFTER_S * 1000 {
                continue;
            }
            let heard = active.get(seat).map_or(*beat, |a| *a.max(beat));
            if now - heard < DEAF_AFTER_MS || self.told.get(seat) == Some(beat) {
                continue;
            }
            self.told.insert(seat.clone(), *beat);
            out.push((seat.clone(), heard));
        }
        out
    }
}

/// The phone's title and text.
pub fn notice(seat: &str, heard: i64, now: i64, linked: bool) -> (String, String) {
    let min = (now - heard) / 60_000;
    let how = if linked {
        "Tap to open it and type anything"
    } else {
        "Open it and type anything"
    };
    (
        format!("{seat} no longer hears messages"),
        format!(
            "Nothing from it for {min} minutes: its wait has stopped. {how}, and it starts listening again. \
             If you closed it yourself, ignore this."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    const M: i64 = 60_000;
    const T: i64 = 1_798_000_000_000;

    fn run(w: &mut DeafWatch, beat: i64, active: Option<i64>, now: i64) -> usize {
        let active = active.map(|a| ("orc".to_string(), T + a * M));
        w.check(
            &[("orc".to_string(), T + beat * M)],
            &active.into_iter().collect(),
            T + now * M,
        )
        .len()
    }

    #[test]
    fn a_deaf_coordinator_is_told_of_once() {
        let mut w = DeafWatch::default();
        let mut told = Vec::new();
        for now in 0..60 {
            // Heard until minute 10, silent, back at 30, silent again from 40.
            let beat = match now {
                0..=10 => now,
                11..=29 => 10,
                30..=40 => now,
                _ => 40,
            };
            if run(&mut w, beat, None, now) > 0 {
                told.push(now);
            }
        }
        assert_eq!(told, [15, 45]);
    }

    #[test]
    fn a_session_at_work_is_not_deaf() {
        let mut w = DeafWatch::default();
        for now in 0..20 {
            assert_eq!(run(&mut w, 0, Some(now - 3), now), 0);
        }
        // The turn ended and no wait was started.
        assert_eq!(run(&mut w, 0, Some(16), 21), 1);
        assert_eq!(run(&mut w, 0, Some(16), 22), 0);
    }

    #[test]
    fn a_start_and_a_sleep_give_the_seats_time() {
        let mut w = DeafWatch::default();
        assert_eq!(run(&mut w, -10, None, 0), 0);
        assert_eq!(run(&mut w, 1, None, 2), 0);
        // This machine slept for an hour.
        assert_eq!(run(&mut w, 40, None, 62), 0);
        for now in 63..67 {
            assert_eq!(run(&mut w, 40, None, now), 0);
        }
        assert_eq!(run(&mut w, 40, None, 67), 1);
        // One which was gone long before is no news.
        let mut w = DeafWatch::default();
        for now in 0..10 {
            assert_eq!(run(&mut w, -40, None, now), 0);
        }
    }

    #[test]
    fn the_text_says_what_to_do() {
        let (title, body) = notice("linux-invalid", T, T + 5 * M, true);
        assert_eq!(title, "linux-invalid no longer hears messages");
        assert!(body.starts_with("Nothing from it for 5 minutes"), "{body}");
        assert!(body.contains("Tap to open it"), "{body}");
        assert!(!notice("a", T, T, false).1.contains("Tap"));
    }
}
