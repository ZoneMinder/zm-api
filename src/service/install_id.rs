//! This install's stable id, for clients that must tell one ZoneMinder from
//! another whatever address they reach it by (Home Assistant's unique id,
//! #226).
//!
//! Nothing new is stored. The id is derived from `ZM_TELEMETRY_UUID`, an
//! option ZoneMinder itself defines: it lives in the database every server of
//! an install shares, survives ZoneMinder's upgrades (which delete any
//! `Config` row ZoneMinder doesn't know) and moves with the database to a new
//! host. A row of zm-api's own would do none of that.
//!
//! The telemetry id itself is what an install sends to zoneminder.com, so it
//! is not handed to API clients. The derivation is one-way: a client that
//! holds the install id can't get the telemetry id back.

use sea_orm::DatabaseConnection;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::service::maintenance::telemetry::telemetry_uuid;

/// The namespace install ids are derived under. Changing it changes every
/// install's id, so it never changes.
const NAMESPACE: Uuid = Uuid::from_u128(0x11eb84b9_9db5_419b_8b59_ada079373d68);

/// The install id for a given telemetry id.
pub fn derive(telemetry: Uuid) -> Uuid {
    Uuid::new_v5(&NAMESPACE, telemetry.as_bytes())
}

/// This install's id. The telemetry id it derives from is created if the
/// install has none yet; if that can't be stored the answer is an error, not
/// an id that would be different on the next request.
pub async fn install_id(db: &DatabaseConnection) -> AppResult<Uuid> {
    telemetry_uuid(db).await.map(derive).ok_or_else(|| {
        AppError::ServiceUnavailableError(
            "this install has no id yet, and one could not be saved".to_string(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn telemetry() -> Uuid {
        Uuid::parse_str("6f1c2a9e-3b7d-4c21-9e0a-5d8f1b2c3a4e").unwrap()
    }

    /// The id is part of the API's contract with every client that stored
    /// it. This fails if the namespace or the derivation ever changes.
    #[test]
    fn the_derivation_is_fixed() {
        assert_eq!(
            derive(telemetry()).to_string(),
            "c3267bbb-2c95-5f29-8056-223ef670bd94"
        );
    }

    #[test]
    fn it_is_not_the_telemetry_id() {
        assert_ne!(derive(telemetry()), telemetry());
    }

    #[test]
    fn different_installs_get_different_ids() {
        let other = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        assert_ne!(derive(telemetry()), derive(other));
    }
}
