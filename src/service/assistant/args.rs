//! What the tools take and give: arguments, time windows and text.

use jiff::civil::{Date, DateTime};
use jiff::{SignedDuration, Timestamp, Zoned};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::{ToolError, ToolResult};
use crate::service::search::store::Filter;
use crate::service::search::understand;

/// The most rows a tool returns.
pub const MAX_ROWS: u64 = 50;
/// What it returns when the caller names no limit.
pub const DEFAULT_ROWS: u64 = 20;
/// The longest time one call covers, in days.
pub const MAX_DAYS: i64 = 31;

/// The caller's arguments as `T`. A model often sends an argument it has
/// nothing for as null or as an empty string: both count as left out.
pub fn parse<T: DeserializeOwned>(args: Value) -> ToolResult<T> {
    let args = match args {
        Value::Object(mut map) => {
            map.retain(|_, v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
            Value::Object(map)
        }
        other => other,
    };
    serde_json::from_value(args).map_err(|e| told(format!("The arguments are not right: {e}.")))
}

/// An error the caller can read and act on.
pub fn told(message: impl Into<String>) -> ToolError {
    ToolError::Told(message.into())
}

/// How many rows to return.
pub fn rows(limit: Option<u64>) -> ToolResult<u64> {
    match limit.unwrap_or(DEFAULT_ROWS) {
        n @ 1..=MAX_ROWS => Ok(n),
        _ => Err(told(format!("limit must be 1 to {MAX_ROWS}."))),
    }
}

const HOUR: i64 = 3600;

/// `t` moved by `seconds`, as far as there are times.
fn add(t: Timestamp, seconds: i64) -> Timestamp {
    t.saturating_add(SignedDuration::from_secs(seconds))
        .unwrap_or(t)
}

/// The time a call covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub from: Timestamp,
    /// Not in the window itself.
    pub to: Timestamp,
}

impl Window {
    /// The last `hours` up to and including `now`.
    pub fn last_hours(hours: i64, now: &Zoned) -> Self {
        let to = add(now.timestamp(), 1);
        Self {
            from: add(to, -hours * HOUR),
            to,
        }
    }

    /// The window in words a caller can check: local time, with its offset.
    pub fn shown(&self) -> Value {
        json!({"from": local(self.from), "until": local(self.to)})
    }

    /// The first and last second in the window, as the search index counts.
    pub fn epoch(&self) -> (i64, i64) {
        (self.from.as_second(), self.to.as_second() - 1)
    }
}

/// The window the caller asked for: `after` and `before`, or `when` in words,
/// or the last `default_hours`.
pub fn window(
    after: Option<&str>,
    before: Option<&str>,
    when: Option<&str>,
    default_hours: i64,
    now: &Zoned,
) -> ToolResult<Window> {
    let (from, to) = match when {
        Some(_) if after.is_some() || before.is_some() => {
            return Err(told("Give either when, or after and before, not both."))
        }
        Some(words) => in_words(words, now)?,
        None => (
            after.map(|t| instant(t, "after", now)).transpose()?,
            before.map(|t| instant(t, "before", now)).transpose()?,
        ),
    };
    bounded(from, to, default_hours, now)
}

/// The window from `from` to `to`, where either may be missing.
pub fn bounded(
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    default_hours: i64,
    now: &Zoned,
) -> ToolResult<Window> {
    let last = Window::last_hours(default_hours, now);
    let window = match (from, to) {
        (None, None) => return Ok(last),
        (Some(from), to) => Window {
            from,
            to: to.unwrap_or(last.to.max(add(from, 1))),
        },
        (None, Some(to)) => Window {
            from: add(to, -default_hours * HOUR),
            to,
        },
    };
    if window.from >= window.to {
        return Err(told("The window ends before it begins."));
    }
    // An hour more, for a month with a clock change in it.
    if add(window.from, (MAX_DAYS * 24 + 1) * HOUR) < window.to {
        return Err(told(format!(
            "One call covers at most {MAX_DAYS} days. Ask for a shorter time, or call the tool \
             once for each part and add up the totals."
        )));
    }
    Ok(window)
}

/// "last night", read by the same rules as event search.
fn in_words(words: &str, now: &Zoned) -> ToolResult<(Option<Timestamp>, Option<Timestamp>)> {
    let read = understand::read(words, &Filter::default(), now);
    let second = |s: Option<i64>| s.and_then(|s| Timestamp::from_second(s).ok());
    match read.understood {
        Some(u)
            if read.ignored.is_empty()
                && u.objects.is_empty()
                && (u.from.is_some() || u.to.is_some()) =>
        {
            Ok((second(u.from), second(u.to).map(|t| add(t, 1))))
        }
        _ => Err(told(
            "The time in when was not understood. Use words such as \"yesterday\", \"last \
             night\", \"since monday\" or \"last 3 hours\", or give after and before.",
        )),
    }
}

/// A time as a caller writes it: RFC 3339, or without an offset in the
/// server's zone. A date alone is the whole day, so as `before` it is the end
/// of that day.
fn instant(text: &str, name: &str, now: &Zoned) -> ToolResult<Timestamp> {
    let text = text.trim();
    if let Ok(t) = text.parse::<Timestamp>() {
        return Ok(t);
    }
    let civil = if text.len() == "2026-12-30".len() {
        text.parse::<Date>().ok().and_then(|day| {
            let day = match name {
                "before" => day.tomorrow().ok()?,
                _ => day,
            };
            Some(day.to_datetime(jiff::civil::Time::midnight()))
        })
    } else {
        text.parse::<DateTime>().ok()
    };
    civil
        .and_then(|c| c.to_zoned(now.time_zone().clone()).ok())
        .map(|z| z.timestamp())
        .ok_or_else(|| {
            told(format!(
                "{name} must be a date such as 2026-12-30 or a time such as 2026-12-30T18:00:00."
            ))
        })
}

/// A time in the server's zone, with its offset: `2026-12-30T18:00:00+11:00`.
pub fn local(t: Timestamp) -> String {
    let zoned = t.to_zoned(jiff::tz::TimeZone::system());
    zoned.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// Text from a camera, a model or a user, for a data field: on one line, at
/// most `max` characters, and without the invisible characters that can hide
/// instructions in it or turn it around.
pub fn clean(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut space = false;
    let mut length = 0;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            space = !out.is_empty();
            continue;
        }
        if invisible(c) {
            continue;
        }
        if length + usize::from(space) + 1 > max {
            out.push_str("...");
            break;
        }
        if std::mem::take(&mut space) {
            out.push(' ');
            length += 1;
        }
        out.push(c);
        length += 1;
    }
    out
}

/// Characters that show nothing: zero-width ones, text direction, variation
/// selectors, and the tag block, which can spell out hidden ASCII.
fn invisible(c: char) -> bool {
    matches!(
        u32::from(c),
        0xAD | 0x34F
            | 0x61C
            | 0x115F..=0x1160
            | 0x17B4..=0x17B5
            | 0x180B..=0x180F
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0xFFF0..=0xFFFB
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    fn now() -> Zoned {
        // A Wednesday.
        "2026-12-30T18:00:00[America/New_York]".parse().unwrap()
    }

    fn read(after: Option<&str>, before: Option<&str>, when: Option<&str>) -> (String, String) {
        let w = window(after, before, when, 24, &now()).unwrap();
        let shown = |t: Timestamp| {
            let at = t.to_zoned(now().time_zone().clone());
            at.strftime("%Y-%m-%d %H:%M:%S").to_string()
        };
        (shown(w.from), shown(w.to))
    }

    fn refused(after: Option<&str>, before: Option<&str>, when: Option<&str>) -> String {
        match window(after, before, when, 24, &now()) {
            Err(ToolError::Told(why)) => why,
            other => panic!("{other:?}"),
        }
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn no_time_is_the_last_hours() {
        assert_eq!(
            read(None, None, None),
            pair("2026-12-29 18:00:01", "2026-12-30 18:00:01")
        );
    }

    #[test]
    fn a_date_is_the_whole_day_in_the_servers_zone() {
        assert_eq!(
            read(Some("2026-12-28"), Some("2026-12-28"), None),
            pair("2026-12-28 00:00:00", "2026-12-29 00:00:00")
        );
        assert_eq!(
            read(Some("2026-12-28T08:30"), Some("2026-12-28 09:00:00"), None),
            pair("2026-12-28 08:30:00", "2026-12-28 09:00:00")
        );
        // With an offset it is that moment, wherever the server is.
        assert_eq!(
            read(
                Some("2026-12-28T08:00:00Z"),
                Some("2026-12-28T10:00:00+01:00"),
                None
            ),
            pair("2026-12-28 03:00:00", "2026-12-28 04:00:00")
        );
    }

    #[test]
    fn one_end_is_enough() {
        assert_eq!(
            read(Some("2026-12-25"), None, None),
            pair("2026-12-25 00:00:00", "2026-12-30 18:00:01")
        );
        assert_eq!(
            read(None, Some("2026-12-20T12:00:00"), None),
            pair("2026-12-19 12:00:00", "2026-12-20 12:00:00")
        );
    }

    #[test]
    fn words_are_read_as_event_search_reads_them() {
        assert_eq!(
            read(None, None, Some("yesterday")),
            pair("2026-12-29 00:00:00", "2026-12-30 00:00:00")
        );
        let why = refused(None, None, Some("cars yesterday"));
        assert!(why.contains("not understood"), "{why}");
        let why = refused(None, None, Some("when the postman came"));
        assert!(why.contains("not understood"), "{why}");
        let why = refused(Some("2026-12-28"), None, Some("yesterday"));
        assert!(why.contains("not both"), "{why}");
    }

    #[test]
    fn a_month_is_the_most() {
        // December has 31 days, and so has the last month and a bit of today.
        read(Some("2026-12-01"), Some("2026-12-31"), None);
        read(Some("2026-11-29T18:00:00"), None, None);
        let why = refused(Some("2026-11-28"), None, None);
        assert!(why.contains("31 days"), "{why}");
        let why = refused(Some("2026-12-30"), Some("2026-12-28"), None);
        assert!(why.contains("before it begins"), "{why}");
        let why = refused(Some("last tuesday"), None, None);
        assert!(why.starts_with("after must be"), "{why}");
        // Beyond what a time can be, and not a panic.
        refused(Some("9999-12-31T23:59:59Z"), None, None);
        refused(None, Some("-009999-01-01T00:00:00"), None);
    }

    #[test]
    fn an_empty_argument_is_one_left_out() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            limit: Option<u64>,
            object: Option<String>,
        }
        let args: Args = parse(json!({"limit": null, "object": " "})).unwrap();
        assert_eq!((args.limit, args.object), (None, None));
        let Err(ToolError::Told(why)) = parse::<Args>(json!({"camera": 3})) else {
            panic!("an unknown argument was taken");
        };
        assert!(why.contains("camera") && why.contains("limit"), "{why}");
        assert!(parse::<Args>(json!({"limit": "ten"})).is_err());
        assert!(parse::<Args>(json!([1])).is_err());
    }

    #[test]
    fn limits_stop_at_fifty() {
        assert_eq!(rows(None).unwrap(), 20);
        assert_eq!(rows(Some(50)).unwrap(), 50);
        assert!(rows(Some(51)).is_err());
        assert!(rows(Some(0)).is_err());
    }

    #[test]
    fn text_is_one_short_line_with_nothing_hidden() {
        assert_eq!(clean("  a\r\n\tb\u{0}c ", 100), "a b c");
        // A right-to-left override, a zero-width space and tag characters.
        assert_eq!(
            clean("ab\u{202E}cd\u{200B}\u{E0049}\u{E0047}e", 100),
            "abcde"
        );
        assert_eq!(clean("Zażółć 車 déjà", 100), "Zażółć 車 déjà");
        assert_eq!(clean("abcdef", 6), "abcdef");
        assert_eq!(clean("abcdefg", 6), "abcdef...");
        assert_eq!(clean("abc def", 4), "abc...");
    }
}
