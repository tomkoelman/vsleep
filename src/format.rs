//! The `--format` template: parsing it once at startup, and rendering it with
//! the time left and the end time on every redraw.
//!
//! Placeholders:
//! - `{}` or `{left}`: time left, e.g. "1h2m3s"
//! - `{end}`: end time; how much of the date is shown depends on how far away
//!   it is (see [`default_end_format`])
//! - `{end:FMT}`: end time formatted with strftime codes, e.g. `{end:%H:%M}`
//! - `{{` and `}}`: literal braces

use std::ffi::CString;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, PartialEq)]
pub enum Piece {
    Text(String),
    /// `{}` or `{left}`.
    Left,
    /// `{end}` or `{end:FMT}`, with the optional strftime format.
    End(Option<String>),
}

/// Parses a template into pieces, rejecting unknown placeholders and
/// unbalanced braces so that mistakes show up at startup, not on screen.
pub fn parse(template: &str) -> Result<Vec<Piece>, String> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' if chars.as_str().starts_with(c) => {
                chars.next();
                text.push(c);
            }
            '}' => return Err("unmatched } (use }} for a literal brace)".into()),
            '{' => {
                let rest = chars.as_str();
                let close = rest
                    .find('}')
                    .ok_or("unclosed { (use {{ for a literal brace)")?;
                if !text.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut text)));
                }
                pieces.push(placeholder(&rest[..close])?);
                chars = rest[close + 1..].chars();
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    Ok(pieces)
}

fn placeholder(name: &str) -> Result<Piece, String> {
    match name.split_once(':') {
        None if name.is_empty() || name == "left" => Ok(Piece::Left),
        None if name == "end" => Ok(Piece::End(None)),
        Some(("end", "")) => Ok(Piece::End(None)),
        Some(("end", fmt)) => Ok(Piece::End(Some(fmt.to_owned()))),
        _ => Err(format!("unknown placeholder {{{name}}}")),
    }
}

/// Renders the pieces for `remaining` time left at wall-clock time `now`.
///
/// The end time is recomputed from `now` on every call rather than fixed at
/// startup: the countdown clock does not advance while the computer itself
/// sleeps, so after a wake-up the real end is later than it first was.
pub fn render(pieces: &[Piece], remaining: Duration, now: SystemTime) -> String {
    pieces
        .iter()
        .map(|piece| match piece {
            Piece::Text(text) => text.clone(),
            Piece::Left => format_left(remaining),
            Piece::End(fmt) => format_end(now, remaining, fmt.as_deref()),
        })
        .collect()
}

/// Whole seconds left, rounded up, so the display ends on "1s" and never shows "0s".
pub fn ceil_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

/// Formats like the nice-duration Python module: "2w3d4h5m30s", zero units omitted.
fn format_left(d: Duration) -> String {
    compound_duration::format_wdhms(ceil_secs(d))
}

fn format_end(now: SystemTime, remaining: Duration, fmt: Option<&str>) -> String {
    let end = now.checked_add(remaining).and_then(local_tm);
    let (Some(now), Some(end)) = (local_tm(now), end) else {
        return "?".into();
    };
    strftime(fmt.unwrap_or_else(|| default_end_format(&now, &end)), &end)
}

/// Shows only as much of the date as is needed to read the end time correctly:
/// the time alone for today, a weekday within the coming week, else the full date.
fn default_end_format(now: &libc::tm, end: &libc::tm) -> &'static str {
    match day_number(end) - day_number(now) {
        0 => "%H:%M:%S",
        1..=6 => "%a %H:%M:%S",
        _ => "%Y-%m-%d %H:%M:%S",
    }
}

/// Days since 1970-01-01 of the calendar date in `tm` (Howard Hinnant's
/// days_from_civil), so that dates can be compared across months and years.
fn day_number(tm: &libc::tm) -> i64 {
    let (year, month, day) = (
        i64::from(tm.tm_year) + 1900,
        i64::from(tm.tm_mon) + 1,
        i64::from(tm.tm_mday),
    );
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Broken-down local time (honouring `TZ`) for `t`.
fn local_tm(t: SystemTime) -> Option<libc::tm> {
    let secs: libc::time_t = t
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .try_into()
        .ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    ok.then_some(tm)
}

fn strftime(fmt: &str, tm: &libc::tm) -> String {
    // Arguments cannot contain NUL bytes, so this only fails in theory.
    let Ok(fmt) = CString::new(fmt) else {
        return String::new();
    };
    let mut buf = [0u8; 256];
    let len = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), tm) };
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Piece {
        Piece::Text(s.into())
    }

    fn end(fmt: &str) -> Piece {
        Piece::End(Some(fmt.into()))
    }

    #[test]
    fn parses_templates() {
        assert_eq!(parse(""), Ok(vec![]));
        assert_eq!(parse("{}"), Ok(vec![Piece::Left]));
        assert_eq!(parse("{left}"), Ok(vec![Piece::Left]));
        assert_eq!(
            parse("Sleeping for {} until {end}..."),
            Ok(vec![
                text("Sleeping for "),
                Piece::Left,
                text(" until "),
                Piece::End(None),
                text("..."),
            ])
        );
        assert_eq!(parse("{end:}"), Ok(vec![Piece::End(None)]));
        assert_eq!(parse("{end:%H:%M}"), Ok(vec![end("%H:%M")]));
        assert_eq!(parse("{{{}}}"), Ok(vec![text("{"), Piece::Left, text("}")]));
    }

    #[test]
    fn rejects_bad_templates() {
        assert_eq!(parse("{foo}"), Err("unknown placeholder {foo}".into()));
        assert_eq!(
            parse("{left:x}"),
            Err("unknown placeholder {left:x}".into())
        );
        assert!(parse("{").unwrap_err().starts_with("unclosed {"));
        assert!(parse("a } b").unwrap_err().starts_with("unmatched }"));
    }

    #[test]
    fn renders() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let pieces = parse("Sleeping for {}, until {end:%s}").unwrap();
        // %s (seconds since the epoch) does not depend on the time zone.
        assert_eq!(
            render(&pieces, Duration::from_secs(90), now),
            "Sleeping for 1m30s, until 1000090"
        );
    }

    #[test]
    fn formats_left() {
        let f = |s| format_left(Duration::from_secs(s));
        assert_eq!(format_left(Duration::from_millis(100)), "1s");
        assert_eq!(format_left(Duration::from_millis(59_500)), "1m");
        assert_eq!(f(59), "59s");
        assert_eq!(f(60), "1m");
        assert_eq!(f(90), "1m30s");
        assert_eq!(f(3661), "1h1m1s");
        assert_eq!(f(3 * 86400 + 12 * 60), "3d12m");
        assert_eq!(
            f(2 * 604800 + 3 * 86400 + 4 * 3600 + 5 * 60 + 30),
            "2w3d4h5m30s"
        );
    }

    /// A broken-down time; `wday` is 0 for Sunday.
    fn tm(year: i32, month: i32, day: i32, wday: i32, hms: (i32, i32, i32)) -> libc::tm {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        tm.tm_wday = wday;
        (tm.tm_hour, tm.tm_min, tm.tm_sec) = hms;
        tm
    }

    #[test]
    fn counts_days() {
        assert_eq!(day_number(&tm(1970, 1, 1, 4, (0, 0, 0))), 0);
        assert_eq!(day_number(&tm(2000, 3, 1, 3, (0, 0, 0))), 11_017);
    }

    #[test]
    fn picks_end_format_by_distance() {
        let now = tm(2026, 12, 31, 4, (23, 50, 0));
        let on = |y, m, d| default_end_format(&now, &tm(y, m, d, 0, (0, 0, 0)));
        assert_eq!(on(2026, 12, 31), "%H:%M:%S");
        assert_eq!(on(2027, 1, 1), "%a %H:%M:%S"); // across midnight and the year
        assert_eq!(on(2027, 1, 6), "%a %H:%M:%S");
        assert_eq!(on(2027, 1, 7), "%Y-%m-%d %H:%M:%S");
    }

    #[test]
    fn formats_with_strftime() {
        let t = tm(2026, 12, 24, 4, (14, 32, 10));
        assert_eq!(strftime("%H:%M:%S", &t), "14:32:10");
        assert_eq!(strftime("%a %H:%M", &t), "Thu 14:32");
        assert_eq!(strftime("%Y-%m-%d", &t), "2026-12-24");
    }
}
