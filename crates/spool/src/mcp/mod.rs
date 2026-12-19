//! Streamable HTTP MCP server entry point for `spool` (mounted at `/mcp`).

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::schemars::JsonSchema;
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Caller;
use crate::config::Config;
use crate::store::{Etag, Precondition, Store, StoreError};

/// Build the Streamable HTTP MCP service to mount at `/mcp` inside the
/// authenticated axum router.
pub fn service(
    store: Store,
    config: &Config,
) -> StreamableHttpService<SpoolMcp, LocalSessionManager> {
    let mcp_handler = SpoolMcp::new(store);
    let server_config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(config.allowed_hosts.clone())
        .with_max_request_body_bytes(config.max_body_bytes);

    StreamableHttpService::new(
        move || Ok(mcp_handler.clone()),
        Arc::new(LocalSessionManager::default()),
        server_config,
    )
}

/// MCP server handler exposing `spool` store operations as tools.
#[derive(Clone)]
pub struct SpoolMcp {
    store: Store,
    tool_router: ToolRouter<Self>,
}

impl SpoolMcp {
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self {
            store,
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
struct ListParams {
    /// Key prefix to filter by (empty string lists all readable keys).
    #[serde(default)]
    prefix: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
struct ReadParams {
    /// Full key of the document to read.
    key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
struct WriteParams {
    /// Full key of the document to write.
    key: String,
    /// Full UTF-8 content to store.
    content: String,
    /// Optional ETag hex string (from `read`) or `"*"` (require key to exist)
    /// for optimistic concurrency control.
    #[serde(default)]
    if_match: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
struct CreateParams {
    /// Full key of the new document (must not already exist).
    key: String,
    /// Full UTF-8 content to store.
    content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
struct StrReplaceParams {
    /// Full key of the document to edit.
    key: String,
    /// Exact substring to replace (must occur exactly once in the document).
    old: String,
    /// Replacement substring.
    new: String,
    /// Optional ETag hex string (from `read`) to guard against concurrent writes.
    #[serde(default)]
    if_match: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
struct AppendLogParams {
    /// Directory prefix under which `<ULID>.md` will be created.
    prefix: String,
    /// UTF-8 content of the new log entry.
    content: String,
}

#[derive(Debug, Serialize)]
struct ReadOutput {
    key: String,
    etag: Etag,
    content: String,
}

#[derive(Debug, Serialize)]
struct EtagOutput {
    etag: Etag,
}

#[derive(Debug, Serialize)]
struct AppendLogOutput {
    key: String,
    etag: Etag,
}

#[tool_router]
impl SpoolMcp {
    #[tool(
        name = "list",
        description = "List documents under an optional key prefix, returning JSON [{key, etag, updated_at, frontmatter}] filtered to keys readable by your token."
    )]
    async fn list(
        &self,
        Parameters(params): Parameters<ListParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = extract_caller(&ctx)?;
        match self.store.list(&params.prefix) {
            Ok(entries) => {
                let entries: Vec<_> = entries
                    .into_iter()
                    .filter(|e| caller.can_read(&e.key))
                    .collect();
                Ok(json_success(&entries))
            }
            Err(err) => Ok(map_store_tool_error(err, false)),
        }
    }

    #[tool(
        name = "read",
        description = "Read a document by key, returning JSON {key, etag, content}. Pass the returned etag as if_match in subsequent write or str_replace calls to avoid overwriting concurrent changes."
    )]
    async fn read(
        &self,
        Parameters(params): Parameters<ReadParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = extract_caller(&ctx)?;
        if !caller.can_read(&params.key) {
            return Ok(tool_error(format!(
                "permission denied: token '{}' cannot read key '{}'",
                caller.name, params.key
            )));
        }

        match self.store.get(&params.key).await {
            Ok(Some((bytes, etag))) => {
                let content = String::from_utf8_lossy(&bytes).into_owned();
                Ok(json_success(&ReadOutput {
                    key: params.key,
                    etag,
                    content,
                }))
            }
            Ok(None) => Ok(tool_error(format!("not found: '{}'", params.key))),
            Err(err) => Ok(map_store_tool_error(err, true)),
        }
    }

    #[tool(
        name = "write",
        description = "Write full content to a key, returning JSON {etag}. Pass if_match (an etag hex string from read, or '*' to require the key to already exist) for safe optimistic concurrency. On conflict, the error includes the current etag and content so you can merge and retry in the same turn."
    )]
    async fn write(
        &self,
        Parameters(params): Parameters<WriteParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = extract_caller(&ctx)?;
        if !caller.can_write(&params.key) {
            return Ok(tool_error(format!(
                "permission denied: token '{}' cannot write key '{}'",
                caller.name, params.key
            )));
        }

        let precondition = match params.if_match.as_deref().map(str::trim) {
            None => Precondition::None,
            Some("*") => Precondition::if_match_any(),
            Some(raw) => match Etag::parse_quoted(raw) {
                Ok(etag) => Precondition::if_match(etag),
                Err(err) => return Ok(tool_error(format!("invalid if_match: {err}"))),
            },
        };

        match self
            .store
            .put(&params.key, params.content.as_bytes(), precondition)
            .await
        {
            Ok(etag) => Ok(json_success(&EtagOutput { etag })),
            Err(err) => Ok(map_store_tool_error(err, caller.can_read(&params.key))),
        }
    }

    #[tool(
        name = "create",
        description = "Create a new document only if the key does not already exist (If-None-Match: *), returning JSON {etag}. If the key already exists, returns a conflict error with the current etag and content so you can inspect or merge."
    )]
    async fn create(
        &self,
        Parameters(params): Parameters<CreateParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = extract_caller(&ctx)?;
        if !caller.can_write(&params.key) {
            return Ok(tool_error(format!(
                "permission denied: token '{}' cannot write key '{}'",
                caller.name, params.key
            )));
        }

        match self
            .store
            .create(&params.key, params.content.as_bytes())
            .await
        {
            Ok(etag) => Ok(json_success(&EtagOutput { etag })),
            Err(err) => Ok(map_store_tool_error(err, caller.can_read(&params.key))),
        }
    }

    #[tool(
        name = "str_replace",
        description = "Replace a unique substring `old` with `new` in an existing document, returning JSON {etag}. Succeeds only when `old` occurs exactly once. Pass if_match (etag from read) to prevent lost updates. On 0/many matches or ETag mismatch, the error includes the current etag and content so you can retry immediately."
    )]
    async fn str_replace(
        &self,
        Parameters(params): Parameters<StrReplaceParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = extract_caller(&ctx)?;
        if !caller.can_write(&params.key) {
            return Ok(tool_error(format!(
                "permission denied: token '{}' cannot write key '{}'",
                caller.name, params.key
            )));
        }

        let if_match = match params.if_match.as_deref() {
            None => None,
            Some(raw) => match Etag::parse_quoted(raw) {
                Ok(etag) => Some(etag),
                Err(err) => return Ok(tool_error(format!("invalid if_match: {err}"))),
            },
        };

        match self
            .store
            .str_replace(&params.key, &params.old, &params.new, if_match)
            .await
        {
            Ok(etag) => Ok(json_success(&EtagOutput { etag })),
            Err(err) => Ok(map_store_tool_error(err, caller.can_read(&params.key))),
        }
    }

    #[tool(
        name = "append_log",
        description = "Create a new immutable log entry at <prefix>/<ULID>.md without modifying existing documents, returning JSON {key, etag}."
    )]
    async fn append_log(
        &self,
        Parameters(params): Parameters<AppendLogParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = extract_caller(&ctx)?;
        let dir = params.prefix.strip_suffix('/').unwrap_or(&params.prefix);
        let perm_target = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        if !caller.can_write(&perm_target) {
            return Ok(tool_error(format!(
                "permission denied: token '{}' cannot write under prefix '{}'",
                caller.name, params.prefix
            )));
        }

        match self.store.append_log(dir, params.content.as_bytes()).await {
            Ok((key, etag)) => Ok(json_success(&AppendLogOutput { key, etag })),
            Err(err) => Ok(map_store_tool_error(err, caller.can_read(&perm_target))),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SpoolMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

fn extract_caller(ctx: &RequestContext<RoleServer>) -> Result<Caller, ErrorData> {
    let parts = ctx
        .extensions
        .get::<http::request::Parts>()
        .ok_or_else(|| {
            ErrorData::internal_error("missing HTTP request parts in MCP context", None)
        })?;
    parts.extensions.get::<Caller>().cloned().ok_or_else(|| {
        ErrorData::internal_error("missing authenticated Caller in request extensions", None)
    })
}

fn json_success<T: Serialize>(value: &T) -> CallToolResult {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn tool_error(msg: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(msg.into())])
}

fn map_store_tool_error(err: StoreError, can_read: bool) -> CallToolResult {
    match err {
        StoreError::Precondition {
            current: Some((bytes, etag)),
        } if can_read => {
            let content = String::from_utf8_lossy(&bytes).into_owned();
            let payload = json!({
                "error": "conflict: precondition failed; inspect current etag and content, merge your changes, and retry with if_match",
                "etag": etag,
                "content": content,
            });
            tool_error(payload.to_string())
        }
        StoreError::Precondition { current: None } if can_read => {
            let payload = json!({
                "error": "conflict: precondition failed (key does not currently exist)",
                "etag": null,
                "content": null,
            });
            tool_error(payload.to_string())
        }
        StoreError::Precondition { .. } => {
            let payload = json!({
                "error": "conflict: precondition failed",
            });
            tool_error(payload.to_string())
        }
        StoreError::Match {
            count,
            current: (bytes, etag),
        } if can_read => {
            let content = String::from_utf8_lossy(&bytes).into_owned();
            let payload = json!({
                "error": format!("conflict: expected exactly 1 match for str_replace, found {count}; inspect current etag and content and retry"),
                "count": count,
                "etag": etag,
                "content": content,
            });
            tool_error(payload.to_string())
        }
        StoreError::Match { .. } => {
            let payload = json!({
                "error": "conflict: str_replace match failed",
            });
            tool_error(payload.to_string())
        }
        StoreError::Frontmatter(msg) => tool_error(format!("invalid frontmatter: {msg}")),
        StoreError::InvalidKey(msg) => tool_error(format!("invalid key: {msg}")),
        StoreError::KeyConflict(msg) => tool_error(format!("key conflict: {msg}")),
        StoreError::InvalidEtag(msg) => tool_error(format!("invalid etag: {msg}")),
        StoreError::NotFound(msg) => tool_error(format!("not found: {msg}")),
        other => tool_error(other.to_string()),
    }
}
