//! Dual-protocol streaming HTTP/SSE [`ModelProvider`] (`Responses` API +
//! `ChatCompletions` API + remote/local compaction).
//!
//! Owned by Wave-2 worker `provider-net`.
//!
//! Implementation requirements:
//! - Reuses CELLAN's Windows WinHTTP async keep-alive session pool, direct/proxy
//!   route caching, private-LAN DNS pinning, and strict no-secret-in-logs rules.
//! - Supports `WireApi::Responses` (`/responses` SSE event decoding,
//!   `previous_response_id`, encrypted reasoning preservation, `prompt_cache_key`,
//!   and `/responses/compact`).
//! - Supports `WireApi::ChatCompletions` (`/chat/completions` SSE streaming,
//!   native tool call assembly, `<think>`/`<tool_call>` fallback for text-only
//!   gateways, DeepSeek thinking quirk handling, and unframed terminal grace).
//! - Honors [`CancelToken`] instantaneously by closing the active HTTP handle.

use super::protocol::{ModelProviderConfig, WireApi};
use super::traits::{
    CancelToken, CompactionRequest, CompactionResponse, ModelProvider, ProviderEvent,
    ProviderRequest,
};

/// Parsed and validated endpoint metadata for a provider request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEndpoint {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub request_path: String,
    pub compact_path: Option<String>,
    pub pin_private_dns: bool,
    pub wire_api: WireApi,
}

/// Validates and resolves `base_url` into a concrete [`ProviderEndpoint`] for
/// the selected [`WireApi`].
pub fn parse_provider_endpoint(
    base_url: &str,
    _wire_api: WireApi,
) -> Result<ProviderEndpoint, String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err("接口地址不能为空".to_owned());
    }
    Err("provider::parse_provider_endpoint scaffold stub".to_owned())
}

/// Production HTTP/SSE model provider implementing both `Responses` and
/// `ChatCompletions` wire APIs over WinHTTP (Windows) / std TLS-free loopback.
#[derive(Clone, Debug, Default)]
pub struct HttpModelProvider;

impl HttpModelProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl ModelProvider for HttpModelProvider {
    fn stream_round(
        &self,
        _req: ProviderRequest,
        _cancel: CancelToken,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), String> {
        let err = "HttpModelProvider::stream_round scaffold stub".to_owned();
        on_event(ProviderEvent::Failed(err.clone()));
        Err(err)
    }

    fn supports_remote_compaction(&self, config: &ModelProviderConfig) -> bool {
        matches!(config.wire_api, WireApi::Responses)
    }

    fn compact(
        &self,
        _req: CompactionRequest,
        _cancel: CancelToken,
    ) -> Result<CompactionResponse, String> {
        Err("HttpModelProvider::compact scaffold stub".to_owned())
    }
}
