//! Create the zm-api-owned tables for what zm-next's analysis stages find:
//! `zmnext_plate` (plate passes), `zmnext_speed` (vehicle speeds),
//! `zmnext_face` (sightings of enrolled people) and `zmnext_review`
//! (descriptions and reviews, every one of them).
//!
//! They share the columns the API filters by: `event_id`, `monitor_id` and
//! `occurred_at`, which is UTC. `event_id` and `monitor_id` are logical FKs
//! with no hard constraint, like `media_jobs`; `event_id` is null for a result
//! with no event, such as a plate read on a monitor that records nothing.
//! `service::zmnext::results` removes the rows of deleted events.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// A table with the columns all four have.
fn table(backend: DatabaseBackend, name: Results) -> TableCreateStatement {
    let mut id = ColumnDef::new(Results::Id);
    let mut table = Table::create();
    match backend {
        DatabaseBackend::MySql => {
            id.big_unsigned();
            // A model writes the text, and an old database's own character set
            // may not hold it.
            table.character_set("utf8mb4");
        }
        // Postgres has no unsigned auto-increment.
        _ => {
            id.big_integer();
        }
    };
    table
        .table(name)
        .if_not_exists()
        .col(id.not_null().auto_increment().primary_key())
        .col(ColumnDef::new(Results::EventId).big_unsigned().null())
        .col(ColumnDef::new(Results::MonitorId).unsigned().not_null())
        .col(ColumnDef::new(Results::StreamId).unsigned().not_null())
        .col(ColumnDef::new(Results::TrackId).big_integer().null())
        .col(ColumnDef::new(Results::OccurredAt).date_time().not_null());
    table
}

fn plate_table(backend: DatabaseBackend) -> TableCreateStatement {
    table(backend, Results::Plate)
        .col(ColumnDef::new(Results::FirstSeenAt).date_time().not_null())
        // The worker's number for the vehicle, which starts again with it.
        .col(ColumnDef::new(Results::Visit).big_unsigned().not_null())
        .col(ColumnDef::new(Results::PlateText).string_len(16).null())
        // confident | doubtful | unreadable
        .col(ColumnDef::new(Results::Result).string_len(16).not_null())
        .col(ColumnDef::new(Results::Confidence).double().not_null())
        .col(ColumnDef::new(Results::Views).unsigned().not_null())
        .col(ColumnDef::new(Results::PlatePx).unsigned().not_null())
        .col(ColumnDef::new(Results::Direction).string_len(16).not_null())
        .col(ColumnDef::new(Results::Label).string_len(64).not_null())
        .col(ColumnDef::new(Results::Watchlisted).boolean().not_null())
        .to_owned()
}

fn speed_table(backend: DatabaseBackend) -> TableCreateStatement {
    table(backend, Results::Speed)
        .col(ColumnDef::new(Results::Kmh).double().not_null())
        .col(ColumnDef::new(Results::MarginKmh).double().not_null())
        .col(ColumnDef::new(Results::Direction).string_len(16).not_null())
        .col(ColumnDef::new(Results::Label).string_len(64).not_null())
        .col(ColumnDef::new(Results::LengthM).double().not_null())
        .col(ColumnDef::new(Results::DistanceM).double().not_null())
        .col(ColumnDef::new(Results::Frames).unsigned().not_null())
        .col(ColumnDef::new(Results::LimitKmh).double().null())
        .col(ColumnDef::new(Results::OverLimit).boolean().null())
        .to_owned()
}

fn face_table(backend: DatabaseBackend) -> TableCreateStatement {
    table(backend, Results::Face)
        .col(ColumnDef::new(Results::FirstSeenAt).date_time().not_null())
        .col(ColumnDef::new(Results::Name).string_len(128).not_null())
        .col(ColumnDef::new(Results::Similarity).double().not_null())
        .col(ColumnDef::new(Results::Frames).unsigned().not_null())
        .to_owned()
}

fn review_table(backend: DatabaseBackend) -> TableCreateStatement {
    table(backend, Results::Review)
        // description | review
        .col(ColumnDef::new(Results::Kind).string_len(16).not_null())
        // normal | unusual | urgent
        .col(ColumnDef::new(Results::Rating).string_len(16).null())
        .col(ColumnDef::new(Results::Summary).text().not_null())
        .col(ColumnDef::new(Results::Label).string_len(64).not_null())
        // single | montage | narrative
        .col(ColumnDef::new(Results::Mode).string_len(16).not_null())
        .col(ColumnDef::new(Results::Model).string_len(128).not_null())
        .col(ColumnDef::new(Results::Provider).string_len(64).not_null())
        .to_owned()
}

/// Every index: by event, by monitor and time, by time (every monitor, and
/// the retention sweep), and by what each table is searched for. With the names
/// of its table and itself.
fn indexes() -> Vec<(String, String, IndexCreateStatement)> {
    use Results::*;
    let mut out = Vec::new();
    let mut add = |table: Results, name: &str, columns: &[Results]| {
        let mut index = Index::create();
        index.if_not_exists().name(name).table(table);
        for column in columns {
            index.col(*column);
        }
        out.push((table.to_string(), name.to_string(), index));
    };
    for (table, name) in [
        (Plate, "plate"),
        (Speed, "speed"),
        (Face, "face"),
        (Review, "review"),
    ] {
        add(table, &format!("idx_zmnext_{name}_event"), &[EventId]);
        add(
            table,
            &format!("idx_zmnext_{name}_monitor_time"),
            &[MonitorId, OccurredAt],
        );
        add(table, &format!("idx_zmnext_{name}_time"), &[OccurredAt]);
    }
    add(
        Plate,
        "idx_zmnext_plate_plate_time",
        &[PlateText, OccurredAt],
    );
    add(Face, "idx_zmnext_face_name_time", &[Name, OccurredAt]);
    add(
        Review,
        "idx_zmnext_review_rating_time",
        &[Rating, OccurredAt],
    );
    out
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        for table in [
            plate_table(backend),
            speed_table(backend),
            face_table(backend),
            review_table(backend),
        ] {
            manager.create_table(table).await?;
        }
        for (table, name, index) in indexes() {
            // MySQL has no `IF NOT EXISTS` here, and a migration that was cut
            // short runs again from the start.
            if !manager.has_index(table, name).await? {
                manager.create_index(index).await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [
            Results::Plate,
            Results::Speed,
            Results::Face,
            Results::Review,
        ] {
            manager
                .drop_table(Table::drop().table(table).to_owned())
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden, Clone, Copy)]
enum Results {
    #[sea_orm(iden = "zmnext_plate")]
    Plate,
    #[sea_orm(iden = "zmnext_speed")]
    Speed,
    #[sea_orm(iden = "zmnext_face")]
    Face,
    #[sea_orm(iden = "zmnext_review")]
    Review,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "event_id")]
    EventId,
    #[sea_orm(iden = "monitor_id")]
    MonitorId,
    #[sea_orm(iden = "stream_id")]
    StreamId,
    #[sea_orm(iden = "track_id")]
    TrackId,
    #[sea_orm(iden = "occurred_at")]
    OccurredAt,
    #[sea_orm(iden = "first_seen_at")]
    FirstSeenAt,
    #[sea_orm(iden = "visit")]
    Visit,
    #[sea_orm(iden = "plate")]
    PlateText,
    #[sea_orm(iden = "result")]
    Result,
    #[sea_orm(iden = "confidence")]
    Confidence,
    #[sea_orm(iden = "views")]
    Views,
    #[sea_orm(iden = "plate_px")]
    PlatePx,
    #[sea_orm(iden = "direction")]
    Direction,
    #[sea_orm(iden = "label")]
    Label,
    #[sea_orm(iden = "watchlisted")]
    Watchlisted,
    #[sea_orm(iden = "kmh")]
    Kmh,
    #[sea_orm(iden = "margin_kmh")]
    MarginKmh,
    #[sea_orm(iden = "length_m")]
    LengthM,
    #[sea_orm(iden = "distance_m")]
    DistanceM,
    #[sea_orm(iden = "frames")]
    Frames,
    #[sea_orm(iden = "limit_kmh")]
    LimitKmh,
    #[sea_orm(iden = "over_limit")]
    OverLimit,
    #[sea_orm(iden = "name")]
    Name,
    #[sea_orm(iden = "similarity")]
    Similarity,
    #[sea_orm(iden = "kind")]
    Kind,
    #[sea_orm(iden = "rating")]
    Rating,
    #[sea_orm(iden = "summary")]
    Summary,
    #[sea_orm(iden = "mode")]
    Mode,
    #[sea_orm(iden = "model")]
    Model,
    #[sea_orm(iden = "provider")]
    Provider,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{MysqlQueryBuilder, PostgresQueryBuilder};

    #[test]
    fn every_table_has_what_the_api_filters_by() {
        for make in [plate_table, speed_table, face_table, review_table] {
            let mysql = make(DatabaseBackend::MySql).to_string(MysqlQueryBuilder);
            let postgres = make(DatabaseBackend::Postgres).to_string(PostgresQueryBuilder);
            assert!(mysql.contains("utf8mb4"), "{mysql}");
            assert!(!postgres.contains("utf8mb4"), "{postgres}");
            for sql in [mysql, postgres] {
                for column in ["event_id", "monitor_id", "occurred_at"] {
                    assert!(sql.contains(column), "{column}: {sql}");
                }
            }
        }
        assert_eq!(indexes().len(), 4 * 3 + 3);
    }
}
