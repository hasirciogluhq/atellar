//! Standard 5-field cron expressions (minute hour day-of-month month
//! day-of-week, UTC) and their next run. The Hub validates CronJob schedules
//! with it, the Manager leader runs them.

use std::ops::RangeInclusive;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow, ensure};
use time::OffsetDateTime;

/// A parsed expression: one bit per allowed value of each field.
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    minute: u64,
    hour: u64,
    dom: u64,
    month: u64,
    dow: u64,
    /// Both day fields are restricted; either may match then.
    either_day: bool,
}

impl FromStr for Schedule {
    type Err = anyhow::Error;

    /// Accepts `*`, numbers, ranges `a-b`, steps `*/n` and `a-b/n`, and comma
    /// lists. Day-of-week 7 means Sunday.
    fn from_str(expr: &str) -> Result<Self> {
        let parts: Vec<_> = expr.split_whitespace().collect();
        let [minute, hour, dom, month, dow] = parts[..] else {
            return Err(anyhow!("cron {expr:?}: want 5 fields"));
        };
        let field = |n, s, range| parse_field(s, range).map_err(|e| anyhow!("cron {expr:?} field {n}: {e}"));
        Ok(Self {
            minute: field(1, minute, 0..=59)?,
            hour: field(2, hour, 0..=23)?,
            dom: field(3, dom, 1..=31)?,
            month: field(4, month, 1..=12)?,
            dow: field(5, dow, 0..=7).map(|days| days | days >> 7)?,
            either_day: dom != "*" && dow != "*",
        })
    }
}

fn parse_field(s: &str, allowed: RangeInclusive<u8>) -> Result<u64> {
    let (min, max) = allowed.into_inner();
    let value = |s: &str| s.parse::<u8>().map_err(|_| anyhow!("bad value {s:?}"));
    let mut bits = 0;
    for part in s.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step = step.parse().ok().filter(|n| *n > 0).ok_or_else(|| anyhow!("bad step {step:?}"))?;
                (range, Some(step))
            }
            None => (part, None),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (value(from)?, value(to)?),
            None => {
                let from = value(range)?;
                (from, if step.is_some() { max } else { from })
            }
        };
        ensure!(min <= from && from <= to && to <= max, "{part:?} out of range {min}-{max}");
        bits |= (from..=to).step_by(step.unwrap_or(1)).fold(0, |bits, v| bits | 1 << v);
    }
    Ok(bits)
}

impl Schedule {
    /// The first run strictly after `t` (UTC, minute precision), or `None` if
    /// there is none within five years (e.g. February 30).
    pub fn next(&self, t: SystemTime) -> Option<SystemTime> {
        let t = OffsetDateTime::from(t) + Duration::from_secs(60);
        let mut minute = t.hour() as u32 * 60 + t.minute() as u32;
        let mut date = t.date();
        for _ in 0..=5 * 366 {
            if self.runs_on(date) {
                let hit = |m: &u32| has(self.hour, m / 60) && has(self.minute, m % 60);
                if let Some(m) = (minute..24 * 60).find(hit) {
                    return Some((date.midnight().assume_utc() + Duration::from_secs(m as u64 * 60)).into());
                }
            }
            minute = 0;
            date = date.next_day()?;
        }
        None
    }

    fn runs_on(&self, date: time::Date) -> bool {
        let dom = has(self.dom, date.day().into());
        let dow = has(self.dow, date.weekday().number_days_from_sunday().into());
        has(self.month, u8::from(date.month()).into()) && if self.either_day { dom || dow } else { dom && dow }
    }
}

fn has(bits: u64, value: u32) -> bool {
    bits & 1 << value != 0
}

#[cfg(test)]
mod tests {
    use time::PrimitiveDateTime;
    use time::macros::format_description;

    use super::*;

    fn at(s: &str) -> SystemTime {
        let format = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
        let s = if s.len() == 16 { format!("{s}:00") } else { s.to_owned() };
        PrimitiveDateTime::parse(&s, format).unwrap().assume_utc().into()
    }

    #[test]
    fn next() {
        for (expr, from, want) in [
            ("* * * * *", "2026-01-01 10:00", "2026-01-01 10:01"),
            ("* * * * *", "2026-01-01 10:00:59", "2026-01-01 10:01"),
            ("* * * * *", "2026-12-31 23:59:30", "2027-01-01 00:00"),
            ("*/15 * * * *", "2026-01-01 10:07", "2026-01-01 10:15"),
            ("50/5 * * * *", "2026-01-01 10:55", "2026-01-01 11:50"),
            ("0 3 * * *", "2026-01-01 10:00", "2026-01-02 03:00"),
            ("30 8 1 * *", "2026-01-15 00:00", "2026-02-01 08:30"),
            ("0 0 * * 0", "2026-01-01 00:00", "2026-01-04 00:00"), // Sunday
            ("0 0 * * 7", "2026-01-01 00:00", "2026-01-04 00:00"), // 7 = Sunday
            ("0 0 * * 5-7", "2026-01-03 00:00", "2026-01-04 00:00"),
            ("0 0 13 * 5", "2026-01-01 00:00", "2026-01-02 00:00"), // either day field
            ("0 0 13 * 5", "2026-01-10 00:00", "2026-01-13 00:00"),
            ("0 9-17/4 * * 1-5", "2026-01-02 14:00", "2026-01-02 17:00"),
            ("0 9-17/4 * * 1-5", "2026-01-02 17:00", "2026-01-05 09:00"),
            ("5,10 * * * *", "2026-01-01 10:05", "2026-01-01 10:10"),
            ("0 0 29 2 *", "2026-03-01 00:00", "2028-02-29 00:00"),
        ] {
            let schedule: Schedule = expr.parse().unwrap();
            assert_eq!(schedule.next(at(from)), Some(at(want)), "{expr:?} from {from}");
        }
        assert_eq!("0 0 30 2 *".parse::<Schedule>().unwrap().next(at("2026-01-01 00:00")), None);
    }

    #[test]
    fn parse_errors() {
        for expr in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "*/x * * * *",
            "a * * * *",
            "5-1 * * * *",
            "1- * * * *",
            "-1 * * * *",
            "1,,2 * * * *",
            "300 * * * *",
        ] {
            assert!(expr.parse::<Schedule>().is_err(), "{expr:?} accepted");
        }
        let err = "0 0 * * 8".parse::<Schedule>().unwrap_err();
        assert_eq!(err.to_string(), r#"cron "0 0 * * 8" field 5: "8" out of range 0-7"#);
        let err = "x * * * *".parse::<Schedule>().unwrap_err();
        assert_eq!(err.to_string(), r#"cron "x * * * *" field 1: bad value "x""#);
    }
}
