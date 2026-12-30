//! `/mcp`, the MCP server for assistants (`[mcp]`, off by default).

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::any_service;
use axum::Router;

use super::OriginRule;
use crate::error::AppError;
use crate::handlers::mcp;
use crate::server::state::AppState;
use crate::util::claim::UserClaims;
use crate::util::middleware::extract_token_from_header;

pub const PATH: &str = "/mcp";

#[derive(Clone)]
struct Gate {
    state: AppState,
    origins: Arc<Vec<OriginRule>>,
}

/// `origins` are the ones CORS lets in.
pub(super) fn add_mcp_routes(
    router: Router<AppState>,
    state: AppState,
    origins: Vec<OriginRule>,
) -> Router<AppState> {
    let gate = Gate {
        state: state.clone(),
        origins: Arc::new(origins),
    };
    router.route(
        PATH,
        any_service(mcp::service(state)).layer(from_fn_with_state(gate, admit)),
    )
}

/// Let a request in with a valid access token in its header. The protocol
/// wants a page from an unknown origin turned away as well, whatever it sends,
/// and never a token in the URL.
async fn admit(State(gate): State<Gate>, mut request: Request, next: Next) -> Response {
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        if !gate.origins.iter().any(|rule| rule.matches(origin)) {
            let why = "This origin is not in server.allowed_origins";
            return AppError::PermissionDeniedError(why.into()).into_response();
        }
    }
    let claims = match user(&gate.state, &request) {
        Ok(claims) => claims,
        Err(why) => {
            let mut response = AppError::UnauthorizedError(why.into()).into_response();
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return response;
        }
    };
    request.extensions_mut().insert(claims);
    next.run(request).await
}

fn user(state: &AppState, request: &Request) -> Result<UserClaims, &'static str> {
    let token = extract_token_from_header(request)
        .ok_or("Log in at /api/v3/auth/login and send the access token as Authorization: Bearer")?;
    let claims = UserClaims::decode_access(&token).map_err(|_| "Invalid or expired token")?;
    if state.revocations.is_revoked(claims.uid, claims.iat) {
        return Err("The token has been revoked");
    }
    Ok(claims)
}
