//! What of a value may be written down, and the difference between two rows.
//!
//! Only fields listed in [`super::kinds`] are shown. Everything else is named
//! as changed with its value left out, so a field nobody thought about is
//! hidden, not leaked.

use serde_json::Value;

use super::kinds::Kind;
use super::Change;

/// A database row by API field name.
pub type Row = serde_json::Map<String, Value>;

/// The longest text value kept, in characters.
const MAX_TEXT: usize = 200;

/// Stands in for the part of an address that is left out.
const HIDDEN: &str = "***";

/// Settings whose value is text and harmless. Numbers and switches are always
/// shown; any other text (host names, URLs, commands, banners) is not.
const PLAIN_SETTINGS: &[&str] = &[
    "ZM_SKIN_DEFAULT",
    "ZM_CSS_DEFAULT",
    "ZM_BANDWIDTH_DEFAULT",
    "ZM_LANG_DEFAULT",
    "ZM_LOCALE_DEFAULT",
    "ZM_DATE_FORMAT_PATTERN",
    "ZM_TIME_FORMAT_PATTERN",
    "ZM_DATETIME_FORMAT_PATTERN",
    "ZM_TIMEZONE",
    "ZM_AUTH_TYPE",
    "ZM_AUTH_RELAY",
    "ZM_EVENT_CLOSE_MODE",
    "ZM_LOG_DATABASE_LIMIT",
    "ZM_LOG_AUDIT_DATABASE_LIMIT",
    "ZM_LOG_DEBUG_TARGET",
    "ZM_WEB_HOMEVIEW",
    "ZM_WEB_TITLE",
    "ZM_WEB_TITLE_PREFIX",
    "ZM_WEB_EVENT_SORT_FIELD",
    "ZM_WEB_EVENT_SORT_ORDER",
    "ZM_DEFAULT_ASPECT_RATIO",
    "ZM_UPLOAD_ARCH_FORMAT",
    "ZM_UPLOAD_PROTOCOL",
];

/// A value ready to store, and whether something was left out of it.
type Shown = (Value, bool);

const NOT_SHOWN: Shown = (Value::Null, true);

/// Text cut to a length worth keeping.
pub fn short(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

/// `field` of `row`, as far as it may be shown.
fn shown(kind: &Kind, row: &Row, field: &str) -> Shown {
    let value = row.get(field).cloned().unwrap_or(Value::Null);
    if kind.name == "setting" && field == "value" {
        return setting(row, value);
    }
    if kind.plain.contains(&field) {
        return match value {
            Value::String(text) => (short(&text).into(), false),
            other => (other, false),
        };
    }
    if kind.address.contains(&field) {
        return match value {
            Value::String(text) if text.is_empty() => (text.into(), false),
            Value::String(text) => match address(&text) {
                Some(shown) => {
                    let partial = shown != text;
                    (short(&shown).into(), partial)
                }
                None => NOT_SHOWN,
            },
            Value::Null => (Value::Null, false),
            _ => NOT_SHOWN,
        };
    }
    NOT_SHOWN
}

/// An option's value: a number or a switch, or text from [`PLAIN_SETTINGS`].
fn setting(row: &Row, value: Value) -> Shown {
    let text = |field: &str| row.get(field).and_then(Value::as_str).unwrap_or_default();
    let private = row.get("private").and_then(Value::as_i64).unwrap_or(1);
    let private = i8::try_from(private).unwrap_or(1);
    if crate::service::config::is_secret(text("name"), text("type"), private) {
        return NOT_SHOWN;
    }
    let Some(set) = value.as_str() else {
        return NOT_SHOWN;
    };
    let number = matches!(
        text("type"),
        "boolean" | "integer" | "decimal" | "hexadecimal"
    ) && set.len() <= 20
        && set
            .chars()
            .all(|c| c.is_ascii_hexdigit() || "x.-+".contains(c));
    if number || PLAIN_SETTINGS.contains(&text("name")) {
        (short(set).into(), false)
    } else {
        NOT_SHOWN
    }
}

/// The scheme, host and port of an address, with [`HIDDEN`] where a user name,
/// a password, a path or a query was. `None` when it can't be told apart with
/// certainty, as with a password that has a `/` or `#` in it.
pub fn address(text: &str) -> Option<String> {
    let text = text.trim();
    if text.starts_with("/dev/")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_-.".contains(c))
    {
        return Some(text.to_string());
    }
    let (scheme, rest) = match text.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, text),
    };
    if scheme.is_some_and(|s| {
        s.is_empty()
            || !s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    }) {
        return None;
    }
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    // An `@` further on means the split above may have cut a password in two,
    // and what looks like the host is the user's name.
    if tail.contains('@') {
        return None;
    }
    let (login, host) = match authority.rsplit_once('@') {
        Some((_, host)) => (true, host),
        None => (false, authority),
    };
    if !is_host(host) {
        return None;
    }
    let mut out = String::new();
    if let Some(scheme) = scheme {
        out.push_str(scheme);
        out.push_str("://");
    }
    if login {
        out.push_str(HIDDEN);
        out.push('@');
    }
    // `admin:12345`, the login of an address with no host, reads as a host and
    // port. A bare name says no more than that, so its port is left out.
    match host.split_once(':') {
        Some((name, _)) if !login && !name.contains('.') && !host.starts_with('[') => {
            out.push_str(&format!("{name}:{HIDDEN}"));
        }
        _ => out.push_str(host),
    }
    match tail {
        "" | "/" => out.push_str(tail),
        _ => {
            out.push('/');
            out.push_str(HIDDEN);
        }
    }
    Some(out)
}

/// `name`, `name:554`, `10.0.0.5` or `[fe80::1]:554`, and nothing else.
fn is_host(text: &str) -> bool {
    let port_ok =
        |port: &str| port.parse::<u16>().is_ok() && port.chars().all(|c| c.is_ascii_digit());
    if let Some(rest) = text.strip_prefix('[') {
        let Some((ip, port)) = rest.split_once(']') else {
            return false;
        };
        return ip.parse::<std::net::Ipv6Addr>().is_ok()
            && (port.is_empty() || port.strip_prefix(':').is_some_and(port_ok));
    }
    let (name, port) = match text.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (text, None),
    };
    !name.is_empty()
        && name.len() <= 253
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
        && port.is_none_or(port_ok)
}

/// Whether there is anything in a value worth an entry of its own.
fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        _ => false,
    }
}

/// What changed from `before` to `after`. With only one of them the object
/// was added or removed, and its filled-in fields are listed.
pub fn changes(kind: &Kind, before: Option<&Row>, after: Option<&Row>) -> Vec<Change> {
    let Some(sample) = after.or(before) else {
        return Vec::new();
    };
    let both = before.is_some() && after.is_some();
    // In the table's own order; a column this build doesn't know comes last.
    let known = kind.columns.iter().map(|(_, field)| field.as_str());
    let extra = sample
        .keys()
        .map(String::as_str)
        .filter(|key| !kind.columns.iter().any(|(_, field)| field == key));
    let fields: Vec<&str> = known.chain(extra).collect();

    let mut out = Vec::new();
    for field in fields {
        let (old, new) = (
            before.and_then(|row| row.get(field)),
            after.and_then(|row| row.get(field)),
        );
        let worth_it = if both {
            old != new && !kind.ignore.contains(&field)
        } else {
            let listed = if kind.summary.is_empty() {
                !kind.ignore.contains(&field)
            } else {
                kind.summary.contains(&field)
            };
            listed && !(is_blank(old) && is_blank(new))
        };
        if !worth_it {
            continue;
        }
        let side = |row: Option<&Row>| row.map_or((Value::Null, false), |r| shown(kind, r, field));
        let ((old, old_masked), (new, new_masked)) = (side(before), side(after));
        out.push(Change {
            field: field.to_string(),
            old,
            new,
            masked: old_masked || new_masked,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::kinds;
    use super::*;
    use serde_json::json;

    fn row(value: Value) -> Row {
        value.as_object().unwrap().clone()
    }

    /// Camera addresses as people really type them, the password being
    /// `hunter2` or holding it.
    const WITH_PASSWORD: &[&str] = &[
        "rtsp://admin:hunter2@192.168.1.20:554/Streaming/Channels/101",
        "rtsp://admin:hunter2@192.168.1.20",
        "rtsp://hunter2@192.168.1.20/live",
        "RTSP://admin:hunter2@cam.lan/live",
        "rtsp://admin:hunter2#x@192.168.1.20/live",
        "rtsp://admin:hunter2/x@192.168.1.20/live",
        "rtsp://admin:hunter2?x@192.168.1.20/live",
        "rtsp://admin:hunter2\\x@192.168.1.20/live",
        "rtsp://admin:hunter2@x@192.168.1.20/live",
        "rtsp://admin:x@hunter2@192.168.1.20/live",
        "rtsp://admin:p%40hunter2@192.168.1.20/live",
        "rtsp://admin:hunter2",
        "rtsp://192.168.1.20/user=admin_password=hunter2_channel=1_stream=0.sdp",
        "rtsp://192.168.1.20/user=admin&password=hunter2&channel=1",
        "http://192.168.1.20/video.cgi?user=admin&pwd=hunter2",
        "http://192.168.1.20?user=admin&pwd=hunter2",
        "http://192.168.1.20/snap#hunter2",
        "admin:hunter2@192.168.1.20",
        "admin:hunter2@192.168.1.20:80",
        "admin:hunter2",
        "//admin:hunter2@192.168.1.20/live",
        "rtsp:/admin:hunter2@192.168.1.20/live",
        "rtsp//admin:hunter2@192.168.1.20/live",
        "-rtsp_transport tcp -i rtsp://admin:hunter2@192.168.1.20/live",
        "192.168.1.20 hunter2",
        "/video/hunter2.mjpg",
        "/dev/../hunter2@x",
    ];

    #[test]
    fn an_address_never_shows_the_password_in_it() {
        for text in WITH_PASSWORD {
            let shown = address(text);
            assert!(
                !shown.clone().unwrap_or_default().contains("hunter2"),
                "{text} came out as {shown:?}"
            );
        }
    }

    #[test]
    fn an_address_still_says_which_camera_it_is() {
        for (text, want) in [
            (WITH_PASSWORD[0], "rtsp://***@192.168.1.20:554/***"),
            (WITH_PASSWORD[1], "rtsp://***@192.168.1.20"),
            ("rtsp://192.168.1.20:554/", "rtsp://192.168.1.20:554/"),
            ("rtsp://192.168.1.20/live", "rtsp://192.168.1.20/***"),
            ("http://[fe80::1]:8080/x", "http://[fe80::1]:8080/***"),
            ("camera-3.lan", "camera-3.lan"),
            ("/dev/video0", "/dev/video0"),
            ("rtsp://admin:12345", "rtsp://admin:***"),
        ] {
            assert_eq!(address(text).as_deref(), Some(want), "{text}");
        }
    }

    /// Through the whole of what an entry stores, for every address and
    /// credential field a monitor has.
    #[test]
    fn a_monitor_entry_never_holds_its_password() {
        let monitor = kinds::find("monitor").unwrap();
        for text in WITH_PASSWORD {
            let mut before = Row::new();
            for (_, field) in &monitor.columns {
                // A field that is shown is one no address belongs in.
                if !monitor.plain.contains(&field.as_str()) {
                    before.insert(field.clone(), json!(text));
                }
            }
            let mut after = before.clone();
            for value in after.values_mut() {
                *value = json!("rtsp://10.0.0.9/new-hunter2");
            }
            for (old, new) in [
                (Some(&before), Some(&after)),
                (Some(&before), None),
                (None, Some(&before)),
            ] {
                let stored = serde_json::to_string(&changes(monitor, old, new)).unwrap();
                assert!(!stored.contains("hunter2"), "{text}: {stored}");
                assert!(stored.contains("\"path\""), "{stored}");
            }
        }
    }

    #[test]
    fn a_changed_password_is_named_without_its_value() {
        let monitor = kinds::find("monitor").unwrap();
        let before = row(json!({"name": "Door", "pass": "old", "path": "rtsp://a:old@cam/x"}));
        let after = row(json!({"name": "Door", "pass": "new", "path": "rtsp://a:new@cam/x"}));
        let got = changes(monitor, Some(&before), Some(&after));
        let fields: Vec<&str> = got.iter().map(|c| c.field.as_str()).collect();
        assert_eq!(fields, ["path", "pass"]);
        assert_eq!(got[0].old, json!("rtsp://***@cam/***"));
        assert!(got[0].masked && got[1].masked);
        assert_eq!((&got[1].old, &got[1].new), (&Value::Null, &Value::Null));
    }

    #[test]
    fn a_column_this_build_does_not_know_is_named_and_hidden() {
        let monitor = kinds::find("monitor").unwrap();
        let before = row(json!({"NewSecretThing": "a"}));
        let after = row(json!({"NewSecretThing": "b"}));
        let got = changes(monitor, Some(&before), Some(&after));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].field, "NewSecretThing");
        assert!(got[0].masked && got[0].new.is_null());
    }

    #[test]
    fn fields_that_move_by_themselves_are_not_changes() {
        let user = kinds::find("user").unwrap();
        let before = row(json!({"username": "sam", "password": "a", "token_min_expiry": 0}));
        let after = row(json!({"username": "sam", "password": "b", "token_min_expiry": 9}));
        let got = changes(user, Some(&before), Some(&after));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].field, "password");
        assert!(got[0].masked);
    }

    #[test]
    fn a_setting_shows_numbers_and_listed_text_only() {
        let kind = kinds::find("setting").unwrap();
        let show = |name: &str, r#type: &str, private: i64, value: &str| {
            let r = row(json!({"name": name, "type": r#type, "private": private, "value": value}));
            shown(kind, &r, "value")
        };
        assert_eq!(
            show("ZM_OPT_USE_AUTH", "boolean", 0, "1"),
            (json!("1"), false)
        );
        assert_eq!(
            show("ZM_LANG_DEFAULT", "string", 0, "en_gb"),
            (json!("en_gb"), false)
        );
        assert_eq!(
            show("ZM_AUTH_HASH_SECRET", "string", 0, "hunter2"),
            NOT_SHOWN
        );
        assert_eq!(show("ZM_UPLOAD_PASS", "integer", 0, "1234"), NOT_SHOWN);
        assert_eq!(show("ZM_LANG_DEFAULT", "string", 1, "x"), NOT_SHOWN);
        // Not on either list: a proxy's address can hold a password.
        assert_eq!(
            show(
                "ZM_UPDATE_CHECK_PROXY",
                "string",
                0,
                "http://u:hunter2@proxy"
            ),
            NOT_SHOWN
        );
        // Text saved into a number by mistake.
        assert_eq!(
            show("ZM_MIN_STREAMING_PORT", "integer", 0, "hunter2"),
            NOT_SHOWN
        );
    }

    #[test]
    fn long_text_is_cut() {
        assert_eq!(short(&"é".repeat(300)).chars().count(), MAX_TEXT + 3);
        assert_eq!(short("short"), "short");
    }
}
