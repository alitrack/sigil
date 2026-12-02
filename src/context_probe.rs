//! Endpoint context-window probe (Phase 80).
//!
//! The compaction budget historically defaulted to an absolute 48k
//! tokens, which on a 262k-window endpoint spends only 18% of the
//! window (measured cost: +49% prompt tokens on qwen3.8-27b — see
//! CHANGELOG Phase 79). vLLM-style OpenAI-compatible servers report the
//! real window as `max_model_len` on the model entry in `/v1/models`,
//! so the budget can be derived instead of guessed: window ×
//! [`AUTO_COMPACT_SHARE`]. Gateways (gpt-load) strip that field, and
//! anything that fails to answer within the short timeout falls back to
//! the historical default — probing is best-effort by design.

use serde_json::Value;

/// Fraction of the probed window used as the compaction trigger budget.
/// 0.75 matches Hermes' floor for sub-512K windows (its default is 0.50
/// with a raise-only floor at 0.75; per-model overrides run 0.70–0.85;
/// Claude Code auto-compacts around 0.92). The remaining headroom covers
/// tool schemas, the completion itself, and estimation drift.
pub const AUTO_COMPACT_SHARE: f64 = 0.75;

/// Historical absolute default, used when the window cannot be probed.
pub const FALLBACK_CONTEXT_TOKENS: usize = 48_000;

/// Pull `max_model_len` for `model` out of an OpenAI-compatible
/// `/v1/models` JSON body. Returns `None` when the body is malformed,
/// the model is missing, or the field is absent (gateways strip it).
pub fn parse_max_model_len(body: &str, model: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(body).ok()?;
    let models = v.get("data")?.as_array()?;
    let entry = models
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(model))?;
    entry
        .get("max_model_len")
        .and_then(Value::as_u64)
        .filter(|w| *w > 0)
}

/// Derive the compaction budget from a probed window.
pub fn budget_from_window(window: u64) -> usize {
    ((window as f64 * AUTO_COMPACT_SHARE) as usize).max(1)
}

/// Best-effort probe of the endpoint's context window for `model`.
/// Short timeout; any transport or parse failure yields `None` and the
/// caller falls back to [`FALLBACK_CONTEXT_TOKENS`].
pub async fn probe_context_window(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
) -> Option<u64> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(url).timeout(std::time::Duration::from_secs(3));
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let body = req.send().await.ok()?.text().await.ok()?;
    parse_max_model_len(&body, model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vllm_models_body() {
        let body = r#"{"object":"list","data":[{"id":"qwen3.8-27b","object":"model",
            "owned_by":"vllm","max_model_len":262144},{"id":"other","object":"model"}]}"#;
        assert_eq!(parse_max_model_len(body, "qwen3.8-27b"), Some(262144));
        assert_eq!(parse_max_model_len(body, "other"), None);
        assert_eq!(parse_max_model_len(body, "missing"), None);
    }

    #[test]
    fn parse_gateway_body_without_window() {
        let body = r#"{"data":[{"id":"gpt-6","object":"model","owned_by":"gpt-load"}]}"#;
        assert_eq!(parse_max_model_len(body, "gpt-6"), None);
        assert_eq!(parse_max_model_len("not json", "x"), None);
        assert_eq!(parse_max_model_len("{\"data\":[]}", "x"), None);
        // Zero/negative-ish windows are rejected.
        assert_eq!(
            parse_max_model_len(r#"{"data":[{"id":"m","max_model_len":0}]}"#, "m"),
            None
        );
    }

    #[test]
    fn budget_uses_share() {
        assert_eq!(budget_from_window(262_144), 196_608); // 0.75 × 262k
        assert_eq!(budget_from_window(128_000), 96_000);
        assert_eq!(budget_from_window(1), 1);
    }
}
