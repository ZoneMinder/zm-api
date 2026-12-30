//! Reading the audit log: a page at a time, or all of it as CSV.

use futures::{Stream, StreamExt};

use crate::dto::request::audit_log::{AuditFilter, AuditQueryParams, AuditSort};
use crate::dto::response::audit_log::{AuditEntryResponse, PaginatedAuditResponse};
use crate::dto::{PaginatedResponse, PaginationParams};
use crate::entity::audit_log::Model;
use crate::error::AppResult;
use crate::repo::audit_log::{self as repo, Filter};
use crate::server::state::AppState;

const DEFAULT_PAGE_SIZE: u64 = 50;

/// Rows read from the database at a time for an export.
const EXPORT_BATCH: u64 = 1_000;

fn filter(params: &AuditFilter) -> Filter {
    let text = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
    Filter {
        user_id: params.user_id,
        user_name: text(&params.user),
        action: text(&params.action),
        object_kind: text(&params.object_kind),
        object_id: text(&params.object_id),
        result: params.result.map(|r| r.as_str().to_string()),
        // As it is stored, however it was typed.
        client_ip: text(&params.client_ip).map(|ip| {
            ip.parse::<std::net::IpAddr>()
                .map_or(ip, |ip| ip.to_canonical().to_string())
        }),
        server_id: params.server_id,
        from: params.start_time.as_ref().map(|t| t.0),
        to: params.end_time.as_ref().map(|t| t.0),
    }
}

pub async fn list(
    state: &AppState,
    params: &AuditQueryParams,
    wanted: &AuditFilter,
) -> AppResult<PaginatedAuditResponse> {
    let paging = PaginationParams {
        page: params.page,
        page_size: Some(params.page_size.unwrap_or(DEFAULT_PAGE_SIZE)),
    };
    let (rows, total) = repo::find(
        state.db(),
        &filter(wanted),
        params.sort == Some(AuditSort::Asc),
        paging.page(),
        paging.page_size(),
    )
    .await?;
    let items = rows.into_iter().map(AuditEntryResponse::from).collect();
    let page = PaginatedResponse::from_params(items, total, &paging);
    Ok(PaginatedAuditResponse {
        items: page.items,
        total: page.total,
        per_page: page.per_page,
        current_page: page.current_page,
        last_page: page.last_page,
    })
}

const HEADER: &str = "id,time,actor,user_id,user_name,credential,client_ip,action,object_kind,\
object_id,object_name,result,status,changes,details,server_id\r\n";

/// Every matching entry as CSV, newest first. The first rows are read here, so
/// a database that is away is an error and not half a file; the rest are read
/// as the client takes them.
pub async fn csv(
    state: &AppState,
    wanted: &AuditFilter,
) -> AppResult<impl Stream<Item = Result<String, sea_orm::DbErr>> + Send + 'static> {
    let db = state.db.clone();
    let filter = filter(wanted);
    let first = repo::find_before(db.as_ref(), &filter, None, EXPORT_BATCH).await?;
    let more = |rows: &[Model]| {
        let full = rows.len() as u64 == EXPORT_BATCH;
        rows.last().filter(|_| full).map(|last| last.id)
    };
    let next = more(&first);
    let head = HEADER.to_string() + &first.into_iter().map(line).collect::<String>();
    let rest = futures::stream::try_unfold(next, move |next| {
        let (db, filter) = (db.clone(), filter.clone());
        async move {
            let Some(before) = next else { return Ok(None) };
            let rows = repo::find_before(db.as_ref(), &filter, Some(before), EXPORT_BATCH)
                .await
                .inspect_err(|e| tracing::error!("audit log export stopped: {e}"))?;
            let next = more(&rows);
            Ok(Some((rows.into_iter().map(line).collect::<String>(), next)))
        }
    });
    Ok(futures::stream::iter([Ok(head)]).chain(rest))
}

fn line(row: Model) -> String {
    let number = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
    let time = crate::util::time::rfc3339_z(crate::util::time::utc_instant(row.created_at));
    let cells = [
        row.id.to_string(),
        time,
        row.actor,
        number(row.user_id),
        row.user_name.unwrap_or_default(),
        row.credential.unwrap_or_default(),
        row.client_ip.unwrap_or_default(),
        row.action,
        row.object_kind,
        row.object_id.unwrap_or_default(),
        row.object_name.unwrap_or_default(),
        row.result,
        number(row.status.map(u32::from)),
        row.changes.unwrap_or_default(),
        row.details.unwrap_or_default(),
        number(row.server_id),
    ];
    let cells: Vec<String> = cells.iter().map(|text| cell(text)).collect();
    format!("{}\r\n", cells.join(","))
}

/// One CSV cell (RFC 4180). Text that a spreadsheet would run as a formula
/// gets a `'` in front: a monitor can be named `=HYPERLINK(...)`.
fn cell(text: &str) -> String {
    let formula = text.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let text = if formula {
        format!("'{text}")
    } else {
        text.to_string()
    };
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_csv_cell_is_quoted_and_never_a_formula() {
        assert_eq!(cell("Front door"), "Front door");
        assert_eq!(cell("a,b"), "\"a,b\"");
        assert_eq!(cell("say \"hi\"\n"), "\"say \"\"hi\"\"\n\"");
        assert_eq!(cell("=1+1"), "'=1+1");
        assert_eq!(cell("@SUM(A1,A2)"), "\"'@SUM(A1,A2)\"");
        assert_eq!(cell("-5"), "'-5");
    }

    #[test]
    fn the_header_names_every_cell() {
        let row = Model {
            id: 1,
            created_at: crate::util::time::db_utc_now(),
            actor: "user".into(),
            user_id: None,
            user_name: None,
            credential: None,
            client_ip: None,
            action: "a".into(),
            object_kind: "k".into(),
            object_id: None,
            object_name: None,
            result: "success".into(),
            status: Some(200),
            changes: None,
            details: None,
            server_id: None,
        };
        assert_eq!(HEADER.split(',').count(), line(row).split(',').count());
    }
}
