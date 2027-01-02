//! Which requests are recorded, and as what.
//!
//! Every route that changes something has a line in [`RULES`], or one in
//! [`EXEMPT`] that says why not. `tests/audit_log_coverage.rs` holds the
//! routes the server really has against both lists, so a new endpoint fails
//! the build until someone decides.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::http::Method;

const PREFIX: &str = "/api/v3";

/// What a request does to its object, which decides what is read around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Adds one: its id is in the response.
    Create,
    /// Changes one, or sets one that wasn't there.
    Update,
    Delete,
    /// Does something that isn't a change to a row.
    Act,
    /// Hands out recorded video or data.
    Download,
    /// Shows live or recorded video. Only recorded when that is switched on.
    View,
    /// Signing in: who it is comes from the request, not from a token.
    SignIn,
}

/// What identifies the object: field names of its kind, each with the path
/// parameter (or, when it is created, the response field) that holds it.
type Key = &'static [(&'static str, &'static str)];

const ID: Key = &[("id", "id")];
/// The only row of a table that has one.
pub const ONLY_ROW: Key = &[("id", "@only")];
/// The caller's own account.
pub const CALLER: Key = &[("id", "@caller")];

#[derive(Debug, Clone)]
pub struct Rule {
    pub method: Method,
    pub path: String,
    pub action: String,
    /// One of [`super::kinds`].
    pub kind: &'static str,
    pub op: Op,
    pub key: Key,
}

/// Routes that take something other than GET and are not recorded.
#[rustfmt::skip]
pub const EXEMPT: &[(&str, &str, &str)] = &[
    ("POST", "/auth/refresh", "carries on a session that was recorded when it began"),
    ("POST", "/auth/media-token", "a player asks for one every few minutes; what it opens is recorded"),
    ("POST", "/filters/preview", "a search; changes nothing"),
    ("POST", "/events/{id}/redactions/preview", "finds who is in an event; the copy made from it is recorded"),
    ("POST", "/monitors/{id}/pipeline/validate", "a check; changes nothing"),
    ("POST", "/zmnext/vision/reload", "a server passes a change on; the change is recorded where it was made"),
    ("POST", "/discovery/probe", "looks for cameras; changes nothing"),
    ("POST", "/discovery/inspect", "asks a camera what it is; changes nothing"),
    ("DELETE", "/live/{monitor_id}/stop", "the end of a viewing"),
    ("DELETE", "/live/{monitor_id}/webrtc/whep/{session_id}", "the end of a viewing"),
    ("PATCH", "/live/{monitor_id}/webrtc/whep/{session_id}", "network candidates for a viewing"),
    ("POST", "/ptz/monitors/{id}/move/stop", "ends a movement that was recorded"),
    ("POST", "/ptz/monitors/{id}/zoom/stop", "ends a movement that was recorded"),
    ("POST", "/ptz/monitors/{id}/focus/stop", "ends a movement that was recorded"),
    ("POST", "/ptz/monitors/{id}/iris/stop", "ends a movement that was recorded"),
];

/// Tables with the usual four routes: path, kind, and the method that updates.
#[rustfmt::skip]
const TABLES: &[(&str, &str, Method)] = &[
    ("/users", "user", Method::PUT),
    ("/roles", "role", Method::PUT),
    ("/monitors-permissions", "monitor_permission", Method::PATCH),
    ("/groups-permissions", "group_permission", Method::PATCH),
    ("/user_preferences", "user_preference", Method::PATCH),
    ("/monitors", "monitor", Method::PATCH),
    ("/monitor_presets", "monitor_preset", Method::PATCH),
    ("/zone-presets", "zone_preset", Method::PATCH),
    ("/groups", "group", Method::PUT),
    ("/storage", "storage", Method::PATCH),
    ("/servers", "server", Method::PATCH),
    ("/states", "state", Method::PATCH),
    ("/cron-jobs", "cron_job", Method::PATCH),
    ("/menu-items", "menu_item", Method::PUT),
    ("/encoder-templates", "encoder_template", Method::PUT),
    ("/notifications", "notification", Method::PATCH),
    ("/events", "event", Method::PATCH),
    ("/event-data", "event_data", Method::PATCH),
    ("/tags", "tag", Method::PATCH),
    ("/stats", "stat", Method::PATCH),
    ("/snapshots", "snapshot", Method::PATCH),
    ("/object-types", "object_type", Method::PATCH),
    ("/filters", "filter", Method::PUT),
    ("/reports", "report", Method::PATCH),
    ("/montage_layouts", "montage_layout", Method::PATCH),
    ("/devices", "device", Method::PATCH),
    ("/manufacturers", "manufacturer", Method::PATCH),
    ("/models", "model", Method::PATCH),
    ("/controls", "control", Method::PATCH),
    ("/ai/datasets", "ai_dataset", Method::PATCH),
    ("/ai/models", "ai_model", Method::PATCH),
    ("/ai/object-classes", "ai_object_class", Method::PATCH),
];

const MONITOR_ROW: Key = &[("monitor_id", "id")];
const ROLE_MONITOR: Key = &[("role_id", "id"), ("monitor_id", "monitor_id")];
const ROLE_GROUP: Key = &[("role_id", "id"), ("group_id", "group_id")];
const PRESET: Key = &[("monitor_id", "monitor_id"), ("preset", "preset")];
const EVENT_TAG: Key = &[("tag_id", "tag_id"), ("event_id", "event_id")];
const FRAME: Key = &[("event_id", "event_id"), ("frame_id", "frame_id")];
const MONITOR: Key = &[("id", "monitor_id")];
const X10: Key = &[("monitor_id", "monitor_id")];
const NONE: Key = &[];

/// The rest, one by one.
#[rustfmt::skip]
const OTHERS: &[(&str, &str, &str, &str, Op, Key)] = &[
    // Signing in and out. Logging out is a GET.
    ("POST", "/auth/login", "auth.login", "user", Op::SignIn, NONE),
    ("GET", "/auth/logout", "auth.logout", "user", Op::Act, CALLER),
    ("PUT", "/me/password", "user.change_password", "user", Op::Update, CALLER),
    ("PUT", "/roles/{id}/monitors-permissions/{monitor_id}", "role_monitor_permission.update", "role_monitor_permission", Op::Update, ROLE_MONITOR),
    ("DELETE", "/roles/{id}/monitors-permissions/{monitor_id}", "role_monitor_permission.delete", "role_monitor_permission", Op::Delete, ROLE_MONITOR),
    ("PUT", "/roles/{id}/groups-permissions/{group_id}", "role_group_permission.update", "role_group_permission", Op::Update, ROLE_GROUP),
    ("DELETE", "/roles/{id}/groups-permissions/{group_id}", "role_group_permission.delete", "role_group_permission", Op::Delete, ROLE_GROUP),

    // Monitors.
    ("POST", "/discovery/onboard", "monitor.create", "monitor", Op::Create, ID),
    ("PATCH", "/monitors/{id}/state", "monitor.update", "monitor", Op::Update, ID),
    ("PATCH", "/monitors/{id}/alarm", "monitor.alarm", "monitor", Op::Act, ID),
    ("POST", "/monitors/{monitor_id}/describe", "monitor.describe", "monitor", Op::Act, MONITOR),
    ("PUT", "/monitors/{id}/detection", "monitor_detection.update", "monitor_detection", Op::Update, MONITOR_ROW),
    ("DELETE", "/monitors/{id}/detection", "monitor_detection.delete", "monitor_detection", Op::Delete, MONITOR_ROW),
    ("PUT", "/monitors/{id}/vision", "monitor_vision.update", "monitor_vision", Op::Update, MONITOR_ROW),
    ("PUT", "/monitors/{id}/pipeline", "monitor_pipeline.update", "monitor_pipeline", Op::Update, MONITOR_ROW),
    ("DELETE", "/monitors/{id}/pipeline", "monitor_pipeline.delete", "monitor_pipeline", Op::Delete, MONITOR_ROW),
    ("POST", "/monitors/{id}/zmnext", "monitor_zmnext.update", "monitor_zmnext", Op::Update, MONITOR_ROW),
    ("DELETE", "/monitors/{id}/zmnext", "monitor_zmnext.delete", "monitor_zmnext", Op::Delete, MONITOR_ROW),
    ("PATCH", "/monitor-status/{monitor_id}", "monitor_status.update", "monitor_status", Op::Update, X10),
    ("POST", "/monitors/{id}/actions", "monitor_action.create", "monitor_action", Op::Create, ID),
    ("PATCH", "/monitors/{id}/actions/{action_id}", "monitor_action.update", "monitor_action", Op::Update, &[("id", "action_id")]),
    ("DELETE", "/monitors/{id}/actions/{action_id}", "monitor_action.delete", "monitor_action", Op::Delete, &[("id", "action_id")]),
    ("POST", "/monitors/{id}/actions/{action_id}/run", "monitor_action.run", "monitor_action", Op::Act, &[("id", "action_id")]),
    ("POST", "/triggers_x10", "x10_trigger.create", "x10_trigger", Op::Create, X10),
    ("PATCH", "/triggers_x10/{monitor_id}", "x10_trigger.update", "x10_trigger", Op::Update, X10),
    ("DELETE", "/triggers_x10/{monitor_id}", "x10_trigger.delete", "x10_trigger", Op::Delete, X10),
    ("POST", "/monitors/{id}/zones", "zone.create", "zone", Op::Create, ID),
    ("PUT", "/zones/{id}", "zone.update", "zone", Op::Update, ID),
    ("DELETE", "/zones/{id}", "zone.delete", "zone", Op::Delete, ID),
    ("POST", "/groups-monitors", "group_monitor.create", "group_monitor", Op::Create, ID),
    ("DELETE", "/groups-monitors/{id}", "group_monitor.delete", "group_monitor", Op::Delete, ID),

    // Links open a camera or a recording to whoever holds them, without an
    // account, so handing one out is recorded even when viewing is not.
    ("POST", "/live/{monitor_id}/hls/link", "monitor.create_link", "monitor", Op::Act, MONITOR),
    ("POST", "/live/{monitor_id}/rtsp/link", "monitor.create_link", "monitor", Op::Act, MONITOR),
    ("POST", "/events/{id}/stream/link", "event.create_link", "event", Op::Act, ID),

    // Events.
    ("POST", "/events/export", "event.export", "event", Op::Act, NONE),
    ("GET", "/events/{id}/video", "event.download", "event", Op::Download, ID),
    ("GET", "/events/{id}/videos/{name}", "event.download", "event", Op::Download, ID),
    ("POST", "/events/{id}/videos", "event.create_video", "event", Op::Act, ID),
    ("DELETE", "/events/{id}/videos/{name}", "event.delete_video", "event", Op::Act, ID),
    ("POST", "/events/{id}/redactions", "event.redact", "event", Op::Act, ID),
    ("GET", "/events/{id}/redactions/{job_id}/video", "event.download_redacted", "event", Op::Download, ID),
    ("DELETE", "/events/{id}/redactions/{job_id}", "event.delete_redacted", "event", Op::Act, ID),
    ("DELETE", "/jobs/{id}", "media_job.delete", "media_job", Op::Delete, ID),
    ("POST", "/events-tags", "event_tag.create", "event_tag", Op::Create, EVENT_TAG),
    ("DELETE", "/events-tags/{tag_id}/{event_id}", "event_tag.delete", "event_tag", Op::Delete, EVENT_TAG),
    ("POST", "/frames", "frame.create", "frame", Op::Create, FRAME),
    ("PATCH", "/frames/{event_id}/{frame_id}", "frame.update", "frame", Op::Update, FRAME),
    ("DELETE", "/frames/{event_id}/{frame_id}", "frame.delete", "frame", Op::Delete, FRAME),
    ("POST", "/snapshots-events", "snapshot_event.create", "snapshot_event", Op::Create, ID),
    ("DELETE", "/snapshots-events/{id}", "snapshot_event.delete", "snapshot_event", Op::Delete, ID),

    // The system.
    ("PUT", "/zmnext/vision", "vision_provider.update", "vision_provider", Op::Update, ONLY_ROW),
    ("DELETE", "/zmnext/vision", "vision_provider.delete", "vision_provider", Op::Delete, ONLY_ROW),
    ("POST", "/zmnext/vision/test", "vision_provider.test", "vision_provider", Op::Act, NONE),
    ("PUT", "/configs/{name}", "setting.update", "setting", Op::Update, &[("name", "name")]),
    ("POST", "/cron-jobs/crontab", "cron_job.write_crontab", "system", Op::Act, NONE),
    ("POST", "/menu-items/reset", "menu_item.reset", "system", Op::Act, NONE),
    ("POST", "/system/privacy", "system.privacy", "system", Op::Act, NONE),
    ("DELETE", "/logs", "log.clear", "log", Op::Act, NONE),
    ("POST", "/server-stats", "server_stat.create", "server_stat", Op::Create, ID),
    ("DELETE", "/server-stats/{id}", "server_stat.delete", "server_stat", Op::Delete, ID),
    ("GET", "/audit/export", "audit_log.export", "audit_log", Op::Act, NONE),
    ("POST", "/daemons/{id}/start", "daemon.start", "daemon", Op::Act, ID),
    ("POST", "/daemons/{id}/stop", "daemon.stop", "daemon", Op::Act, ID),
    ("POST", "/daemons/{id}/restart", "daemon.restart", "daemon", Op::Act, ID),
    ("POST", "/daemons/{id}/reload", "daemon.reload", "daemon", Op::Act, ID),
    ("POST", "/system/startup", "system.startup", "system", Op::Act, NONE),
    ("POST", "/system/shutdown", "system.shutdown", "system", Op::Act, NONE),
    ("POST", "/system/restart", "system.restart", "system", Op::Act, NONE),
    ("POST", "/system/logrot", "system.logrot", "system", Op::Act, NONE),
    ("POST", "/system/state", "state.apply", "state", Op::Act, NONE),
    ("POST", "/server/control/{action}", "system.control", "system", Op::Act, NONE),
    ("POST", "/states/change/{action}", "system.control", "system", Op::Act, NONE),

    // PTZ. The route's own words are added to the entry as `command`.
    ("POST", "/control_presets", "control_preset.create", "control_preset", Op::Create, PRESET),
    ("PATCH", "/control_presets/{monitor_id}/{preset}", "control_preset.update", "control_preset", Op::Update, PRESET),
    ("DELETE", "/control_presets/{monitor_id}/{preset}", "control_preset.delete", "control_preset", Op::Delete, PRESET),
    ("DELETE", "/ptz/monitors/{id}/presets/{preset_id}", "ptz.delete_preset", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/presets/{preset_id}/set", "ptz.set_preset", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/presets/{preset_id}/goto", "ptz.goto_preset", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/home", "ptz.goto_preset", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/absolute", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/relative", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/up", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/down", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/left", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/right", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/up-left", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/up-right", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/down-left", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/move/down-right", "ptz.move", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/zoom/in", "ptz.zoom", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/zoom/out", "ptz.zoom", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/focus/auto", "ptz.focus", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/focus/near", "ptz.focus", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/focus/far", "ptz.focus", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/iris/auto", "ptz.iris", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/iris/open", "ptz.iris", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/iris/close", "ptz.iris", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/light/on", "ptz.light", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/light/off", "ptz.light", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/indicator-light/on", "ptz.light", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/indicator-light/off", "ptz.light", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/audio/play/{file}", "ptz.audio", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/audio/stop", "ptz.audio", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/audio/volume/up", "ptz.audio", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/audio/volume/down", "ptz.audio", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/power/reboot", "ptz.power", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/power/reset", "ptz.power", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/power/sleep", "ptz.power", "monitor", Op::Act, ID),
    ("POST", "/ptz/monitors/{id}/power/wake", "ptz.power", "monitor", Op::Act, ID),

    // Watching. A player makes many of these; see `AuditLog::record_once`.
    ("POST", "/live/{monitor_id}/start", "monitor.view", "monitor", Op::View, MONITOR),
    ("POST", "/live/{monitor_id}/webrtc/whep", "monitor.view", "monitor", Op::View, MONITOR),
    ("GET", "/live/{monitor_id}/webrtc/ws", "monitor.view", "monitor", Op::View, MONITOR),
    ("GET", "/live/{monitor_id}/hls/master.m3u8", "monitor.view", "monitor", Op::View, MONITOR),
    ("GET", "/live/{monitor_id}/hls/live.m3u8", "monitor.view", "monitor", Op::View, MONITOR),
    ("GET", "/monitors/{monitor_id}/snapshot", "monitor.view", "monitor", Op::View, MONITOR),
    ("POST", "/monitors/{monitor_id}/snapshot", "monitor.view", "monitor", Op::View, MONITOR),
    ("GET", "/events/{id}/stream/playlist.m3u8", "event.view", "event", Op::View, ID),
    ("GET", "/events/{id}/stream/media.mp4", "event.view", "event", Op::View, ID),
    ("GET", "/events/{id}/redactions/{job_id}/frames/{name}", "event.view", "event", Op::View, ID),
    ("GET", "/events/{id}/stream/video.mp4", "event.view", "event", Op::View, ID),
    ("GET", "/events/{id}/synopsis/mp4", "event.view", "event", Op::View, ID),
    ("GET", "/events/{id}/frames/{fid}/image", "event.view", "event", Op::View, ID),
    ("GET", "/events/synopsis", "event.view", "event", Op::View, NONE),
];

pub static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let rule = |method: Method, path: String, action: String, kind, op, key| Rule {
        method,
        path,
        action,
        kind,
        op,
        key,
    };
    let mut all = Vec::new();
    for (path, kind, update) in TABLES {
        let one = format!("{path}/{{id}}");
        let action = |verb: &str| format!("{kind}.{verb}");
        #[rustfmt::skip]
        all.extend([
            rule(Method::POST, path.to_string(), action("create"), *kind, Op::Create, ID),
            rule(update.clone(), one.clone(), action("update"), *kind, Op::Update, ID),
            rule(Method::DELETE, one, action("delete"), *kind, Op::Delete, ID),
        ]);
    }
    for (method, path, action, kind, op, key) in OTHERS {
        let method = Method::from_bytes(method.as_bytes()).expect("a method");
        all.push(rule(
            method,
            path.to_string(),
            action.to_string(),
            *kind,
            *op,
            *key,
        ));
    }
    all
});

static BY_ROUTE: LazyLock<HashMap<(&'static Method, &'static str), &'static Rule>> =
    LazyLock::new(|| {
        RULES
            .iter()
            .map(|rule| ((&rule.method, rule.path.as_str()), rule))
            .collect()
    });

/// What to do with a request, by its method and route template.
#[derive(Debug, Clone, Copy)]
pub enum Verdict {
    Record(&'static Rule),
    /// It may change something and nobody has said what.
    Unlisted,
    Ignore,
}

pub fn verdict(method: &Method, route: &str) -> Verdict {
    let path = route.strip_prefix(PREFIX).unwrap_or(route);
    if let Some(rule) = BY_ROUTE.get(&(method, path)) {
        return Verdict::Record(rule);
    }
    let reads = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let exempt = || {
        EXEMPT
            .iter()
            .any(|(m, p, _)| *m == method.as_str() && *p == path)
    };
    if reads || exempt() {
        Verdict::Ignore
    } else {
        Verdict::Unlisted
    }
}

#[cfg(test)]
mod tests {
    use super::super::kinds;
    use super::*;

    #[test]
    fn each_route_has_one_rule() {
        assert_eq!(RULES.len(), BY_ROUTE.len());
        for (method, path, _) in EXEMPT {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            assert!(!BY_ROUTE.contains_key(&(&method, *path)), "{path}");
        }
    }

    #[test]
    fn each_rule_can_find_its_object() {
        for rule in RULES.iter() {
            let Some(kind) = kinds::find(rule.kind) else {
                assert!(kinds::WITHOUT_TABLE.contains(&rule.kind), "{rule:?}");
                assert!(!matches!(rule.op, Op::Create | Op::Update | Op::Delete));
                continue;
            };
            for (field, from) in rule.key {
                assert!(kind.column(field).is_some(), "{rule:?}");
                // A created object's key comes from the response.
                if rule.op != Op::Create && ![CALLER, ONLY_ROW].contains(&rule.key) {
                    assert!(rule.path.contains(&format!("{{{from}}}")), "{rule:?}");
                }
            }
            assert!(rule.action.len() <= 64 && rule.kind.len() <= 32);
        }
    }

    #[test]
    fn an_unknown_change_is_noticed_and_a_read_is_not() {
        assert!(matches!(
            verdict(&Method::POST, "/api/v3/brand-new"),
            Verdict::Unlisted
        ));
        assert!(matches!(
            verdict(&Method::GET, "/api/v3/brand-new"),
            Verdict::Ignore
        ));
        assert!(matches!(
            verdict(&Method::POST, "/api/v3/auth/refresh"),
            Verdict::Ignore
        ));
    }
}
