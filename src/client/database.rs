use std::time::Duration;

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DatabaseConnectionType, DbErr,
    SqlxMySqlConnector,
};
use sea_orm_migration::MigratorTrait;
use sqlx::mysql::MySqlPoolOptions;
use sqlx::{AssertSqlSafe, Executor};
use tracing::info;

use crate::configure::AppConfig;
use crate::error::AppResult;
use crate::util;

pub type DatabaseClient = DatabaseConnection;

pub trait DatabaseClientExt: Sized {
    fn build_from_config(config: &AppConfig) -> impl std::future::Future<Output = AppResult<Self>>;
}

impl DatabaseClientExt for DatabaseClient {
    async fn build_from_config(config: &AppConfig) -> AppResult<Self> {
        let db_cfg = &config.db;
        let mut opt = ConnectOptions::new(db_cfg.get_url());
        opt.max_connections(db_cfg.max_connections)
            .min_connections(db_cfg.min_connections)
            .connect_timeout(Duration::from_secs(db_cfg.connect_timeout_secs))
            .acquire_timeout(Duration::from_secs(db_cfg.acquire_timeout_secs))
            .idle_timeout(Duration::from_secs(db_cfg.idle_timeout_secs))
            .max_lifetime(Duration::from_secs(db_cfg.max_lifetime_secs))
            // Ping a pooled connection only after it has sat idle, not on every
            // checkout: the default pings before every query, which costs a round
            // trip per query. Idle connections are the ones a server timeout,
            // proxy or firewall drops.
            .test_before_acquire_if_idle_for(Duration::from_secs(30))
            // Per-statement logging is off unless explicitly enabled — see the
            // perf note on `DatabaseConfig::sqlx_logging`.
            .sqlx_logging(db_cfg.sqlx_logging)
            .sqlx_logging_level(log::LevelFilter::Debug);
        let db = Database::connect(opt).await?;
        Ok(db)
    }
}

/// The SQL that has the database stop each query of a session after `limit`.
/// Whoever asked can give up sooner, but the database doesn't notice that and
/// works on.
fn query_limit(limit: Duration) -> String {
    // MariaDB counts seconds and skips a comment for MySQL 8, MySQL counts
    // milliseconds and skips one for MariaDB. Preparing a statement is outside
    // that limit. It can wait only for a lock on the table.
    format!(
        "SET /*M! max_statement_time = {:.3}, */ /*!80000 max_execution_time = {}, */ \
         lock_wait_timeout = {}",
        limit.as_secs_f64().max(0.001),
        limit.as_millis().max(1),
        limit.as_secs().max(1),
    )
}

/// One more connection to the database of `db`, on which it stops each query
/// after `limit`. `None` for a mock.
pub fn connection_with_query_limit(
    db: &DatabaseConnection,
    limit: Duration,
) -> Option<DatabaseConnection> {
    if !matches!(db.inner, DatabaseConnectionType::SqlxMySqlPoolConnection(_)) {
        return None;
    }
    let options = db.get_mysql_connection_pool().connect_options();
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(limit)
        .after_connect(move |connection, _| {
            let set = AssertSqlSafe(query_limit(limit));
            Box::pin(async move { connection.execute(set).await.map(|_| ()) })
        })
        .connect_lazy_with((*options).clone());
    Some(SqlxMySqlConnector::from_sqlx_mysql_pool(pool))
}

/// Change the limit of a [`connection_with_query_limit`].
pub async fn set_query_limit(db: &DatabaseConnection, limit: Duration) -> Result<(), DbErr> {
    db.execute_unprepared(&query_limit(limit)).await.map(|_| ())
}

async fn create_database(db: &DatabaseConnection, database_name: &str) -> AppResult {
    db.execute_unprepared(&format!("CREATE DATABASE {database_name}"))
        .await?;
    tracing::info!("Create new database: {database_name}.");
    Ok(())
}

pub async fn setup_new_database(config: &mut AppConfig) -> AppResult<DatabaseClient> {
    info!("Setup new database for the test.");
    let db = DatabaseClient::build_from_config(config).await?;
    config.db.database_name =
        util::random::generate_random_string_with_prefix("test_db").to_lowercase();
    create_database(&db, &config.db.database_name).await?;
    Ok(db)
}

pub async fn drop_database(db: &DatabaseConnection, database_name: &str) -> AppResult {
    let drop_query = format!("DROP DATABASE {database_name} WITH (FORCE);");
    db.execute_unprepared(&drop_query).await?;
    info!("Drop database: {database_name}.");
    Ok(())
}

pub async fn migrate_database(db: &DatabaseConnection) -> AppResult {
    info!("Start migrate database.");
    // A database whose ZM schema was created externally (zm_create.sql.in in
    // CI/dev, or a bridged legacy install) must have the baseline stamped,
    // not executed. Errors out when an old legacy schema needs the bridge.
    crate::migration::stamp::stamp_baseline_if_schema_current(db).await?;
    if crate::migration::schema_check::check(db).await?.is_older() {
        // ZoneMinder's tables are its own to upgrade.
        crate::migration::create_own_tables(db).await?;
    } else {
        crate::migration::Migrator::up(db, None).await?;
    }
    info!("Migrate database successfully done.");
    Ok(())
}
