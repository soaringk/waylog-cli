pub mod antigravity;
pub mod base;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod cursor_cli;
pub mod dsh;
pub mod gemini;
pub mod grok;
mod jsonl;
pub mod opencode;
pub mod pi;
pub mod qoder;
pub mod qoderwork;
mod sqlite;
pub mod workbuddy;

use crate::error::{Result, WaylogError};
use std::sync::Arc;

/// Controls optional filtering applied during provider session discovery.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiscoveryOptions {
    pub include_subagents: bool,
    pub include_auto_reviews: bool,
}

/// Get a provider by name with default discovery options.
pub fn get_provider(name: &str) -> Result<Arc<dyn base::Provider>> {
    get_provider_with_options(name, DiscoveryOptions::default())
}

/// Get a provider by name with explicit discovery filter preferences.
pub fn get_provider_with_options(
    name: &str,
    options: DiscoveryOptions,
) -> Result<Arc<dyn base::Provider>> {
    match name.to_lowercase().as_str() {
        "antigravity" | "antigravity-cli" => Ok(Arc::new(
            antigravity::AntigravityProvider::new()
                .with_include_subagents(options.include_subagents),
        )),
        "antigravity-2" | "antigravity-2.0" => Ok(Arc::new(
            antigravity::AntigravityProvider::for_surface("antigravity-2", "antigravity")
                .with_include_subagents(options.include_subagents),
        )),
        "antigravity-ide" => Ok(Arc::new(
            antigravity::AntigravityProvider::for_surface("antigravity-ide", "antigravity-ide")
                .with_include_subagents(options.include_subagents),
        )),
        "cursor" => Ok(Arc::new(
            cursor::CursorProvider::new().with_include_subagents(options.include_subagents),
        )),
        "cursor-cli" | "cursor_cli" => Ok(Arc::new(
            cursor_cli::CursorCliProvider::new().with_include_subagents(options.include_subagents),
        )),
        "dsh" | "deepseek-harness" => Ok(Arc::new(
            dsh::DshProvider::new().with_include_subagents(options.include_subagents),
        )),
        "grok" | "grok-build" => Ok(Arc::new(
            grok::GrokProvider::new().with_include_subagents(options.include_subagents),
        )),
        "codex" => Ok(Arc::new(
            codex::CodexProvider::new()
                .with_include_subagents(options.include_subagents)
                .with_include_auto_reviews(options.include_auto_reviews),
        )),
        "claude" | "claude-code" => Ok(Arc::new(claude::ClaudeProvider::new())),
        "gemini" => Ok(Arc::new(
            gemini::GeminiProvider::new().with_include_subagents(options.include_subagents),
        )),
        "opencode" => Ok(Arc::new(
            opencode::OpenCodeProvider::new().with_include_subagents(options.include_subagents),
        )),
        "pi" => Ok(Arc::new(pi::PiProvider::new())),
        "qoder" => Ok(Arc::new(qoder::QoderProvider::new())),
        "qoderwork" => Ok(Arc::new(qoderwork::QoderWorkProvider::new())),
        "workbuddy" => Ok(Arc::new(workbuddy::WorkBuddyProvider::new())),
        _ => Err(WaylogError::ProviderNotFound(name.to_string())),
    }
}

/// Get a list of supported provider names
pub fn list_providers() -> Vec<&'static str> {
    vec![
        "antigravity",
        "antigravity-2",
        "antigravity-ide",
        "cursor",
        "cursor-cli",
        "dsh",
        "grok",
        "claude",
        "gemini",
        "codex",
        "opencode",
        "pi",
        "qoder",
        "qoderwork",
        "workbuddy",
    ]
}
