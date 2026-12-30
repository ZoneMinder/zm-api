//! DB query layer for the zm-api-owned `audit_log` table. Entries are added
//! and, once old, removed. Nothing here changes one.

use sea_orm::sea_query::LikeExpr;
use sea_orm::*;

use crate::entity::audit_log::{ActiveModel, Column, Entity, Model};
use crate::entity::users;

/// Rows removed in one statement, so that a big clean-up doesn't hold the
/// table's locks while entries wait to be written.
const EXPIRE_BATCH: u64 = 5_000;

/// Which entries to return.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub user_id: Option<u32>,
    pub user_name: Option<String>,
    /// An action, or the part before the dot for all of a kind.
    pub action: Option<String>,
    pub object_kind: Option<String>,
    pub object_id: Option<String>,
    pub result: Option<String>,
    pub client_ip: Option<String>,
    pub server_id: Option<u32>,
    pub from: Option<jiff::Timestamp>,
    pub to: Option<jiff::Timestamp>,
}

impl Filter {
    fn condition(&self) -> Condition {
        let at =
            |t: jiff::Timestamp| crate::util::time::db_datetime(crate::util::time::utc_civil(t));
        let group = self.action.as_deref().map(|action| {
            let escaped = action
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            Condition::any()
                .add(Column::Action.eq(action))
                .add(Column::Action.like(LikeExpr::new(format!("{escaped}.%")).escape('\\')))
        });
        Condition::all()
            .add_option(self.user_id.map(|v| Column::UserId.eq(v)))
            .add_option(self.user_name.as_deref().map(|v| Column::UserName.eq(v)))
            .add_option(group)
            .add_option(
                self.object_kind
                    .as_deref()
                    .map(|v| Column::ObjectKind.eq(v)),
            )
            .add_option(self.object_id.as_deref().map(|v| Column::ObjectId.eq(v)))
            .add_option(self.result.as_deref().map(|v| Column::Result.eq(v)))
            .add_option(self.client_ip.as_deref().map(|v| Column::ClientIp.eq(v)))
            .add_option(self.server_id.map(|v| Column::ServerId.eq(v)))
            .add_option(self.from.map(|v| Column::CreatedAt.gte(at(v))))
            .add_option(self.to.map(|v| Column::CreatedAt.lte(at(v))))
    }
}

/// Store new entries. Their `id` is given by the database.
pub async fn insert(db: &DatabaseConnection, rows: Vec<Model>) -> Result<(), DbErr> {
    let rows = rows.into_iter().map(|row| {
        let mut row = row.into_active_model().reset_all();
        row.id = NotSet;
        row
    });
    let rows: Vec<ActiveModel> = rows.collect();
    Entity::insert_many(rows).exec_without_returning(db).await?;
    Ok(())
}

/// A page of entries, newest first unless `oldest_first`, and how many match.
pub async fn find(
    db: &DatabaseConnection,
    filter: &Filter,
    oldest_first: bool,
    page: u64,
    page_size: u64,
) -> Result<(Vec<Model>, u64), DbErr> {
    let order = if oldest_first {
        Order::Asc
    } else {
        Order::Desc
    };
    let pages = Entity::find()
        .filter(filter.condition())
        .order_by(Column::Id, order)
        .paginate(db, page_size);
    let total = pages.num_items().await?;
    Ok((pages.fetch_page(page - 1).await?, total))
}

/// The next `limit` entries older than `before`, newest first. For reading
/// all of them without counting or skipping.
pub async fn find_before(
    db: &DatabaseConnection,
    filter: &Filter,
    before: Option<i64>,
    limit: u64,
) -> Result<Vec<Model>, DbErr> {
    Entity::find()
        .filter(filter.condition())
        .filter(Condition::all().add_option(before.map(|id| Column::Id.lt(id))))
        .order_by_desc(Column::Id)
        .limit(limit)
        .all(db)
        .await
}

/// Remove entries older than `days`; returns how many.
pub async fn delete_older_than(db: &DatabaseConnection, days: u32) -> Result<u64, DbErr> {
    let age = jiff::SignedDuration::from_hours(i64::from(days) * 24);
    let cutoff = jiff::Timestamp::now()
        .checked_sub(age)
        .map_err(|e| DbErr::Custom(e.to_string()))?;
    let cutoff = crate::util::time::db_datetime(crate::util::time::utc_civil(cutoff));
    let mut removed = 0;
    loop {
        let ids: Vec<i64> = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::CreatedAt.lt(cutoff))
            .order_by_asc(Column::Id)
            .limit(EXPIRE_BATCH)
            .into_tuple()
            .all(db)
            .await?;
        if ids.is_empty() {
            return Ok(removed);
        }
        let gone = Entity::delete_many()
            .filter(Column::Id.is_in(ids))
            .exec(db)
            .await?;
        removed += gone.rows_affected;
    }
}

/// The account called `name`: its id, and its name as the account has it.
pub async fn account_named(
    db: &DatabaseConnection,
    name: &str,
) -> Result<Option<(u32, String)>, DbErr> {
    users::Entity::find()
        .select_only()
        .columns([users::Column::Id, users::Column::Username])
        .filter(users::Column::Username.eq(name))
        .into_tuple()
        .one(db)
        .await
}
