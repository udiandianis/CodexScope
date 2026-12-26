//! Structured billing metadata only. Never search prompt text or infer speed
//! from model family names, reasoning effort, latency, or current app settings.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TierSource {
    // Requested turn tier from Codex diagnostics, not a billing receipt.
    CodexTurn,
}

pub fn normalize_tier(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "default" | "standard_only" | "normal" => "standard".into(),
        "fast_mode" | "fast-mode" => "fast".into(),
        other if other.len() <= 64 => other.into(),
        _ => "unknown".into(),
    }
}

fn tier_at(value: &Value, pointer: &str) -> Option<String> {
    let text = value.pointer(pointer)?.as_str()?;
    if text.trim().is_empty() { return None; }
    Some(normalize_tier(text))
}

pub fn from_value(value: &Value) -> Option<String> {
    // Actual response/usage metadata wins over requested speed, including a
    // standard-speed fallback from a fast request. Keep priority distinct:
    // OpenAI Priority is Fast, whereas Anthropic Priority Tier is a contract.
    for pointer in [
        "/response/usage/speed", "/response/usage/service_tier",
        "/response/service_tier", "/response/serviceTier",
        "/response/usageMetadata/serviceTier", "/response/usageMetadata/service_tier",
        "/result/usage/speed", "/result/service_tier",
        "/actual_speed", "/actual_service_tier", "/actualServiceTier",
        "/usage/speed", "/usage/service_tier", "/usage/serviceTier",
        "/usageMetadata/serviceTier", "/usage_metadata/service_tier",
        "/info/last_token_usage/speed", "/info/last_token_usage/service_tier",
        "/info/last_token_usage/serviceTier", "/info/service_tier",
        "/info/serviceTier", "/info/speed", "/response_metadata/service_tier",
        "/service_tier", "/serviceTier", "/processing_tier", "/processingTier", "/speed",
        "/metadata/service_tier", "/metadata/serviceTier", "/metadata/speed",
        "/model_config/service_tier", "/model_config/speed", "/modelConfig/serviceTier",
        "/collaboration_mode/settings/service_tier",
        "/settings/service_tier", "/settings/speed", "/request/service_tier", "/request/speed",
    ] {
        if let Some(tier) = tier_at(value, pointer) { return Some(tier); }
    }
    for pointer in ["/fast_mode", "/fastMode", "/metadata/fast_mode"] {
        if let Some(fast) = value.pointer(pointer).and_then(Value::as_bool) {
            return Some(if fast { "fast" } else { "standard" }.into());
        }
    }
    None
}
