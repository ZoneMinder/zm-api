//! GET /api/v3/system/identity (GH #226): the install's stable id.
//!
//! Requires the test database (APP_PROFILE=test-db).
//!
//! These read `ZM_TELEMETRY_UUID` and only ever fill it when it is empty, so
//! they are safe beside any other test: none of them changes a value that is
//! already there.

use crate::common;

use axum::http::StatusCode;
use common::assertions::assert_status;
use common::harness::{superuser_token, token_with, TestApp};
use sea_orm::{ConnectionTrait, Statement};
use zm_api::dto::response::IdentityResponse;
use zm_api::util::authz::UserPermissions;

const PATH: &str = "/api/v3/system/identity";

async fn stored_telemetry_uuid(app: &TestApp) -> String {
    let row = app
        .db
        .query_one_raw(Statement::from_string(
            app.db.get_database_backend(),
            "SELECT Value AS value FROM Config WHERE Name = 'ZM_TELEMETRY_UUID'",
        ))
        .await
        .expect("query")
        .expect("the option has a row once the id has been asked for");
    row.try_get::<String>("", "value").expect("value")
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_id_is_derived_from_the_stored_telemetry_id_and_does_not_change() {
    let app = TestApp::spawn().await;
    let token = superuser_token();

    let first = app.get(PATH, &token).await;
    assert_status(&first, StatusCode::OK);
    let first: IdentityResponse = first.json();
    let second: IdentityResponse = app.get(PATH, &token).await.json();
    assert_eq!(first.install_id, second.install_id);

    // Asking creates the telemetry id if the install had none, and the
    // answer is derived from what is stored, never the stored value itself.
    let telemetry =
        uuid::Uuid::parse_str(stored_telemetry_uuid(&app).await.trim()).expect("a uuid is stored");
    assert_eq!(
        first.install_id,
        zm_api::service::install_id::derive(telemetry).to_string()
    );
    assert_ne!(first.install_id, telemetry.to_string());
}

/// A second server of the same install: its own process, the same database.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn another_server_of_the_install_reports_the_same_id() {
    let token = superuser_token();
    let one: IdentityResponse = TestApp::spawn().await.get(PATH, &token).await.json();
    let two: IdentityResponse = TestApp::spawn().await.get(PATH, &token).await.json();
    assert_eq!(one.install_id, two.install_id);
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_account_with_no_permissions_can_read_it() {
    let app = TestApp::spawn().await;
    let resp = app.get(PATH, &token_with(UserPermissions::default())).await;
    assert_status(&resp, StatusCode::OK);
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn it_requires_a_token() {
    let app = TestApp::spawn().await;
    let resp = app.request(axum::http::Method::GET, PATH).send().await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
