//! Reading an object's row, to see what a request changed in it.

use std::time::Duration;

use sea_orm::sea_query::{Alias, Asterisk, Expr, ExprTrait, Query};
use sea_orm::{DatabaseConnection, DbErr, FromQueryResult, JsonValue};

use super::kinds::Kind;
use super::mask::Row;

/// How long a request may wait for one read. Past it the entry is written
/// without the changes.
const LIMIT: Duration = Duration::from_millis(500);

/// Which row: field names with their values.
pub type Key = Vec<(&'static str, String)>;

/// The row `key` names, `Ok(None)` if there is none.
pub async fn read(db: &DatabaseConnection, kind: &Kind, key: &Key) -> Result<Option<Row>, DbErr> {
    let mut query = Query::select();
    query
        .column(Asterisk)
        .from(Alias::new(&kind.table))
        .limit(1);
    for (field, value) in key {
        let Some(column) = kind.column(field) else {
            return Err(DbErr::Custom(format!("{} has no {field}", kind.name)));
        };
        let column = Expr::col(Alias::new(column));
        // Every key is a number but a setting's name.
        query.and_where(if *field == "name" {
            column.eq(value.as_str())
        } else {
            let Ok(number) = value.parse::<u64>() else {
                return Ok(None);
            };
            column.eq(number)
        });
    }
    let row = JsonValue::find_by_statement(db.get_database_backend().build(&query)).one(db);
    let row = tokio::time::timeout(LIMIT, row)
        .await
        .map_err(|_| DbErr::Custom("the database took too long".to_string()))??;
    Ok(row.and_then(|row| match row {
        JsonValue::Object(columns) => Some(by_field(kind, columns)),
        _ => None,
    }))
}

/// A row under the API's field names. A column this build has no name for
/// keeps its own.
fn by_field(kind: &Kind, columns: Row) -> Row {
    columns
        .into_iter()
        .map(|(column, value)| match kind.field(&column) {
            Some(field) => (field.to_string(), value),
            None => (column, value),
        })
        .collect()
}
