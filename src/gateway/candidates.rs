use crate::gateway::capabilities::lookup_capabilities;
use crate::rewrite::json_string_value;

const EFFORT_SUFFIXES: [&str; 6] = ["-max", "-ultra", "-xhigh", "-high", "-medium", "-low"];
pub const FALLBACK_DEFAULT_MODEL: &str = "claude-3-5-sonnet";

const RECOGNIZED_MODEL_PREFIXES: &[&str] = &[
    "gpt-",
    "chatgpt-",
    "codex-",
    "claude-",
    "gemini-",
    "gemma-",
    "deepseek-",
    "kimi-",
    "moonshot-",
    "glm-",
    "qwen",
    "qwq-",
    "minimax-",
    "llama-",
    "meta-llama-",
    "mistral-",
    "mixtral-",
    "codestral-",
    "pixtral-",
    "grok-",
    "command-",
    "global.openai.",
    "global.anthropic.",
];

/// Returns `true` when `model` carries an explicit `provider/model` prefix
/// (for example `cx/gpt-5.6-luna-low`, `auto/pro-vision`, `nvidia/mistral-large-4-1t-a52b`).
pub fn has_explicit_provider_prefix(model: &str) -> bool {
    let trimmed = model.trim();
    let Some((provider, submodel)) = trimmed.split_once('/') else {
        return false;
    };
    let p = provider.trim();
    let m = submodel.trim();
    !p.is_empty()
        && !m.is_empty()
        && !p.chars().any(char::is_whitespace)
        && !m.chars().any(char::is_whitespace)
}

fn is_recognized_model_family(model: &str) -> bool {
    let clean = model.trim();
    if clean.is_empty() {
        return false;
    }
    if has_explicit_provider_prefix(clean) {
        return true;
    }
    if lookup_capabilities(clean).is_some() {
        return true;
    }
    for suffix in EFFORT_SUFFIXES {
        if let Some(base) = clean.strip_suffix(suffix) {
            if lookup_capabilities(base).is_some() {
                return true;
            }
        }
    }
    let lower = clean.to_ascii_lowercase();
    if matches!(lower.as_str(), "muse" | "codex" | "o1" | "o3" | "o4")
        || lower.starts_with("o1-")
        || lower.starts_with("o3-")
        || lower.starts_with("o4-")
    {
        return true;
    }
    RECOGNIZED_MODEL_PREFIXES
        .iter()
        .any(|pfx| lower.starts_with(pfx))
}

fn supports_effort_suffix_append(base_model: &str) -> bool {
    let clean = base_model.trim();
    is_recognized_model_family(clean) && !EFFORT_SUFFIXES.iter().any(|s| clean.ends_with(s))
}

pub fn normalize_model_id(requested: &str, default_model: &str) -> String {
    let req_trimmed = requested.trim();
    if is_recognized_model_family(req_trimmed) {
        return req_trimmed.to_string();
    }

    let trimmed_default = default_model.trim();
    let effective_default = if trimmed_default.is_empty() {
        FALLBACK_DEFAULT_MODEL
    } else {
        trimmed_default
    };

    if req_trimmed == effective_default {
        return req_trimmed.to_string();
    }

    for suffix in EFFORT_SUFFIXES {
        if let Some(base) = req_trimmed.strip_suffix(suffix) {
            if base == effective_default {
                return req_trimmed.to_string();
            }
            if supports_effort_suffix_append(effective_default) {
                return format!("{effective_default}{suffix}");
            }
            return effective_default.to_string();
        }
    }
    effective_default.to_string()
}

/// Pure candidate planning: extracts model from request body, preserves explicit
/// `provider/model` IDs, recognized model families, and configured combo/fallback IDs,
/// repairs unknown bare placeholders, and rotates configured fallback models.
pub fn plan_candidates(
    body: &[u8],
    fallbacks: &[String],
    rotation: usize,
    default_model: &str,
) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Ok(text) = std::str::from_utf8(body) {
        if let Some(model) = json_string_value(text, "model") {
            let req_trimmed = model.trim();
            let is_configured_combo =
                !req_trimmed.is_empty() && fallbacks.iter().any(|fb| fb.trim() == req_trimmed);
            let normalized = if is_configured_combo {
                req_trimmed.to_string()
            } else {
                normalize_model_id(req_trimmed, default_model)
            };
            candidates.push(normalized);
        }
    }
    if !fallbacks.is_empty() {
        let offset = rotation % fallbacks.len();
        for step in 0..fallbacks.len() {
            let fallback = fallbacks[(offset + step) % fallbacks.len()].trim();
            if !fallback.is_empty() && !candidates.iter().any(|v| v == fallback) {
                candidates.push(fallback.to_string());
            }
        }
    }
    if candidates.is_empty() {
        let fallback = if default_model.trim().is_empty() {
            FALLBACK_DEFAULT_MODEL
        } else {
            default_model.trim()
        };
        candidates.push(fallback.to_string());
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_candidate_planning() {
        let fallbacks = vec!["claude-3-5".to_string()];

        // Unknown bare placeholder repairs to configured default_model
        let unknown_list = plan_candidates(
            br#"{"model":"unknown-placeholder"}"#,
            &fallbacks,
            0,
            "default",
        );
        assert_eq!(unknown_list, vec!["default", "claude-3-5"]);

        // Recognized model families and provider/model IDs pass through verbatim
        let gpt4o_list = plan_candidates(br#"{"model":"gpt-4o"}"#, &fallbacks, 0, "default");
        assert_eq!(gpt4o_list, vec!["gpt-4o", "claude-3-5"]);

        let combo_fallbacks = vec!["model-medium-hight".to_string(), "model-gpt".to_string()];
        let luna_list = plan_candidates(
            br#"{"model":"cx/gpt-5.6-luna-low"}"#,
            &combo_fallbacks,
            0,
            "model-medium-hight",
        );
        assert_eq!(
            luna_list,
            vec!["cx/gpt-5.6-luna-low", "model-medium-hight", "model-gpt"]
        );

        // Configured combo names requested directly are preserved verbatim
        let combo_req = plan_candidates(
            br#"{"model":"model-gpt"}"#,
            &combo_fallbacks,
            0,
            "model-medium-hight",
        );
        assert_eq!(combo_req, vec!["model-gpt", "model-medium-hight"]);

        // Unknown bare effort string never appends '-low' onto a custom combo default_model
        let weird_effort_on_combo = plan_candidates(
            br#"{"model":"weird-low"}"#,
            &combo_fallbacks,
            0,
            "model-medium-hight",
        );
        assert_eq!(
            weird_effort_on_combo,
            vec!["model-medium-hight", "model-gpt"]
        );
    }
}
