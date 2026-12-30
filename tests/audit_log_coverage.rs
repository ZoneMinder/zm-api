//! Nothing that changes something goes unrecorded.
//!
//! These walk the routes the server really has, so a new endpoint that is
//! neither recorded nor excused with a reason fails here.

use crate::common;

use std::collections::{HashMap, HashSet};

use axum::http::Method;
use common::harness::{superuser_token, token_with, TestApp};
use zm_api::configure::audit_log::AuditLogConfig;
use zm_api::service::audit_log::rules::{self, Op, Verdict, EXEMPT, RULES};
use zm_api::service::audit_log::{AuditLog, Outcome, TestEntries};
use zm_api::util::authz::UserPermissions;
use zm_api::util::rate_limit::IpKeyExtractor;

/// Every (method, path template) the server answers.
///
/// Taken from the router itself, not from the API document, which a new route
/// can be missing from. axum has no list of routes to ask for, but its debug
/// output names each path and the methods it allows.
fn routes() -> Vec<(Method, String)> {
    let (app, _) = app(false);
    let router = format!("{:?}", app.router());
    // The rest is what answers a path that isn't there, with ids of its own.
    let router = router.split_once(", fallback_router: ").expect("axum").0;
    let paths: HashMap<&str, &str> = after_each_id(router)
        .filter_map(|(id, rest)| Some((id, rest.strip_prefix('"')?.split_once('"')?.0)))
        .collect();
    let mut out = Vec::new();
    for (id, rest) in after_each_id(router) {
        if !rest.starts_with("MethodRouter") {
            continue;
        }
        let path = paths[id];
        let allowed = rest.split_once("allow_header: ").expect("allow_header").1;
        let methods = match allowed.strip_prefix("Bytes(b\"") {
            Some(list) => list.split_once('"').expect("a closing quote").0,
            // `any()` takes them all.
            None => "GET,POST,PUT,PATCH,DELETE",
        };
        for method in methods.split(',') {
            out.push((method.parse().expect("a method"), path.to_string()));
        }
    }
    out
}

/// What follows each `RouteId(n): ` in a router's debug output, by `n`.
fn after_each_id(router: &str) -> impl Iterator<Item = (&str, &str)> {
    router
        .split("RouteId(")
        .skip(1)
        .filter_map(|part| part.split_once("): "))
}

/// Should axum's debug output ever change, this says so, and not the tests
/// that would find nothing to complain about.
#[test]
fn the_list_of_routes_is_complete() {
    let real: HashSet<(Method, String)> = routes().into_iter().collect();
    let doc = serde_json::to_value(zm_api::routes::served_openapi()).expect("openapi as json");
    let mut documented = 0;
    for (path, item) in doc["paths"].as_object().expect("paths") {
        for method in item.as_object().expect("operations").keys() {
            let method = method.to_uppercase().parse().expect("a method");
            assert!(
                real.contains(&(method, path.clone())),
                "{path} is in the API document but not in the list: {item}"
            );
            documented += 1;
        }
    }
    assert!(documented > 300, "only {documented} documented routes");
}

fn app(record_viewing: bool) -> (TestApp, TestEntries) {
    let config = AuditLogConfig {
        record_viewing,
        ..Default::default()
    };
    let (log, entries) = AuditLog::for_test(&config, IpKeyExtractor::new(false, &[]));
    let app = TestApp::mock_with(|state| {
        // Every login here comes from one address.
        let mut config = (*state.config).clone();
        config.server.middleware.auth_rate_limit_period_secs = 0;
        state.config = std::sync::Arc::new(config);
        state.audit_log = Some(log);
    });
    (app, entries)
}

/// Every route that takes something other than GET has a rule, or a reason not
/// to. If this fails for a route you added: give it a line in
/// `src/service/audit_log/rules.rs`.
#[test]
fn every_route_that_changes_something_is_recorded_or_excused() {
    let missing: Vec<String> = routes()
        .iter()
        .filter(|(method, path)| matches!(rules::verdict(method, path), Verdict::Unlisted))
        .map(|(method, path)| format!("{method} {path}"))
        .collect();
    assert!(
        missing.is_empty(),
        "no rule in src/service/audit_log/rules.rs for:\n{}",
        missing.join("\n")
    );
}

/// A rule for a route that was renamed or removed records nothing.
#[test]
fn every_rule_is_for_a_route_there_is() {
    let real: HashSet<(String, String)> = routes()
        .into_iter()
        .map(|(method, path)| (method.to_string(), path))
        .collect();
    let ruled = RULES
        .iter()
        .map(|rule| (rule.method.to_string(), format!("/api/v3{}", rule.path)));
    let excused = EXEMPT
        .iter()
        .map(|(method, path, _)| (method.to_string(), format!("/api/v3{path}")));
    let stale: Vec<_> = ruled.chain(excused).filter(|r| !real.contains(r)).collect();
    assert!(stale.is_empty(), "no such route: {stale:?}");
}

/// Calls every recorded route, first as someone who may do anything and then
/// as someone who may do nothing, and looks for the entry.
#[tokio::test]
async fn every_rule_writes_an_entry_when_its_route_is_called() {
    let (app, mut entries) = app(true);
    for (token, may) in [
        (superuser_token(), true),
        (token_with(UserPermissions::default()), false),
    ] {
        let mut silent = Vec::new();
        for rule in RULES.iter() {
            // Any `{param}` becomes 1. The database is a mock that answers
            // nothing, so most of these fail, and that is recorded too.
            let mut path = format!("/api/v3{}", rule.path);
            while let (Some(open), Some(close)) = (path.find('{'), path.find('}')) {
                path.replace_range(open..=close, "1");
            }
            let request = app.request(rule.method.clone(), &path).bearer(&token);
            let request = match rule.op {
                Op::SignIn => {
                    request.json(&serde_json::json!({"username": "sam", "password": "hunter2"}))
                }
                _ => request,
            };
            let status = request.send().await.status;
            let got = entries.take();
            let found = got.len() == 1 && got[0].action == rule.action;
            // A viewing that was recorded a moment ago isn't again.
            let again = rule.op == Op::View || rule.op == Op::Download;
            if !found && !(again && got.is_empty()) {
                silent.push(format!("{} {path} -> {status}: {got:?}", rule.method));
            }
            if let Some(entry) = got.first() {
                assert_eq!(entry.client_ip, Some([127, 0, 0, 1].into()));
                assert!(!format!("{entry:?}").contains("hunter2"));
                if !may && status == axum::http::StatusCode::FORBIDDEN {
                    assert_eq!(entry.outcome, Outcome::Denied, "{path}");
                }
            }
        }
        assert!(
            silent.is_empty(),
            "routes that wrote no entry (as {}):\n{}",
            if may { "administrator" } else { "nobody" },
            silent.join("\n")
        );
    }
}

/// Someone who can reach the port but not sign in must not be able to fill
/// the table.
#[tokio::test]
async fn a_request_without_a_login_is_not_recorded() {
    let (app, mut entries) = app(true);
    for rule in RULES.iter().filter(|rule| rule.op != Op::SignIn) {
        let path = format!("/api/v3{}", rule.path)
            .replace(['{', '}'], "")
            .replace("/id", "/1");
        app.request(rule.method.clone(), &path).send().await;
        app.request(rule.method.clone(), &path)
            .bearer("not-a-token")
            .send()
            .await;
    }
    assert!(entries.take().is_empty());
}

#[tokio::test]
async fn watching_is_recorded_only_when_switched_on() {
    let views: Vec<_> = RULES.iter().filter(|r| r.op == Op::View).collect();
    assert!(views.len() > 5);
    let (off, mut entries) = app(false);
    for rule in views {
        let path = format!("/api/v3{}", rule.path).replace("{monitor_id}", "1");
        let path = path.replace("{id}", "1").replace("{fid}", "1");
        off.request(rule.method.clone(), &path)
            .bearer(&superuser_token())
            .send()
            .await;
    }
    assert!(entries.take().is_empty());
    // A download is, either way.
    off.get("/api/v3/events/1/video", &superuser_token()).await;
    assert_eq!(entries.take().len(), 1);
}

/// There is no way to change or remove an entry.
#[test]
fn the_audit_log_can_only_be_read() {
    let writes: Vec<_> = routes()
        .into_iter()
        .filter(|(method, path)| path.starts_with("/api/v3/audit") && !method.is_safe())
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
}

#[tokio::test]
async fn only_an_administrator_reads_it() {
    let app = TestApp::mock();
    let viewer = token_with(UserPermissions {
        system: zm_api::util::authz::Level::View,
        ..UserPermissions::superuser()
    });
    for path in ["/api/v3/audit", "/api/v3/audit/export"] {
        let status = |r: common::harness::TestResponse| r.status.as_u16();
        assert_eq!(status(app.get(path, &viewer).await), 403, "{path}");
        assert_eq!(status(app.request(Method::GET, path).send().await), 401);
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let request = app.request(method.clone(), path).bearer(&superuser_token());
            assert_eq!(status(request.send().await), 405, "{method} {path}");
        }
    }
}
