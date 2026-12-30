//! The MCP server at `/mcp`: the tools of [`crate::service::assistant`] in the
//! Model Context Protocol, over its Streamable HTTP transport.
//!
//! `rmcp` speaks the protocol. It answers clients of the stateless revision
//! (2026-07-28) and those of the earlier ones that begin with `initialize`,
//! which is most of them. Neither gets a session: each request carries its
//! token and stands alone.

use std::sync::Arc;

use axum::http::request::Parts;
use base64::Engine;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::Value;

use crate::server::state::AppState;
use crate::service::assistant::{self, CallError, Output};
use crate::service::audit_log::{Actor, Entry, Outcome};
use crate::util::claim::UserClaims;

/// Larger than any call to these tools.
const MAX_BODY: usize = 256 * 1024;

/// Answers one request.
#[derive(Clone)]
pub struct McpServer {
    state: AppState,
}

/// The protocol's side of `/mcp`. The router in front of it checks the token
/// and the origin.
pub fn service(state: AppState) -> StreamableHttpService<McpServer, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // This checks that the request names a host the server knows, against
        // web pages that point their own name at a local server. Such a page
        // has no token, and this server doesn't know what it is called.
        .disable_allowed_hosts()
        .with_max_request_body_bytes(MAX_BODY);
    StreamableHttpService::new(
        move || {
            Ok(McpServer {
                state: state.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

/// The HTTP request this message came in.
fn http(context: &RequestContext<RoleServer>) -> Option<&Parts> {
    context.extensions.get::<Parts>()
}

/// The user of the token this request came with.
fn claims(context: &RequestContext<RoleServer>) -> Result<UserClaims, ErrorData> {
    http(context)
        .and_then(|parts| parts.extensions.get::<UserClaims>())
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("the request has no user", None))
}

fn described(tool: &assistant::Tool) -> Tool {
    let schema = match (tool.input)() {
        Value::Object(schema) => schema,
        _ => Default::default(),
    };
    Tool::new(tool.name, tool.description, Arc::new(schema))
        .with_title(tool.title)
        .with_annotations(
            ToolAnnotations::with_title(tool.title)
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        )
}

/// A result as text, which every client reads. It is JSON, so what a camera
/// wrote stays inside its own string.
fn answer(output: Output) -> CallToolResult {
    let mut content = vec![ContentBlock::text(output.data.to_string())];
    if let Some(jpeg) = output.picture {
        let data = base64::engine::general_purpose::STANDARD.encode(jpeg);
        content.push(ContentBlock::image(data, "image/jpeg"));
    }
    CallToolResult::success(content)
}

impl McpServer {
    /// Note in the audit log that an assistant used a tool for this user. An
    /// assistant asks many times for one answer, so once in a while will do.
    /// What it asked for holds plates and names and is left out.
    fn record(
        &self,
        context: &RequestContext<RoleServer>,
        claims: &UserClaims,
        tool: &str,
        answered: bool,
    ) {
        let Some(log) = &self.state.audit_log else {
            return;
        };
        let actor = Actor::User {
            id: claims.uid,
            name: Some(claims.user.clone()),
            credential: "session",
        };
        let mut entry = Entry::new(actor, "assistant.ask", "assistant_tool")
            .object(tool)
            .outcome(if answered {
                Outcome::Success
            } else {
                Outcome::Failed
            });
        entry.client_ip =
            http(context).and_then(|parts| log.client_ip(&parts.extensions, &parts.headers));
        log.record_once(entry);
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("zoneminder", env!("CARGO_PKG_VERSION"))
                    .with_title("ZoneMinder"),
            )
            .with_instructions(assistant::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let claims = claims(&context)?;
        let tools = assistant::tools_for(&self.state, &claims).map(described);
        Ok(ListToolsResult::with_all_items(tools.collect()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let claims = claims(&context)?;
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let result = assistant::call(&self.state, &claims, &request.name, arguments).await;
        if !matches!(result, Err(CallError::Unknown)) {
            self.record(&context, &claims, &request.name, result.is_ok());
        }
        match result {
            Ok(output) => Ok(answer(output).into()),
            Err(CallError::Refused(why)) => {
                Ok(CallToolResult::error(vec![ContentBlock::text(why)]).into())
            }
            Err(CallError::Unknown) => Err(ErrorData::invalid_params(
                "Unknown tool. tools/list gives the names.",
                None,
            )),
        }
    }
}
