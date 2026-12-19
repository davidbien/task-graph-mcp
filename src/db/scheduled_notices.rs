//! Scheduled notices ( N1, V015 ): a notice with a time. The server keeps it and, from its scheduler loop
//! ( `fire_due_notices`, every few seconds in the HTTP server ), posts it at `due_at` exactly as
//! `POST /api/notices` would: one `notice` worker event per addressee, waking its `tg-wait`. `repeat = "daily"`
//! posts it again each day at the same local wall-clock time. A notice due while the server was down goes out
//! once when it comes back, marked late; a daily one then moves to its next day.

use super::{Database, now_ms};
use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// A notice posted later than this after its time says so in its text.
const LATE_AFTER_MS: i64 = 5 * 60 * 1000;

/// One scheduled notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledNotice {
    pub id: i64,
    pub to: Vec<String>,
    pub except: Vec<String>,
    pub from: String,
    pub text: String,
    pub hold: bool,
    /// When it is next due ( ms since the epoch ); for a sent one-shot, when it was due.
    pub due_at: i64,
    /// `due_at` as local time, `YYYY-MM-DD HH:MM`.
    pub due_local: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat: Option<String>,
    /// scheduled, sent ( a one-shot that went out ) or cancelled.
    pub status: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sent_at: Option<i64>,
    pub sent_count: i64,
    /// The seats it last went to ( or was held for ).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sent_to: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled_at: Option<i64>,
}

/// What one firing did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FiredNotice {
    pub id: i64,
    pub sent_to: Vec<String>,
    pub held_for: Vec<String>,
    pub late: bool,
    /// Who scheduled it, and the seats it was held for because they were not connected ( not those busy ).
    pub from: String,
    pub absent: Vec<String>,
}

/// The local wall-clock form of a time, `YYYY-MM-DD HH:MM`.
pub fn local_label(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn local_ms(naive: NaiveDateTime) -> Result<i64> {
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|t| t.timestamp_millis())
        .ok_or_else(|| anyhow!("{} does not exist in local time", naive))
}

/// Parse when a notice is due, relative to `now` ( ms ): an RFC 3339 time; a local `YYYY-MM-DD HH:MM`
/// ( or with `T` ); a local `HH:MM`, its next occurrence ( today if still ahead, else tomorrow ); or `+N`
/// with `m` or `h` ( `+90m`, `+2h` ). A time already past is refused.
pub fn parse_due(s: &str, now: i64) -> Result<i64> {
    let s = s.trim();
    let due = if let Some(rel) = s.strip_prefix('+') {
        let (num, unit) = rel.split_at(rel.len().saturating_sub(1));
        let n: i64 = num
            .trim()
            .parse()
            .map_err(|_| anyhow!("'{}': a relative time is +N with m or h, e.g. +90m", s))?;
        let mins = match unit {
            "m" => n,
            "h" => n * 60,
            _ => bail!("'{}': a relative time is +N with m or h, e.g. +90m", s),
        };
        now + mins * 60_000
    } else if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        t.timestamp_millis()
    } else if let Ok(t) = NaiveDateTime::parse_from_str(&s.replace('T', " "), "%Y-%m-%d %H:%M") {
        local_ms(t)?
    } else if let Ok(t) = NaiveDateTime::parse_from_str(&s.replace('T', " "), "%Y-%m-%d %H:%M:%S") {
        local_ms(t)?
    } else if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M") {
        let today: NaiveDate = Local
            .timestamp_millis_opt(now)
            .single()
            .ok_or_else(|| anyhow!("bad clock"))?
            .date_naive();
        let mut due = local_ms(today.and_time(t))?;
        if due <= now {
            due = local_ms((today + Duration::days(1)).and_time(t))?;
        }
        due
    } else {
        bail!(
            "'{}': give the time as HH:MM ( local, next occurrence ), YYYY-MM-DD HH:MM ( local ), RFC 3339, or +N m/h",
            s
        )
    };
    if due < now - 60_000 {
        bail!("'{}' ( {} ) is already past", s, local_label(due));
    }
    Ok(due)
}

/// The next daily occurrence of `due` ( same local wall-clock time ) after `now`.
fn next_daily(due: i64, now: i64) -> Result<i64> {
    let mut wall = Local
        .timestamp_millis_opt(due)
        .single()
        .ok_or_else(|| anyhow!("bad due time"))?
        .naive_local();
    loop {
        wall += Duration::days(1);
        let next = local_ms(wall)?;
        if next > now {
            return Ok(next);
        }
    }
}

fn status_of(sent_at: Option<i64>, cancelled_at: Option<i64>) -> String {
    if cancelled_at.is_some() {
        "cancelled".into()
    } else if sent_at.is_some() {
        "sent".into()
    } else {
        "scheduled".into()
    }
}

fn row_to_notice(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledNotice> {
    let to_json: String = row.get("to_json")?;
    let except_json: String = row.get("except_json")?;
    let last_to: Option<String> = row.get("last_sent_to")?;
    let due_at: i64 = row.get("due_at")?;
    let sent_at: Option<i64> = row.get("sent_at")?;
    let cancelled_at: Option<i64> = row.get("cancelled_at")?;
    Ok(ScheduledNotice {
        id: row.get("id")?,
        to: serde_json::from_str(&to_json).unwrap_or_default(),
        except: serde_json::from_str(&except_json).unwrap_or_default(),
        from: row.get("from_id")?,
        text: row.get("text")?,
        hold: row.get::<_, i64>("hold")? != 0,
        due_at,
        due_local: local_label(due_at),
        repeat: row.get("repeat")?,
        status: status_of(sent_at, cancelled_at),
        created_at: row.get("created_at")?,
        last_sent_at: row.get("last_sent_at")?,
        sent_count: row.get("sent_count")?,
        last_sent_to: last_to.and_then(|s| serde_json::from_str(&s).ok()),
        cancelled_at,
    })
}

/// Normalise a repeat value: none, or `daily`.
pub fn parse_repeat(repeat: Option<&str>) -> Result<Option<String>> {
    match repeat.map(|r| r.trim().to_ascii_lowercase()) {
        None => Ok(None),
        Some(r) if r.is_empty() || r == "none" || r == "once" => Ok(None),
        Some(r) if r == "daily" => Ok(Some(r)),
        Some(r) => bail!("repeat '{}': only daily ( or none )", r),
    }
}

impl Database {
    /// Keep a notice to post at `due_at` ( and, with `repeat = daily`, each day after at the same local time ).
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_notice(
        &self,
        to: &[String],
        except: &[String],
        from: &str,
        text: &str,
        hold: bool,
        due_at: i64,
        repeat: Option<&str>,
    ) -> Result<ScheduledNotice> {
        let to: Vec<String> = to
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if to.is_empty() {
            bail!("`to` names no seat");
        }
        if from.trim().is_empty() || text.trim().is_empty() {
            bail!("from and text are required");
        }
        let repeat = parse_repeat(repeat)?;
        let now = now_ms();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO scheduled_notices (to_json, except_json, from_id, text, hold, due_at, repeat, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    serde_json::to_string(&to)?,
                    serde_json::to_string(except)?,
                    from.trim(),
                    text,
                    hold as i64,
                    due_at,
                    repeat,
                    now
                ],
            )?;
            let id = conn.last_insert_rowid();
            Ok(conn.query_row(
                "SELECT * FROM scheduled_notices WHERE id = ?1",
                params![id],
                row_to_notice,
            )?)
        })
    }

    /// Scheduled notices, soonest first: those still to go out, or with `all` every one kept.
    pub fn list_scheduled_notices(&self, all: bool) -> Result<Vec<ScheduledNotice>> {
        self.with_conn(|conn| {
            let sql = if all {
                "SELECT * FROM scheduled_notices ORDER BY (sent_at IS NOT NULL OR cancelled_at IS NOT NULL), due_at, id"
            } else {
                "SELECT * FROM scheduled_notices WHERE sent_at IS NULL AND cancelled_at IS NULL ORDER BY due_at, id"
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt
                .query_map([], row_to_notice)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// One scheduled notice by id.
    pub fn get_scheduled_notice(&self, id: i64) -> Result<Option<ScheduledNotice>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT * FROM scheduled_notices WHERE id = ?1",
                    params![id],
                    row_to_notice,
                )
                .optional()?)
        })
    }

    /// Cancel a notice still to go out. Errors if there is no such notice or it is already sent or cancelled.
    pub fn cancel_scheduled_notice(&self, id: i64) -> Result<ScheduledNotice> {
        let now = now_ms();
        let n = self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_notices SET cancelled_at = ?1
                 WHERE id = ?2 AND sent_at IS NULL AND cancelled_at IS NULL",
                params![now, id],
            )?)
        })?;
        let row = self
            .get_scheduled_notice(id)?
            .ok_or_else(|| anyhow!("no scheduled notice {}", id))?;
        if n == 0 {
            bail!("scheduled notice {} is already {}", id, row.status);
        }
        Ok(row)
    }

    /// Post every notice due by `now`. Each is claimed first ( a one-shot marked sent, a daily one moved to its
    /// next day ) so it goes out once even if two schedulers ran; then posted as `POST /api/notices` would.
    pub fn fire_due_notices(&self, now: i64) -> Result<Vec<FiredNotice>> {
        let due: Vec<ScheduledNotice> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT * FROM scheduled_notices
                 WHERE sent_at IS NULL AND cancelled_at IS NULL AND due_at <= ?1 ORDER BY due_at, id",
            )?;
            let rows = stmt
                .query_map(params![now], row_to_notice)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        let mut fired = Vec::new();
        for n in due {
            let claimed = self.with_conn(|conn| {
                let changed = if n.repeat.as_deref() == Some("daily") {
                    let next = next_daily(n.due_at, now)?;
                    conn.execute(
                        "UPDATE scheduled_notices SET due_at = ?1, last_sent_at = ?2, sent_count = sent_count + 1
                         WHERE id = ?3 AND due_at = ?4 AND sent_at IS NULL AND cancelled_at IS NULL",
                        params![next, now, n.id, n.due_at],
                    )?
                } else {
                    conn.execute(
                        "UPDATE scheduled_notices SET sent_at = ?1, last_sent_at = ?1, sent_count = sent_count + 1
                         WHERE id = ?2 AND sent_at IS NULL AND cancelled_at IS NULL",
                        params![now, n.id],
                    )?
                };
                Ok(changed == 1)
            })?;
            if !claimed {
                continue;
            }
            let late = now - n.due_at > LATE_AFTER_MS;
            let text = if late {
                format!(
                    "{} ( due {}, sent late: the server was down )",
                    n.text,
                    local_label(n.due_at)
                )
            } else {
                n.text.clone()
            };
            let (sent, held) = self.post_notice_held(&n.to, &n.except, &n.from, &text, n.hold)?;
            let sent_to: Vec<String> = sent.into_iter().map(|(_, w)| w).collect();
            let mut all_to = sent_to.clone();
            all_to.extend(held.iter().cloned());
            self.with_conn(|conn| {
                conn.execute(
                    "UPDATE scheduled_notices SET last_sent_to = ?1 WHERE id = ?2",
                    params![serde_json::to_string(&all_to)?, n.id],
                )?;
                Ok(())
            })?;
            let suffix = " ( not connected )";
            let absent = held
                .iter()
                .filter_map(|h| h.strip_suffix(suffix).map(str::to_string))
                .collect();
            fired.push(FiredNotice {
                id: n.id,
                sent_to,
                held_for: held,
                late,
                from: n.from.clone(),
                absent,
            });
        }
        Ok(fired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_due_forms() {
        let now = Local
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2026, 12, 18)
                    .unwrap()
                    .and_hms_opt(1, 30, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
            .timestamp_millis();
        // HH:MM still ahead today
        assert_eq!(
            local_label(parse_due("03:00", now).unwrap()),
            "2026-12-18 03:00"
        );
        // HH:MM already past: tomorrow
        assert_eq!(
            local_label(parse_due("01:00", now).unwrap()),
            "2026-12-19 01:00"
        );
        assert_eq!(
            local_label(parse_due("2026-12-19 07:15", now).unwrap()),
            "2026-12-19 07:15"
        );
        assert_eq!(parse_due("+90m", now).unwrap(), now + 90 * 60_000);
        assert_eq!(parse_due("+2h", now).unwrap(), now + 2 * 3_600_000);
        assert!(parse_due("2026-12-17 03:00", now).is_err());
        assert!(parse_due("soon", now).is_err());
        assert!(parse_due("+5d", now).is_err());
    }

    #[test]
    fn next_daily_skips_past_days() {
        let base = parse_due("2026-12-30 03:00", 0).unwrap();
        let now = base + 3 * 86_400_000 + 1;
        assert_eq!(
            local_label(next_daily(base, now).unwrap()),
            "2027-01-03 03:00"
        );
    }

    #[test]
    fn repeat_values() {
        assert_eq!(parse_repeat(None).unwrap(), None);
        assert_eq!(parse_repeat(Some("Daily")).unwrap(), Some("daily".into()));
        assert_eq!(parse_repeat(Some("none")).unwrap(), None);
        assert!(parse_repeat(Some("weekly")).is_err());
    }
}
