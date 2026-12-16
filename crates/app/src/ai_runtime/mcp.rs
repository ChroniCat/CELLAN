//! Stdio JSON-RPC 2.0 MCP client (`StdioMcpTransport` + `McpManager`) and
//! [`ToolRuntime`] bridge adapter.
//!
//! Owned by Wave-2 worker `sandbox-mcp`.
//!
//! Design responsibilities:
//! - Spawns configured MCP server subprocesses over stdio with `CREATE_NO_WINDOW`
//!   (and Windows Job Object `KILL_ON_JOB_CLOSE` so no orphan servers survive exit).
//! - Performs MCP `initialize` / `notifications/initialized` handshake,
//!   `tools/list` discovery, and `tools/call` invocation with request ID
//!   correlation, timeout enforcement, and [`CancelToken`] interruption.
//! - Adapts discovered [`McpToolSpec`] descriptors into [`ToolRuntime`] entries
//!   registered in [`super::tools::ToolRouter`] under safe `mcp__<server>__<tool>`
//!   names, gating non-read-only calls through [`super::orchestrator::ToolOrchestrator`].

use std::sync::Arc;

use serde_json::Value as JsonValue;

use super::tools::ToolRouter;
use super::traits::{
    CancelToken, McpCallResult, McpServerConfig, McpToolBridge, McpToolSpec, McpTransport,
};

/// Stdio newline-delimited JSON-RPC 2.0 transport connected to one MCP server.
pub struct StdioMcpTransport {
    config: McpServerConfig,
}

impl StdioMcpTransport {
    #[must_use]
    pub fn new(config: McpServerConfig) -> Self {
        Self { config }
    }

    #[must_use]
    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }
}

impl McpTransport for StdioMcpTransport {
    fn server_name(&self) -> &str {
        &self.config.name
    }

    fn initialize(&self, _cancel: &CancelToken) -> Result<JsonValue, String> {
        Err("StdioMcpTransport::initialize scaffold stub".to_owned())
    }

    fn send_request(
        &self,
        _method: &str,
        _params: JsonValue,
        _cancel: &CancelToken,
    ) -> Result<JsonValue, String> {
        Err("StdioMcpTransport::send_request scaffold stub".to_owned())
    }

    fn send_notification(&self, _method: &str, _params: JsonValue) -> Result<(), String> {
        Err("StdioMcpTransport::send_notification scaffold stub".to_owned())
    }

    fn close(&self) {}
}

/// Manages configured MCP servers and exposes their tools via [`McpToolBridge`].
#[derive(Default)]
pub struct McpManager {
    configs: Vec<McpServerConfig>,
}

impl McpManager {
    #[must_use]
    pub fn new(configs: Vec<McpServerConfig>) -> Self {
        Self { configs }
    }

    #[must_use]
    pub fn server_configs(&self) -> &[McpServerConfig] {
        &self.configs
    }

    /// Discovers tools from all configured MCP servers and registers each as a
    /// [`super::traits::ToolRuntime`] inside `router`.
    pub fn register_into_router(
        self: &Arc<Self>,
        _router: &ToolRouter,
        _cancel: &CancelToken,
    ) -> Result<usize, String> {
        Ok(0)
    }
}

impl McpToolBridge for McpManager {
    fn list_tools(&self, _cancel: &CancelToken) -> Result<Vec<McpToolSpec>, String> {
        Ok(Vec::new())
    }

    fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        _arguments: JsonValue,
        _cancel: &CancelToken,
    ) -> Result<McpCallResult, String> {
        Err(format!(
            "McpManager::call_tool scaffold stub ({server_name}/{tool_name})"
        ))
    }

    fn close_all(&self) {}
}
