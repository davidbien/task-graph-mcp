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

/// How long a seat that holds a task may do nothing at all before its coordinator is told. Builds and test runs take
/// up to an hour, but those `tg-cpus` knows of are left out before.
pub const IDLE_AFTER_MS: i64 = 40 * 60_000;
/// A question asked this shortly before the seat stopped is what it waits on.
const ASKED_WITHIN_MS: i64 = 10 * 60_000;

/// Seats that hold a task and have stopped: their wait still beats, so nothing else tells. On 2026-12-28 six had
/// finished and lost the server's tools, and stood 40 minutes at the prompt unheard.
#[derive(Debug, Default)]
pub struct IdleWatch {
    /// When each was last seen at work: the poller lists a session for half an hour only.
    seen: HashMap<String, i64>,
    /// The last work a seat was told of.
    told: HashMap<String, i64>,
}

impl IdleWatch {
    /// `holding`: each seat, the task it works on, and when it last asked something of it. `active`: when each session
    /// was last seen at work, read at `read_at`. The seats to tell of now, each once until it has worked again:
    /// ( seat, task, last at work ).
    pub fn check(
        &mut self,
        holding: &[(String, String, i64)],
        active: &HashMap<String, i64>,
        read_at: i64,
        now: i64,
    ) -> Vec<(String, String, i64)> {
        if now - read_at > DEAF_AFTER_MS {
            return Vec::new(); // the poller has stopped: its times say nothing
        }
        for (seat, at) in active {
            self.seen.insert(seat.clone(), *at);
        }
        // Forgotten after a day, whoever it was.
        self.seen.retain(|_, at| now - *at < 24 * 3_600_000);
        let seen = &self.seen;
        self.told.retain(|s, at| seen.get(s) == Some(at));
        let mut out = Vec::new();
        for (seat, task, asked) in holding {
            let Some(at) = self.seen.get(seat).copied() else {
                continue;
            };
            if read_at - at >= IDLE_AFTER_MS
                && *asked < at - ASKED_WITHIN_MS
                && !self.told.contains_key(seat)
            {
                self.told.insert(seat.clone(), at);
                out.push((seat.clone(), task.clone(), at));
            }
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

    #[test]
    fn a_seat_that_stopped_with_its_task_is_told_of_once() {
        let mut w = IdleWatch::default();
        let hold = |seat: &str, asked| (seat.to_string(), "A".to_string(), asked);
        let holding = [hold("w1", 0), hold("asked", T - 3 * M), hold("unseen", 0)];
        let mut active = HashMap::from([("w1".to_string(), T), ("asked".to_string(), T)]);
        assert!(
            w.check(&holding, &active, T + 25 * M, T + 25 * M)
                .is_empty()
        );
        // The poller lists it no longer: its last work is remembered. The one that asked waits for its answer.
        active.clear();
        assert!(
            w.check(&holding, &active, T + 39 * M, T + 39 * M)
                .is_empty()
        );
        let told = vec![("w1".to_string(), "A".to_string(), T)];
        assert_eq!(w.check(&holding, &active, T + 40 * M, T + 41 * M), told);
        // Once, though its own run hid it meanwhile.
        assert!(w.check(&[], &active, T + 42 * M, T + 42 * M).is_empty());
        assert!(
            w.check(&holding, &active, T + 43 * M, T + 43 * M)
                .is_empty()
        );
        // At work again, then stopped again; the poller's word being old, nothing is known.
        active.insert("w1".into(), T + 50 * M);
        assert!(
            w.check(&holding, &active, T + 50 * M, T + 50 * M)
                .is_empty()
        );
        assert!(
            w.check(&holding, &active, T + 90 * M, T + 99 * M)
                .is_empty()
        );
        assert_eq!(
            w.check(&holding[..1], &active, T + 90 * M, T + 90 * M)
                .len(),
            1
        );
    }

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
