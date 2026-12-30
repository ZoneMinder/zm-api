//! Create the zm-api-owned `audit_log` table: who did what, when, from where.
//!
//! Rows are only ever added, and removed once they are older than the
//! configured retention. User and object names are copied in as they were at
//! the time, so there are no foreign keys: an entry outlives what it names.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

fn audit_log_table() -> TableCreateStatement {
    let text = |name: AuditLog, len: u32| ColumnDef::new(name).string_len(len).to_owned();
    Table::create()
        .table(AuditLog::Table)
        .if_not_exists()
        .col(
            ColumnDef::new(AuditLog::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(ColumnDef::new(AuditLog::CreatedAt).date_time().not_null())
        .col(text(AuditLog::Actor, 16).not_null())
        .col(ColumnDef::new(AuditLog::UserId).unsigned())
        .col(text(AuditLog::UserName, 64))
        .col(text(AuditLog::Credential, 16))
        .col(text(AuditLog::ClientIp, 45))
        .col(text(AuditLog::Action, 64).not_null())
        .col(text(AuditLog::ObjectKind, 32).not_null())
        .col(text(AuditLog::ObjectId, 64))
        .col(text(AuditLog::ObjectName, 191))
        .col(text(AuditLog::Result, 16).not_null())
        .col(ColumnDef::new(AuditLog::Status).small_unsigned())
        .col(ColumnDef::new(AuditLog::Changes).text())
        .col(ColumnDef::new(AuditLog::Details).text())
        .col(ColumnDef::new(AuditLog::ServerId).unsigned())
        .to_owned()
}

fn indexes() -> Vec<IndexCreateStatement> {
    let index = |name: &str, columns: Vec<AuditLog>| {
        let mut index = Index::create();
        index.name(name).table(AuditLog::Table).if_not_exists();
        for column in columns {
            index.col(column);
        }
        index
    };
    vec![
        index("audit_log_created_at_idx", vec![AuditLog::CreatedAt]),
        index("audit_log_user_id_idx", vec![AuditLog::UserId]),
        index("audit_log_action_idx", vec![AuditLog::Action]),
        index(
            "audit_log_object_idx",
            vec![AuditLog::ObjectKind, AuditLog::ObjectId],
        ),
    ]
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.create_table(audit_log_table()).await?;
        for index in indexes() {
            manager.create_index(index).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(AuditLog::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum AuditLog {
    #[sea_orm(iden = "audit_log")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "created_at")]
    CreatedAt,
    #[sea_orm(iden = "actor")]
    Actor,
    #[sea_orm(iden = "user_id")]
    UserId,
    #[sea_orm(iden = "user_name")]
    UserName,
    #[sea_orm(iden = "credential")]
    Credential,
    #[sea_orm(iden = "client_ip")]
    ClientIp,
    #[sea_orm(iden = "action")]
    Action,
    #[sea_orm(iden = "object_kind")]
    ObjectKind,
    #[sea_orm(iden = "object_id")]
    ObjectId,
    #[sea_orm(iden = "object_name")]
    ObjectName,
    #[sea_orm(iden = "result")]
    Result,
    #[sea_orm(iden = "status")]
    Status,
    #[sea_orm(iden = "changes")]
    Changes,
    #[sea_orm(iden = "details")]
    Details,
    #[sea_orm(iden = "server_id")]
    ServerId,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{MysqlQueryBuilder, PostgresQueryBuilder};

    #[test]
    fn table_ddl_has_the_columns_the_entity_reads() {
        use sea_orm::{IdenStatic, Iterable};
        for sql in [
            audit_log_table().to_string(MysqlQueryBuilder),
            audit_log_table().to_string(PostgresQueryBuilder),
        ] {
            let sql = sql.to_lowercase();
            assert!(sql.contains("primary key"), "{sql}");
            for column in crate::entity::audit_log::Column::iter() {
                assert!(sql.contains(column.as_str()), "{}: {sql}", column.as_str());
            }
        }
    }
}
