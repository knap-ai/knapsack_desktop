use crate::diagnostics::{self, Kind, Outcome, Phase, Span, Trace};
use actix_web::web::{Bytes, Json};
use actix_web::Error;
use flume::Receiver;
use futures::stream::Stream;

use std::pin::Pin;
use std::sync::RwLock as StdRwLock;
use std::sync::{
  atomic::{AtomicBool, Ordering},
  Arc,
};
use std::task::{Context, Poll};
use tokio::sync::Mutex;

use crate::db::models::document::Document;
use crate::db::models::message::Message;
use crate::db::models::token_usage::TokenUsage;
use crate::llm::cost::{calculate_cost, classify_task_complexity, estimate_tokens, get_pricing};
use crate::llm::groq::llm::GroqLlm;
use crate::llm::llama_binding::process::{start, InferenceThreadRequest};
use crate::llm::llama_binding::stop_handler::StopHandler;
use crate::llm::prompt::{
  build_system_message, build_user_message, parse_messages, AdditionalDocument,
};
use crate::llm::types::{
  ChatCompletionArgs, ChatCompletionLlm, LLMError, Message as LlmMessage, MessageSender,
};
use crate::server::actix::InferenceThreads;
use anyhow::Result;

use serde::{Deserialize, Serialize};

/// Token usage info extracted from an API response.
struct CompletionUsage {
  input_tokens: i64,
  output_tokens: i64,
}

/// Resolved LLM provider info for meeting notes completion.
struct ResolvedProvider {
  name: String, // "openai", "anthropic", "gemini", "groq", "openrouter", "trustedrouter", "knapsack"
  api_key: String,
  model: String,
  base_url: String,   // e.g. "https://api.openai.com/v1"
  is_anthropic: bool, // Anthropic uses a different API format
}

fn ensure_supported_openai_model(model: &str) -> Result<(), LLMError> {
  if crate::clawd::service::is_unsupported_desktop_openai_model(model) {
    return Err(LLMError::ProviderNotConfigured(
      "Your saved GPT-6.1 selection is not supported by this desktop route. Choose a supported OpenAI model before sending private content."
        .into(),
    ));
  }
  Ok(())
}

fn openai_compatible_client(
  provider_name: &str,
  base_url: &str,
) -> Result<reqwest::Client, reqwest::Error> {
  let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
    .connect_timeout(std::time::Duration::from_secs(10))
    .timeout(std::time::Duration::from_secs(60));
  if provider_name == "trustedrouter" || base_url.contains("trustedrouter.com") {
    // TrustedRouter has been intermittently failing ALPN negotiation on some
    // macOS builds with reqwest's default transport. Force HTTP/1.1 there.
    builder = builder.http1_only();
  }
  builder.build()
}

/// Try to resolve the best available LLM provider from env vars.
/// Priority: active_provider setting → OpenAI → Anthropic → Gemini → Groq → TrustedRouter → OpenRouter → Knapsack
// Background completions do not share Scout's gateway route. In on-device
// mode, resolve the same local model before reading provider credentials.
fn on_device_completion_provider(route: &str) -> Result<ResolvedProvider, LLMError> {
  let model = route.strip_prefix("ollama/").filter(|model| {
    !model.is_empty() && !model.chars().any(char::is_whitespace) &&
      !model.split([':', '/', '-']).any(|part| part.eq_ignore_ascii_case("cloud"))
  }).ok_or_else(|| LLMError::ProviderNotConfigured(
    "Select a local Ollama model in Privacy settings and retry.".into(),
  ))?;
  Ok(ResolvedProvider {
    name: "ollama".into(),
    api_key: "ollama-local".into(),
    model: model.into(),
    base_url: "http://127.0.0.1:11434/v1".into(),
    is_anthropic: false,
  })
}

fn resolve_provider() -> Result<ResolvedProvider, LLMError> {
  if crate::privacy_mode::is_local_only() {
    return on_device_completion_provider(&crate::clawd::gateway_client::resolve_default_model());
  }
  let active = std::env::var("KNAPSACK_ACTIVE_PROVIDER").unwrap_or_default();
  let openai_key = std::env::var("OPENAI_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let anthropic_key = std::env::var("ANTHROPIC_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let gemini_key = std::env::var("GEMINI_API_KEY")
    .or_else(|_| std::env::var("GOOGLE_API_KEY"))
    .ok()
    .filter(|k| !k.trim().is_empty());
  let groq_key = std::env::var("GROQ_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let openrouter_key = std::env::var("OPENROUTER_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let trustedrouter_key = std::env::var("TRUSTEDROUTER_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let ollama_key = std::env::var("OLLAMA_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let knapsack_email = std::env::var("KNAPSACK_USER_EMAIL")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let openai_model =
    std::env::var("KNAPSACK_OPENAI_MODEL").unwrap_or_else(|_| "gpt-5.6-terra".to_string());
  let anthropic_model =
    std::env::var("KNAPSACK_ANTHROPIC_MODEL").unwrap_or_else(|_| "claude-opus-5-5".to_string());
  let gemini_model =
    std::env::var("KNAPSACK_GEMINI_MODEL").unwrap_or_else(|_| "gemini-3.8-flash".to_string());

  // The persisted selection remains action-required even when its credential
  // is missing. Never use credential availability to silently change routes.
  if active == "openai" {
    ensure_supported_openai_model(&openai_model)?;
  }

  // Try the user's active provider first
  match active.as_str() {
    "openai" if openai_key.is_some() => {
      return Ok(ResolvedProvider {
        name: "openai".into(),
        api_key: openai_key.unwrap(),
        model: openai_model,
        base_url: "https://api.openai.com/v1".into(),
        is_anthropic: false,
      })
    }
    "anthropic" if anthropic_key.is_some() => {
      return Ok(ResolvedProvider {
        name: "anthropic".into(),
        api_key: anthropic_key.unwrap(),
        model: anthropic_model,
        base_url: "https://api.anthropic.com/v1".into(),
        is_anthropic: true,
      })
    }
    "gemini" if gemini_key.is_some() => {
      return Ok(ResolvedProvider {
        name: "gemini".into(),
        api_key: gemini_key.unwrap(),
        model: gemini_model,
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
        is_anthropic: false,
      })
    }
    "groq" if groq_key.is_some() => {
      let groq_model =
        std::env::var("KNAPSACK_GROQ_MODEL").unwrap_or_else(|_| "openai/gpt-oss-120b".to_string());
      return Ok(ResolvedProvider {
        name: "groq".into(),
        api_key: groq_key.unwrap(),
        model: groq_model,
        base_url: "https://api.groq.com/openai/v1".into(),
        is_anthropic: false,
      });
    }
    "openrouter" if openrouter_key.is_some() => {
      let openrouter_model = std::env::var("KNAPSACK_OPENROUTER_MODEL")
        .unwrap_or_else(|_| "qwen/qwen3.8-27b:free".to_string());
      let key = openrouter_key.unwrap();
      log::debug!(
        "[resolve_provider] openrouter selected: key_len={} model={} key_starts={} key_ends={}",
        key.len(),
        openrouter_model,
        if key.len() > 4 { &key[..4] } else { &key },
        if key.len() > 4 {
          &key[key.len() - 4..]
        } else {
          &key
        }
      );
      return Ok(ResolvedProvider {
        name: "openrouter".into(),
        api_key: key,
        model: openrouter_model,
        base_url: "https://openrouter.ai/api/v1".into(),
        is_anthropic: false,
      });
    }
    "trustedrouter" if trustedrouter_key.is_some() => {
      let trustedrouter_model = std::env::var("KNAPSACK_TRUSTEDROUTER_MODEL")
        .unwrap_or_else(|_| "trustedrouter/auto".to_string());
      let key = trustedrouter_key.unwrap();
      return Ok(ResolvedProvider {
        name: "trustedrouter".into(),
        api_key: key,
        model: trustedrouter_model,
        base_url: "https://api.trustedrouter.com/v1".into(),
        is_anthropic: false,
      });
    }
    "knapsack" => {
      if let Some(email) = &knapsack_email {
        let model = std::env::var("KNAPSACK_KNAPSACK_MODEL").unwrap_or_else(|_| "auto".to_string());
        let model = {
          let model = model.trim();
          if let Some((provider, bare)) = model.split_once('/') {
            if provider.eq_ignore_ascii_case("knapsack") {
              bare.to_string()
            } else {
              model.to_string()
            }
          } else {
            model.to_string()
          }
        };
        return Ok(ResolvedProvider {
          name: "knapsack".into(),
          api_key: email.to_string(),
          model: if model.is_empty() {
            "auto".to_string()
          } else {
            model
          },
          base_url: option_env!("VITE_KN_API_SERVER")
            .unwrap_or("https://api.knapsack.ai")
            .into(),
          is_anthropic: false,
        });
      }
    }
    "ollama" if ollama_key.is_some() => {
      let ollama_base =
        std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
      let ollama_model =
        std::env::var("KNAPSACK_OLLAMA_MODEL").unwrap_or_else(|_| "llama3.1".to_string());
      return Ok(ResolvedProvider {
        name: "ollama".into(),
        // Local Ollama accepts the marker; Ollama Cloud needs the saved bearer key.
        api_key: ollama_key.unwrap_or_else(|| "ollama-local".to_string()),
        model: ollama_model,
        base_url: format!("{}/v1", ollama_base),
        is_anthropic: false,
      });
    }
    _ => {} // Fall through to priority-based resolution
  }

  // Fallback: try providers in order of preference.
  // When KNAPSACK_DISABLE_PAID_FALLBACK is enabled (default), skip paid providers
  // if the user's active provider selection is a free/cheap one.
  let disable_paid = std::env::var("KNAPSACK_DISABLE_PAID_FALLBACK")
    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    .unwrap_or(true);
  let active_is_free = matches!(
    active.as_str(),
    "groq" | "gemini" | "ollama" | "openrouter" | "trustedrouter" | "knapsack"
  );

  if !disable_paid || !active_is_free {
    if let Some(key) = openai_key {
      if ensure_supported_openai_model(&openai_model).is_ok() {
        log::warn!(
          "[resolve_provider] Active provider '{}' unavailable, falling back to openai",
          active
        );
        return Ok(ResolvedProvider {
          name: "openai".into(),
          api_key: key,
          model: openai_model,
          base_url: "https://api.openai.com/v1".into(),
          is_anthropic: false,
        });
      }
      log::warn!(
        "[resolve_provider] Skipping unsupported saved OpenAI model '{}' as a fallback",
        openai_model
      );
    }
  } else if openai_key.is_some() {
    log::info!(
      "[resolve_provider] Skipping OpenAI fallback (paid fallback disabled, active={})",
      active
    );
  }
  if !disable_paid || !active_is_free {
    if let Some(key) = anthropic_key {
      log::warn!(
        "[resolve_provider] Active provider '{}' unavailable, falling back to anthropic",
        active
      );
      return Ok(ResolvedProvider {
        name: "anthropic".into(),
        api_key: key,
        model: anthropic_model,
        base_url: "https://api.anthropic.com/v1".into(),
        is_anthropic: true,
      });
    }
  } else if anthropic_key.is_some() {
    log::info!(
      "[resolve_provider] Skipping Anthropic fallback (paid fallback disabled, active={})",
      active
    );
  }
  if let Some(key) = gemini_key {
    return Ok(ResolvedProvider {
      name: "gemini".into(),
      api_key: key,
      model: gemini_model,
      base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
      is_anthropic: false,
    });
  }
  if let Some(key) = groq_key {
    return Ok(ResolvedProvider {
      name: "groq".into(),
      api_key: key,
      model: "openai/gpt-oss-120b".into(),
      base_url: "https://api.groq.com/openai/v1".into(),
      is_anthropic: false,
    });
  }
  if let Some(email) = &knapsack_email {
    let model = std::env::var("KNAPSACK_KNAPSACK_MODEL").unwrap_or_else(|_| "auto".to_string());
    let model = {
      let model = model.trim();
      if let Some((provider, bare)) = model.split_once('/') {
        if provider.eq_ignore_ascii_case("knapsack") {
          bare.to_string()
        } else {
          model.to_string()
        }
      } else {
        model.to_string()
      }
    };
    return Ok(ResolvedProvider {
      name: "knapsack".into(),
      api_key: email.to_string(),
      model: if model.is_empty() {
        "auto".to_string()
      } else {
        model
      },
      base_url: option_env!("VITE_KN_API_SERVER")
        .unwrap_or("https://api.knapsack.ai")
        .into(),
      is_anthropic: false,
    });
  }
  if let Some(key) = trustedrouter_key {
    let trustedrouter_model = std::env::var("KNAPSACK_TRUSTEDROUTER_MODEL")
      .unwrap_or_else(|_| "trustedrouter/auto".to_string());
    return Ok(ResolvedProvider {
      name: "trustedrouter".into(),
      api_key: key,
      model: trustedrouter_model,
      base_url: "https://api.trustedrouter.com/v1".into(),
      is_anthropic: false,
    });
  }
  if let Some(key) = openrouter_key {
    let openrouter_model = std::env::var("KNAPSACK_OPENROUTER_MODEL")
      .unwrap_or_else(|_| "qwen/qwen3.8-27b:free".to_string());
    log::debug!(
      "[resolve_provider] openrouter fallback: key_len={} model={} key_starts={} key_ends={}",
      key.len(),
      openrouter_model,
      if key.len() > 4 { &key[..4] } else { &key },
      if key.len() > 4 {
        &key[key.len() - 4..]
      } else {
        &key
      }
    );
    return Ok(ResolvedProvider {
      name: "openrouter".into(),
      api_key: key,
      model: openrouter_model,
      base_url: "https://openrouter.ai/api/v1".into(),
      is_anthropic: false,
    });
  }

  Err(LLMError::ProviderNotConfigured(
    "Choose a model provider in Settings: sign in to Knapsack or add a provider API key, then retry.".into(),
  ))
}

/// When smart model routing is enabled, downgrade to a cheaper model for simple tasks.
/// If OpenRouter is configured with a free model, simple tasks are routed there entirely
/// (cross-provider routing). Otherwise falls back to cheapest model within the same provider.
fn apply_model_routing(provider: &mut ResolvedProvider, prompt: &str) {
  let enabled = std::env::var("KNAPSACK_MODEL_ROUTING_ENABLED")
    .map(|v| v == "true" || v == "1")
    .unwrap_or(false);

  if !enabled {
    return;
  }

  let complexity = classify_task_complexity(prompt);
  log::info!(
    "[routing] Task classified as '{}' for provider '{}'",
    complexity,
    provider.name
  );

  if complexity == "haiku" {
    // Cross-provider routing: if OpenRouter is available and the current provider
    // is a paid one, route simple tasks to OpenRouter's free model instead.
    if provider.name != "openrouter"
      && provider.name != "ollama"
      && provider.name != "groq"
      && provider.name != "knapsack"
    {
      let openrouter_key = std::env::var("OPENROUTER_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
      let openrouter_model = std::env::var("KNAPSACK_OPENROUTER_MODEL").unwrap_or_default();
      if let Some(or_key) = openrouter_key {
        // Only cross-route if the configured OpenRouter model is a free one
        if openrouter_model.contains(":free") || openrouter_model.is_empty() {
          let model = if openrouter_model.is_empty() {
            "qwen/qwen3.8-27b:free".to_string()
          } else {
            openrouter_model
          };
          log::info!(
            "[routing] Cross-provider routing: {} ({}) -> openrouter ({}) for simple task",
            provider.name,
            provider.model,
            model
          );
          provider.name = "openrouter".into();
          provider.api_key = or_key;
          provider.model = model;
          provider.base_url = "https://openrouter.ai/api/v1".into();
          provider.is_anthropic = false;
          return;
        }
      }
    }

    // Fallback: downgrade to cheapest model within each provider
    let (new_model, label) = match provider.name.as_str() {
      "openai" => ("gpt-5.6-luna".to_string(), "Luna"),
      "anthropic" => ("claude-haiku-4-5".to_string(), "Haiku"),
      "gemini" => ("gemini-3.5-flash-lite".to_string(), "Flash-Lite"),
      "groq" => (provider.model.clone(), "Groq"), // already cheap
      "knapsack" => (provider.model.clone(), "Knapsack"),
      "trustedrouter" => (provider.model.clone(), "TrustedRouter"),
      "openrouter" => (provider.model.clone(), "OpenRouter"), // user chose this
      "ollama" => (provider.model.clone(), "Ollama"),         // local, no cost
      _ => (provider.model.clone(), "unchanged"),
    };

    if new_model != provider.model {
      log::info!(
        "[routing] Downgrading from {} to {} ({}) for simple task",
        provider.model,
        new_model,
        label
      );
      provider.model = new_model;
    }
  }
  // "sonnet" complexity: keep the user's chosen model as-is
}

/// Extract token usage from an OpenAI-compatible JSON response.
fn extract_openai_usage(json: &serde_json::Value) -> CompletionUsage {
  let input_tokens = json["usage"]["prompt_tokens"].as_i64().unwrap_or(0);
  let output_tokens = json["usage"]["completion_tokens"].as_i64().unwrap_or(0);
  CompletionUsage {
    input_tokens,
    output_tokens,
  }
}

/// Extract token usage from an Anthropic JSON response.
fn extract_anthropic_usage(json: &serde_json::Value) -> CompletionUsage {
  let input_tokens = json["usage"]["input_tokens"].as_i64().unwrap_or(0);
  let output_tokens = json["usage"]["output_tokens"].as_i64().unwrap_or(0);
  CompletionUsage {
    input_tokens,
    output_tokens,
  }
}

/// Record token usage to the database (best-effort, never fails the request).
fn record_usage(provider: &str, model: &str, usage: &CompletionUsage, request_type: &str) {
  let pricing = get_pricing(provider, model);
  let cost = calculate_cost(usage.input_tokens, usage.output_tokens, &pricing);

  let mut record = TokenUsage::new(
    provider.to_string(),
    model.to_string(),
    usage.input_tokens,
    usage.output_tokens,
    cost,
    request_type.to_string(),
  );

  if let Err(e) = record.create() {
    log::warn!("[cost] Failed to record token usage: {:?}", e);
  } else {
    log::info!(
      "[cost] Recorded: provider={}, model={}, in={}, out={}, cost=${:.6}",
      provider,
      model,
      usage.input_tokens,
      usage.output_tokens,
      cost
    );
  }
}

/// Check if an HTTP status code is retryable (rate limit, server error, gateway issues).
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
  status == reqwest::StatusCode::TOO_MANY_REQUESTS
    || status == reqwest::StatusCode::INTERNAL_SERVER_ERROR
    || status == reqwest::StatusCode::BAD_GATEWAY
    || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
    || status == reqwest::StatusCode::GATEWAY_TIMEOUT
}

/// Parse the wait time from a 429 response body.
/// Providers embed text like "Please try again in 4.183s" or "retry in 60 seconds".
/// Falls back to exponential backoff when the body doesn't contain a clear value.
fn parse_retry_after(text: &str, attempt: u32) -> f64 {
  let patterns = ["try again in ", "retry in ", "wait "];
  for pattern in patterns {
    if let Some(idx) = text.find(pattern) {
      let rest = &text[idx + pattern.len()..];
      let num_str: String = rest
        .chars()
        .take_while(|c| c.is_numeric() || *c == '.')
        .collect();
      if let Ok(secs) = num_str.parse::<f64>() {
        return (secs + 1.0).max(1.0); // small buffer above the stated window
      }
    }
  }
  // Default: exponential backoff capped at 60s
  (2u64.pow(attempt + 1) as f64).min(60.0)
}

/// Refresh the Knapsack JWT access token using the stored refresh token.
/// Returns the new access token string on success, or None on any failure.
///
/// Delegates to the single canonical implementation rather than keeping a
/// second copy: this module's former duplicate could only read the refresh
/// token from `KNAPSACK_REFRESH_TOKEN` and never persisted the result, which
/// is exactly the pair of bugs that left expired tokens in place. No
/// `AppHandle` is available here, so this remains an env-only attempt — the
/// paths that do have one get the tokens.json fallback and persistence.
async fn refresh_knapsack_token() -> Option<String> {
  crate::clawd::browser::refresh_knapsack_access_token(None).await
}

pub(crate) async fn resolve_knapsack_bearer_token(email: &str) -> Result<String, LLMError> {
  let span = Span::current(Phase::Auth);
  let result = resolve_knapsack_bearer_token_inner(email).await;
  diagnostics::finish_result(span, &result);
  result
}

async fn resolve_knapsack_bearer_token_inner(email: &str) -> Result<String, LLMError> {
  let email = email.trim();
  if email.is_empty() {
    return Err(LLMError::ChatCompletionFailed(
      "Knapsack account email is missing. Sign in to Knapsack in Settings.".to_string(),
    ));
  }

  let access_token = std::env::var("KNAPSACK_ACCESS_TOKEN")
    .ok()
    .map(|token| token.trim().to_string())
    .filter(|token| !token.is_empty() && !crate::clawd::browser::knapsack_token_is_expired(token));
  if let Some(token) = access_token {
    return Ok(token);
  }

  let client = openai_compatible_client("", "")
    .map_err(|e| LLMError::ChatCompletionFailed(format!("Could not initialize inference connection: {}", e)))?;
  let token_url = format!(
    "http://127.0.0.1:8897/api/knapsack/connections/refresh_token_api/{}",
    email
  );
  let request = crate::server::auth::authenticated_request(client.get(&token_url))
    .map_err(LLMError::ChatCompletionFailed)?;
  match request.send().await {
    Ok(resp) => {
      if resp.status().is_success() {
        let token_json: serde_json::Value = resp.json().await.map_err(|e| {
          LLMError::ChatCompletionFailed(format!("Knapsack token parse failed: {}", e))
        })?;
        if let Some(jwt) = token_json
          .get("token")
          .and_then(|t| t.as_str())
          .filter(|token| !token.trim().is_empty() && !crate::clawd::browser::knapsack_token_is_expired(token))
        {
          return Ok(jwt.to_string());
        }
        if let Some(jwt) = token_json
          .get("access_token")
          .and_then(|t| t.as_str())
          .filter(|token| !token.trim().is_empty() && !crate::clawd::browser::knapsack_token_is_expired(token))
        {
          return Ok(jwt.to_string());
        }
        log::warn!(
          "[knapsack_token] /refresh_token_api response missing token field: {}",
          token_json
        );
      } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        log::warn!(
          "[knapsack_token] /refresh_token_api returned {}: {}",
          status,
          text
        );
      }
    }
    Err(err) => {
      log::warn!(
        "[knapsack_token] /refresh_token_api request failed: {}",
        err
      );
    }
  }

  if let Some(new_token) = refresh_knapsack_token().await {
    return Ok(new_token);
  }

  Err(LLMError::ChatCompletionFailed(
    "Knapsack auth failed — please sign in to Knapsack in Settings.".to_string(),
  ))
}

/// Local thinking models can spend the entire interactive deadline reasoning.
/// Bound only Ollama here; other providers retain their existing request contract.
fn completion_request_body(provider: &str, model: &str, messages: serde_json::Value) -> serde_json::Value {
  let mut body = serde_json::json!({ "model": model, "messages": messages });
  if provider == "ollama" {
    // Ollama maps OpenAI-compatible reasoning_effort=none to think=false.
    body["reasoning_effort"] = serde_json::json!("none");
    body["max_tokens"] = serde_json::json!(4096);
  }
  body
}

fn completion_content(provider: &str, json: &serde_json::Value) -> Result<String, LLMError> {
  if json["choices"][0]["finish_reason"].as_str() == Some("length") {
    return Err(LLMError::ChatCompletionFailed(format!(
      "{} reached its response limit. Existing notes are preserved; try a shorter template or another model.", provider
    )));
  }
  json["choices"][0]["message"]["content"].as_str()
    .filter(|content| !content.trim().is_empty())
    .map(str::to_owned)
    .ok_or_else(|| LLMError::ChatCompletionFailed(format!("{}: no content in response", provider)))
}

/// Call an OpenAI-compatible chat completions endpoint (works for OpenAI, Groq, Gemini).
/// Retries up to 3 times on transient failures with exponential backoff.
/// For the knapsack provider a 401 triggers one token refresh + retry.
async fn openai_compatible_completion(
  provider: &ResolvedProvider,
  messages: &[LlmMessage],
) -> Result<String, LLMError> {
  let client = openai_compatible_client(&provider.name, &provider.base_url).map_err(|e| {
    LLMError::ChatCompletionFailed(format!(
      "{} client initialization failed: {}",
      provider.name, e
    ))
  })?;
  let msgs: Vec<serde_json::Value> = messages
    .iter()
    .map(|m| {
      let role = match m.sender {
        MessageSender::System => "system",
        MessageSender::User => "user",
        MessageSender::Bot => "assistant",
      };
      serde_json::json!({"role": role, "content": &m.content})
    })
    .collect();

  let model = crate::privacy_mode::enforce_route(&provider.name, &provider.model, &provider.base_url, &provider.api_key)
    .map_err(LLMError::ProviderNotConfigured)?;
  let body = completion_request_body(&provider.name, &model, serde_json::json!(msgs));

  let url = format!("{}/chat/completions", &provider.base_url);
  // A cancelled local request may still occupy the model's only worker. Do not
  // amplify a saturated Ollama queue by immediately submitting the same work.
  let max_retries = if provider.name == "ollama" { 1 } else { 3 };
  let mut last_error = String::new();

  // Debug: log auth details for troubleshooting provider errors
  let key_len = provider.api_key.len();
  let has_whitespace = provider.api_key != provider.api_key.trim();
  let has_non_ascii = provider.api_key.bytes().any(|b| b < 0x20 || b > 0x7e);
  log::debug!(
    "[completion] {} request to {} | key_len={} has_whitespace={} has_non_ascii={} model={}",
    provider.name,
    url,
    key_len,
    has_whitespace,
    has_non_ascii,
    provider.model
  );

  // Fail fast if the API key is clearly invalid — non-ASCII bytes would cause
  // reqwest to silently drop the Authorization header, producing a confusing
  // "Missing Authentication header" error from the provider.
  if has_non_ascii {
    return Err(LLMError::ChatCompletionFailed(format!(
      "{} API key contains invalid (non-ASCII) characters. Please re-enter your API key in Settings.",
      provider.name
    )));
  }
  // JWT tokens (used by the knapsack provider) are longer than typical API keys but valid.
  let max_key_len = if provider.name == "knapsack" {
    2048
  } else {
    256
  };
  if key_len > max_key_len || provider.api_key.contains(' ') || provider.api_key.starts_with('#') {
    return Err(LLMError::ChatCompletionFailed(format!(
      "{} API key looks malformed (len={}, may contain prose/markdown). Please re-enter your API key in Settings.",
      provider.name, key_len
    )));
  }

  for attempt in 0..max_retries {
    crate::privacy_mode::enforce_route(&provider.name, &model, &url, &provider.api_key)
      .map_err(LLMError::ProviderNotConfigured)?;
    let auth_header = format!("Bearer {}", &provider.api_key);
    let resp = match client
      .post(&url)
      .header("Authorization", &auth_header)
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await
    {
      Ok(r) => r,
      Err(e) => {
        last_error = format!("{} request failed: {}", provider.name, e);
        if attempt < max_retries - 1 {
          let wait = parse_retry_after(&last_error, attempt as u32);
          log::warn!(
            "[completion] {} (attempt {}/{}), retrying in {:.1}s...",
            last_error,
            attempt + 1,
            max_retries,
            wait
          );
          tokio::time::sleep(tokio::time::Duration::from_secs_f64(wait)).await;
          continue;
        }
        return Err(LLMError::ChatCompletionFailed(last_error));
      }
    };

    let status = resp.status();
    let text = resp.text().await.map_err(|e| {
      LLMError::ChatCompletionFailed(format!("{} response read failed: {}", provider.name, e))
    })?;

    if status.is_success() {
      let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        LLMError::ChatCompletionFailed(format!("{} JSON parse failed: {}", provider.name, e))
      })?;

      let mut usage = extract_openai_usage(&json);
      if usage.input_tokens == 0 {
        let total_input: usize = messages.iter().map(|m| m.content.len()).sum();
        usage.input_tokens = estimate_tokens(&" ".repeat(total_input));
      }

      let content = completion_content(&provider.name, &json)?;

      if usage.output_tokens == 0 {
        usage.output_tokens = estimate_tokens(&content);
      }

      record_usage(&provider.name, &provider.model, &usage, "chat");
      return Ok(content);
    }

    // Retry on transient errors (429, 500, 502, 503, 504)
    if is_retryable_status(status) && attempt < max_retries - 1 {
      let wait = parse_retry_after(&text, attempt as u32);
      log::warn!(
        "[completion] {} error {} (attempt {}/{}), retrying in {:.1}s...",
        provider.name,
        status,
        attempt + 1,
        max_retries,
        wait
      );
      tokio::time::sleep(tokio::time::Duration::from_secs_f64(wait)).await;
      last_error = format!("{} error ({}): {}", provider.name, status, text);
      continue;
    }

    // Non-retryable error or final attempt
    if status == reqwest::StatusCode::UNAUTHORIZED {
      // For Knapsack: attempt one token refresh then retry immediately
      if provider.name == "knapsack" && attempt == 0 {
        log::info!("[completion] knapsack 401 — attempting token refresh");
        if let Some(new_token) = refresh_knapsack_token().await {
          // Update body with new bearer and retry (loop continues with attempt=1)
          // Re-issue the request directly with the new token so we don't wait for next loop
          crate::privacy_mode::enforce_route(&provider.name, &model, &url, &new_token)
            .map_err(LLMError::ProviderNotConfigured)?;
          let retry_resp = match client
            .post(&url)
            .header("Authorization", format!("Bearer {}", new_token))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
          {
            Ok(r) => r,
            Err(e) => {
              return Err(LLMError::ChatCompletionFailed(format!(
                "knapsack retry failed: {}",
                e
              )))
            }
          };
          let retry_status = retry_resp.status();
          let retry_text = retry_resp.text().await.unwrap_or_default();
          if retry_status.is_success() {
            let json: serde_json::Value = serde_json::from_str(&retry_text)
              .map_err(|e| LLMError::ChatCompletionFailed(format!("knapsack JSON parse: {}", e)))?;
            let content = json["choices"][0]["message"]["content"]
              .as_str()
              .map(|s| s.to_string())
              .ok_or_else(|| {
                LLMError::ChatCompletionFailed("knapsack: no content after refresh retry".into())
              })?;
            return Ok(content);
          }
          return Err(LLMError::ChatCompletionFailed(format!(
            "knapsack error after refresh ({}): {}",
            retry_status, retry_text
          )));
        }
      }
      let key_preview = if key_len > 8 {
        format!(
          "{}...{}",
          &provider.api_key[..4],
          &provider.api_key[key_len - 4..]
        )
      } else {
        "(short)".to_string()
      };
      log::error!(
        "[completion] {} 401 Unauthorized — key_len={} key={} has_whitespace={} has_non_ascii={} url={} response={}",
        provider.name, key_len, key_preview, has_whitespace, has_non_ascii, url, text
      );
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
      return Err(LLMError::TooManyRequests(format!(
        "{} rate limited",
        provider.name
      )));
    }
    return Err(LLMError::ChatCompletionFailed(format!(
      "{} error ({}): {}",
      provider.name, status, text
    )));
  }

  Err(LLMError::ChatCompletionFailed(format!(
    "{} failed after {} retries: {}",
    provider.name, max_retries, last_error
  )))
}

/// Call the Anthropic Messages API.
/// Retries up to 3 times on transient failures with exponential backoff.
async fn anthropic_completion(
  provider: &ResolvedProvider,
  messages: &[LlmMessage],
) -> Result<String, LLMError> {
  crate::privacy_mode::enforce_route(&provider.name, &provider.model, &provider.base_url, &provider.api_key)
    .map_err(LLMError::ProviderNotConfigured)?;
  let client = openai_compatible_client("", "")
    .map_err(|e| LLMError::ChatCompletionFailed(format!("Could not initialize inference connection: {}", e)))?;

  // Anthropic requires system message separate from messages array
  let mut system_text = String::new();
  let mut msgs: Vec<serde_json::Value> = Vec::new();
  for m in messages {
    match m.sender {
      MessageSender::System => {
        if !system_text.is_empty() {
          system_text.push('\n');
        }
        system_text.push_str(&m.content);
      }
      MessageSender::User => msgs.push(serde_json::json!({"role": "user", "content": &m.content})),
      MessageSender::Bot => {
        msgs.push(serde_json::json!({"role": "assistant", "content": &m.content}))
      }
    }
  }

  let mut body = serde_json::json!({
    "model": &provider.model,
    "max_tokens": 4096,
    "messages": msgs,
  });
  if !system_text.is_empty() {
    body["system"] = serde_json::json!(system_text);
  }

  let max_retries = 3;
  let mut last_error = String::new();

  for attempt in 0..max_retries {
    let resp = match client
      .post("https://api.anthropic.com/v1/messages")
      .header("x-api-key", &provider.api_key)
      .header("anthropic-version", "2023-06-01")
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await
    {
      Ok(r) => r,
      Err(e) => {
        last_error = format!("Anthropic request failed: {}", e);
        if attempt < max_retries - 1 {
          let wait = parse_retry_after(&last_error, attempt as u32);
          log::warn!(
            "[completion] {} (attempt {}/{}), retrying in {:.1}s...",
            last_error,
            attempt + 1,
            max_retries,
            wait
          );
          tokio::time::sleep(tokio::time::Duration::from_secs_f64(wait)).await;
          continue;
        }
        return Err(LLMError::ChatCompletionFailed(last_error));
      }
    };

    let status = resp.status();
    let text = resp.text().await.map_err(|e| {
      LLMError::ChatCompletionFailed(format!("Anthropic response read failed: {}", e))
    })?;

    if status.is_success() {
      let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        LLMError::ChatCompletionFailed(format!("Anthropic JSON parse failed: {}", e))
      })?;

      let mut usage = extract_anthropic_usage(&json);
      if usage.input_tokens == 0 {
        let total_input: usize = messages.iter().map(|m| m.content.len()).sum();
        usage.input_tokens = estimate_tokens(&" ".repeat(total_input));
      }

      let content = json["content"][0]["text"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| LLMError::ChatCompletionFailed("Anthropic: no text in response".into()))?;

      if usage.output_tokens == 0 {
        usage.output_tokens = estimate_tokens(&content);
      }

      record_usage(&provider.name, &provider.model, &usage, "chat");
      return Ok(content);
    }

    // Retry on transient errors
    if is_retryable_status(status) && attempt < max_retries - 1 {
      let wait = parse_retry_after(&text, attempt as u32);
      log::warn!(
        "[completion] Anthropic error {} (attempt {}/{}), retrying in {:.1}s...",
        status,
        attempt + 1,
        max_retries,
        wait
      );
      tokio::time::sleep(tokio::time::Duration::from_secs_f64(wait)).await;
      last_error = format!("Anthropic error ({}): {}", status, text);
      continue;
    }

    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
      return Err(LLMError::TooManyRequests("Anthropic rate limited".into()));
    }
    return Err(LLMError::ChatCompletionFailed(format!(
      "Anthropic error ({}): {}",
      status, text
    )));
  }

  Err(LLMError::ChatCompletionFailed(format!(
    "Anthropic failed after {} retries: {}",
    max_retries, last_error
  )))
}

/// Call Knapsack's cloud chat completions API (`POST /chat/completions`).
/// Fetches a fresh JWT from the local gateway before each request.
async fn knapsack_completion(
  provider: &ResolvedProvider,
  messages: &[LlmMessage],
) -> Result<String, LLMError> {
  crate::privacy_mode::enforce_route(&provider.name, &provider.model, &provider.base_url, &provider.api_key)
    .map_err(LLMError::ProviderNotConfigured)?;
  let email = &provider.api_key;
  let client = openai_compatible_client("", "")
    .map_err(|e| LLMError::ChatCompletionFailed(format!("Could not initialize inference connection: {}", e)))?;
  let mut token = resolve_knapsack_bearer_token(email).await?;

  let conversation: Vec<serde_json::Value> = messages
    .iter()
    .map(|m| {
      let role = match m.sender {
        MessageSender::System => "system",
        MessageSender::User => "user",
        MessageSender::Bot => "assistant",
      };
      serde_json::json!({"role": role, "content": &m.content})
    })
    .collect();

  let body = serde_json::json!({
    "messages": conversation,
    "model": &provider.model,
  });

  crate::privacy_mode::enforce_route(&provider.name, &provider.model, &provider.base_url, &token)
    .map_err(LLMError::ProviderNotConfigured)?;
  let request_span = Span::current(Phase::Request);
  let request_result = client
    .post(format!("{}/chat/completions", &provider.base_url))
    .header("Authorization", format!("Bearer {}", token))
    .header("Content-Type", "application/json")
    .json(&body)
    .send()
    .await;
  diagnostics::finish_request(request_span, &request_result);
  let mut resp = request_result.map_err(|e| {
      LLMError::ChatCompletionFailed(format!("Knapsack inference request failed: {}", e))
    })?;

  let mut status = resp.status();
  if status == reqwest::StatusCode::UNAUTHORIZED {
    log::warn!(
      "[notes] Knapsack bearer token was unauthorized; refreshing once before surfacing sign-in failure"
    );
    std::env::remove_var("KNAPSACK_ACCESS_TOKEN");
    token = resolve_knapsack_bearer_token(email).await?;
    crate::privacy_mode::enforce_route(&provider.name, &provider.model, &provider.base_url, &token)
      .map_err(LLMError::ProviderNotConfigured)?;
    let request_span = Span::current(Phase::Request);
    let request_result = client
      .post(format!("{}/chat/completions", &provider.base_url))
      .header("Authorization", format!("Bearer {}", token))
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await;
    diagnostics::finish_request(request_span, &request_result);
    resp = request_result.map_err(|e| {
        LLMError::ChatCompletionFailed(format!(
          "Knapsack inference retry after refresh failed: {}",
          e
        ))
      })?;
    status = resp.status();
  }

  if !status.is_success() {
    let text = resp.text().await.unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED {
      return Err(LLMError::ChatCompletionFailed(
        "Knapsack session expired — please sign in again".into(),
      ));
    }
    if status == reqwest::StatusCode::PAYMENT_REQUIRED {
      return Err(LLMError::ChatCompletionFailed(
        "No Knapsack credits remaining. Sign up or top up at https://studio.knapsack.ai".into(),
      ));
    }
    return Err(LLMError::ChatCompletionFailed(format!(
      "Knapsack inference error ({}): {}",
      status, text
    )));
  }

  let response_json: serde_json::Value = resp
    .json()
    .await
    .map_err(|e| LLMError::ChatCompletionFailed(format!("Knapsack response read failed: {}", e)))?;
  let full_text = response_json
    .get("choices")
    .and_then(|choices| choices.as_array())
    .and_then(|choices| choices.first())
    .and_then(|choice| choice.get("message"))
    .and_then(|message| message.get("content"))
    .and_then(|content| content.as_str())
    .unwrap_or_default()
    .to_string();

  if full_text.is_empty() {
    return Err(LLMError::ChatCompletionFailed(
      "Knapsack returned an empty response".into(),
    ));
  }

  let usage = CompletionUsage {
    input_tokens: messages
      .iter()
      .map(|m| estimate_tokens(&m.content))
      .sum::<i64>(),
    output_tokens: estimate_tokens(&full_text),
  };
  record_usage("knapsack", &provider.model, &usage, "chat");

  Ok(full_text)
}

/// Text-only extraction uses the selected provider without tools or cloud fallback.
/// Missing credentials must not silently change the destination of source material.
pub async fn selected_provider_completion(messages: Vec<LlmMessage>, oauth_home: &std::path::Path) -> Result<String, LLMError> {
  let active = std::env::var("KNAPSACK_ACTIVE_PROVIDER").unwrap_or_default();
  if active == "google-gemini-cli" { return super::gemini_oauth::complete(oauth_home, &messages).await; }
  let provider = resolve_provider()?;
  if !active.is_empty() && active != provider.name {
    return Err(LLMError::ProviderNotConfigured("The selected AI provider is unavailable. Configure it before extracting commitments.".into()));
  }
  crate::privacy_mode::validate_inference(&provider.name, Some(&provider.base_url))
    .map_err(LLMError::ProviderNotConfigured)?;
  if provider.name == "knapsack" {
    knapsack_completion(&provider, &messages).await
  } else if provider.is_anthropic {
    anthropic_completion(&provider, &messages).await
  } else {
    openai_compatible_completion(&provider, &messages).await
  }
}

/// Complete using the best available provider. Falls back through providers on failure.
pub async fn multi_provider_completion(messages: Vec<LlmMessage>) -> Result<String, LLMError> {
  let span = Span::current(Phase::Provider);
  let result = tokio::time::timeout(std::time::Duration::from_secs(90), multi_provider_completion_inner(messages)).await;
  if let Some(span) = span {
    span.finish(match &result { Ok(Ok(_)) => Outcome::Completed, Ok(Err(_)) => Outcome::Failed, Err(_) => Outcome::Timeout }, None);
  }
  result.map_err(|_| LLMError::ChatCompletionFailed("Inference timed out. Please check your connection and try again.".into()))?
}

async fn multi_provider_completion_inner(messages: Vec<LlmMessage>) -> Result<String, LLMError> {
  let mut provider = resolve_provider()?;

  // Extract the last user message for task complexity classification
  let user_prompt: String = messages
    .iter()
    .filter(|m| matches!(m.sender, MessageSender::User))
    .last()
    .map(|m| m.content.clone())
    .unwrap_or_default();
  apply_model_routing(&mut provider, &user_prompt);

  log::info!("[notes] Using {} ({}) for meeting notes completion", provider.name, provider.model);

  let result = if provider.name == "knapsack" {
    knapsack_completion(&provider, &messages).await
  } else if provider.is_anthropic {
    anthropic_completion(&provider, &messages).await
  } else {
    openai_compatible_completion(&provider, &messages).await
  };

  match result {
    Ok(text) => Ok(text),
    // A local provider failure must not transmit the same source to a cloud
    // provider. Keep the selected destination and let the user retry explicitly.
    Err(e) if provider.name == "ollama" => Err(e),
    Err(e) => {
      log::warn!(
        "[notes] {} failed: {}. Trying fallback providers...",
        provider.name,
        e
      );

      // Try all other configured providers as fallback.
      // Respects KNAPSACK_DISABLE_PAID_FALLBACK to avoid silent charges.
      let disable_paid = std::env::var("KNAPSACK_DISABLE_PAID_FALLBACK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true); // Default: paid fallback disabled
      let primary_is_paid = matches!(provider.name.as_str(), "openai" | "anthropic");

      let fb_openai_key = std::env::var("OPENAI_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
      let fb_anthropic_key = std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
      let fb_gemini_key = std::env::var("GEMINI_API_KEY")
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
        .ok()
        .filter(|k| !k.trim().is_empty());
      let fb_groq_key = std::env::var("GROQ_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
      let fb_openai_model =
        std::env::var("KNAPSACK_OPENAI_MODEL").unwrap_or_else(|_| "gpt-5.6-terra".to_string());
      let fb_anthropic_model =
        std::env::var("KNAPSACK_ANTHROPIC_MODEL").unwrap_or_else(|_| "claude-opus-5-5".to_string());
      let fb_gemini_model =
        std::env::var("KNAPSACK_GEMINI_MODEL").unwrap_or_else(|_| "gemini-3.8-flash".to_string());
      let fb_knapsack_model =
        std::env::var("KNAPSACK_KNAPSACK_MODEL").unwrap_or_else(|_| "auto".to_string());
      let fb_knapsack_model = {
        let model = fb_knapsack_model.trim();
        if let Some((provider, bare)) = model.split_once('/') {
          if provider.eq_ignore_ascii_case("knapsack") {
            bare.to_string()
          } else {
            model.to_string()
          }
        } else {
          model.to_string()
        }
      };
      let fb_knapsack_key = std::env::var("KNAPSACK_USER_EMAIL")
        .ok()
        .filter(|k| !k.trim().is_empty());

      let fallbacks: Vec<(&str, &Option<String>, String, &str, bool)> = vec![
        (
          "knapsack",
          &fb_knapsack_key,
          if fb_knapsack_model.is_empty() {
            "auto".to_string()
          } else {
            fb_knapsack_model.clone()
          },
          option_env!("VITE_KN_API_SERVER").unwrap_or("https://api.knapsack.ai"),
          false,
        ),
        (
          "openai",
          &fb_openai_key,
          fb_openai_model,
          "https://api.openai.com/v1",
          false,
        ),
        (
          "anthropic",
          &fb_anthropic_key,
          fb_anthropic_model,
          "https://api.anthropic.com/v1",
          true,
        ),
        (
          "gemini",
          &fb_gemini_key,
          fb_gemini_model,
          "https://generativelanguage.googleapis.com/v1beta/openai",
          false,
        ),
        (
          "groq",
          &fb_groq_key,
          "openai/gpt-oss-120b".to_string(),
          "https://api.groq.com/openai/v1",
          false,
        ),
      ];

      for (fb_name, fb_key_opt, fb_model, fb_url, fb_is_anthropic) in &fallbacks {
        if *fb_name == provider.name {
          continue;
        }
        // Skip paid providers when paid fallback is disabled and primary isn't paid
        if disable_paid && !primary_is_paid && matches!(*fb_name, "openai" | "anthropic") {
          log::info!(
            "[notes] Skipping paid fallback provider {} (KNAPSACK_DISABLE_PAID_FALLBACK)",
            fb_name
          );
          continue;
        }
        if *fb_name == "openai" && ensure_supported_openai_model(fb_model).is_err() {
          log::warn!(
            "[notes] Skipping unsupported saved OpenAI fallback model '{}'",
            fb_model
          );
          continue;
        }
        if let Some(fb_key) = fb_key_opt {
          log::info!(
            "[notes] Trying fallback provider: {} ({})",
            fb_name,
            fb_model
          );
          let fb_provider = ResolvedProvider {
            name: fb_name.to_string(),
            api_key: fb_key.clone(),
            model: fb_model.clone(),
            base_url: fb_url.to_string(),
            is_anthropic: *fb_is_anthropic,
          };
          let fb_result = if fb_provider.is_anthropic {
            anthropic_completion(&fb_provider, &messages).await
          } else if fb_provider.name == "knapsack" {
            knapsack_completion(&fb_provider, &messages).await
          } else {
            openai_compatible_completion(&fb_provider, &messages).await
          };
          match fb_result {
            Ok(text) => {
              log::info!("[notes] Fallback to {} succeeded", fb_name);
              return Ok(text);
            }
            Err(fb_err) => {
              log::warn!("[notes] Fallback {} also failed: {}", fb_name, fb_err);
            }
          }
        }
      }

      // Also try Groq SDK as last resort (may have different key source)
      if provider.name != "groq" {
        if let Ok(groq) = GroqLlm::new() {
          let primary = "openai/gpt-oss-120b".to_string();
          match groq
            .chat_completion(ChatCompletionArgs {
              model: primary.clone(),
              messages: messages.clone(),
              ..Default::default()
            })
            .await
          {
            Ok(text) => {
              let input_est: usize = messages.iter().map(|m| m.content.len()).sum();
              let usage = CompletionUsage {
                input_tokens: estimate_tokens(&" ".repeat(input_est)),
                output_tokens: estimate_tokens(&text),
              };
              record_usage("groq", &primary, &usage, "chat");
              return Ok(text);
            }
            Err(groq_err) => log::warn!("[notes] Groq SDK fallback also failed: {}", groq_err),
          }
        }
      }
      Err(e)
    }
  }
}

use crate::llm::llama_binding::llm::LlamaBinding;
use crate::llm::llama_binding::prompt::ChatFormat;

use crate::memory::semantic::SemanticService;

#[derive(Serialize)]
struct Choice {
  text: String,
}

#[derive(Serialize)]
pub struct CompletionResponse {
  choices: Vec<Choice>,
}

impl CompletionResponse {
  pub fn to_data_bytes(text: String) -> Bytes {
    let completion_response = CompletionResponse {
      choices: vec![Choice { text }],
    };

    let serialized = serde_json::to_string(&completion_response).unwrap();

    Bytes::from(format!("data: {}\n\n", serialized))
  }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum StopSequence {
  Single(String),
  Multiple(Vec<String>),
}

impl StopSequence {
  fn as_ref(&self) -> &[String] {
    match self {
      StopSequence::Single(s) => std::slice::from_ref(s),
      StopSequence::Multiple(v) => v.as_slice(),
    }
  }
}

impl Default for StopSequence {
  fn default() -> Self {
    StopSequence::Multiple(vec![
      "AI: ".to_string(),
      "Human: ".to_string(),
      "</s>".to_string(),
    ])
  }
}

pub struct AbortStream {
  pub stream: Pin<Box<dyn Stream<Item = Bytes> + Send>>,
  pub abort_flag: Arc<StdRwLock<AtomicBool>>,
  pub thread: (),
}

impl AbortStream {
  pub fn new(
    receiver: Receiver<Bytes>,
    abort_flag: Arc<StdRwLock<AtomicBool>>,
    thread: (),
  ) -> Self {
    AbortStream {
      stream: Box::pin(receiver.into_stream()),
      abort_flag,
      thread,
    }
  }
}

impl Stream for AbortStream {
  type Item = Result<Bytes, Error>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    match self.stream.as_mut().poll_next(cx) {
      Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(bytes))),
      Poll::Ready(None) => {
        let abort_flag_guard = self.abort_flag.write().unwrap();
        abort_flag_guard.store(true, Ordering::Relaxed);
        // self.thread.abort();
        Poll::Ready(None)
      }
      Poll::Pending => Poll::Pending,
    }
  }
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct CompletionRequest {
  pub user_email: String,
  pub user_name: String,
  pub prompt: String,
  #[serde(default)]
  pub diagnostic_id: Option<String>,
  pub semantic_search_query: Option<String>,
  pub is_local: bool,
  pub documents: Option<Vec<u64>>,
  pub additional_documents: Option<Vec<AdditionalDocument>>,
  pub thread_id: Option<u64>,
  sampler: Option<String>,

  stream: Option<bool>,

  max_tokens: Option<usize>,

  seed: Option<u64>,
  temperature: Option<f32>,
  top_k: Option<usize>,
  top_p: Option<f32>,
  frequency_penalty: Option<f32>,
  presence_penalty: Option<f32>,

  stop_sequences: Option<StopSequence>,
  stop: Option<StopSequence>,
}

impl CompletionRequest {
  pub fn get_max_tokens(&self) -> usize {
    let max_tokens = self.max_tokens.unwrap_or(usize::MAX);
    if max_tokens == 0 {
      usize::MAX
    } else {
      max_tokens
    }
  }

  pub fn get_stop_handler(&self, model: &LlamaBinding) -> StopHandler {
    let default_seq = StopSequence::default();
    let stop_sequence = if let Some(stop) = self.stop.as_ref() {
      stop.as_ref()
    } else if let Some(stop_sequences) = self.stop_sequences.as_ref() {
      stop_sequences.as_ref()
    } else {
      default_seq.as_ref()
    };

    StopHandler::new(model, stop_sequence)
  }
}

pub async fn handle_llm_complete(
  payload: Json<CompletionRequest>,
  llama_model: &Arc<Mutex<LlamaBinding>>,
  // llm_path: &Arc<PathBuf>,
  inference_threads: &InferenceThreads,
  is_chatting: &Arc<Mutex<AtomicBool>>,
  semantic_service: &Arc<Mutex<Option<SemanticService>>>,
) -> Result<AbortStream, LLMError> {
  let trace = Trace::new(Kind::Completion, payload.diagnostic_id.as_deref());
  diagnostics::TRACE.scope(trace, async {
    let total = Span::current(Phase::Total);
    let result = handle_llm_complete_inner(payload, llama_model, inference_threads, is_chatting, semantic_service).await;
    diagnostics::finish_result(total, &result);
    result
  }).await
}

async fn handle_llm_complete_inner(
  payload: Json<CompletionRequest>,
  llama_model: &Arc<Mutex<LlamaBinding>>,
  // llm_path: &Arc<PathBuf>,
  inference_threads: &InferenceThreads,
  is_chatting: &Arc<Mutex<AtomicBool>>,
  semantic_service: &Arc<Mutex<Option<SemanticService>>>,
) -> Result<AbortStream, LLMError> {
  is_chatting.lock().await.store(true, Ordering::Relaxed);

  let abort_flag = Arc::new(StdRwLock::new(AtomicBool::new(false)));

  let mut messages = Vec::new();
  if let Some(thread_id) = payload.thread_id.clone() {
    messages = Message::find_by_thread_id(thread_id).unwrap();
  }

  let documents: Option<Vec<Document>> = payload.0.documents.clone().map(|docs| {
    docs
      .into_iter()
      .filter_map(|doc| Document::find_by_id(doc).ok().flatten())
      .collect()
  });
  let prompt = payload.0.prompt.clone();
  let semantic_search_query = payload.0.semantic_search_query.clone();
  let user_email = payload.0.user_email.clone();
  let user_name = payload.0.user_name.clone();

  let mut chat_completion_messages = Vec::new();
  chat_completion_messages.push(build_system_message(user_name, user_email));
  let mut previous_messages = parse_messages(messages.clone());
  chat_completion_messages.append(&mut previous_messages);
  let preparation = Span::current(Phase::Preparation);
  let user_message = build_user_message(
    prompt,
    semantic_search_query,
    documents,
    semantic_service.clone(),
    payload.0.additional_documents.clone(),
  )
  .await;
  if let Some(span) = preparation { span.finish(Outcome::Completed, None); }
  chat_completion_messages.push(user_message);

  if payload.0.is_local {
    let (token_sender, receiver) = flume::unbounded::<Bytes>();
    let inf_thread = Arc::new(InferenceThreadRequest {
      llama_model: llama_model.clone(),
      chat_format: ChatFormat::Llama3,
      abort_flag: abort_flag.clone(),
      token_sender,
      messages: chat_completion_messages,
      completion_request: payload.0,
      // llm_path: llm_path.clone(),
      is_chatting: is_chatting.clone(),
    });

    inference_threads.lock().await.push(inf_thread.clone());

    Ok(AbortStream::new(
      receiver,
      abort_flag.clone(),
      start(inf_thread).await,
    ))
  } else {
    is_chatting.lock().await.store(false, Ordering::Relaxed);

    // Use whatever LLM provider the user has configured (OpenAI, Anthropic, Gemini)
    // with Groq as a fallback. No longer requires a Groq API key.
    let response = multi_provider_completion(chat_completion_messages).await;

    response.map(|response_text| {
      let bytes = CompletionResponse::to_data_bytes(response_text);
      let (sender, receiver) = flume::unbounded::<Bytes>();
      sender.send(bytes).unwrap();

      AbortStream::new(receiver, abort_flag.clone(), ())
    })
  }
}

#[cfg(test)]
mod provider_selection_tests {
  use super::{ensure_supported_openai_model, on_device_completion_provider};

  #[test]
  fn on_device_background_completion_uses_loopback_without_a_cloud_credential() {
    let provider = on_device_completion_provider("ollama/qwen3:4b").unwrap();
    assert_eq!(provider.model, "qwen3:4b");
    assert_eq!(provider.base_url, "http://127.0.0.1:11434/v1");
    assert_eq!(provider.api_key, "ollama-local");
    for route in ["ollama/", "ollama/qwen3-cloud", "ollama/qwen3:cloud", "openai/gpt-4o"] {
      assert!(on_device_completion_provider(route).is_err(), "{route}");
    }
  }


  #[test]
  fn unsupported_openai_models_require_an_explicit_new_selection() {
    assert!(ensure_supported_openai_model("gpt-6.1").is_err());
    assert!(ensure_supported_openai_model("openai/gpt-6.1-sol").is_err());
  }

  #[test]
  fn supported_openai_models_continue_to_the_selected_route() {
    assert!(ensure_supported_openai_model("gpt-6-astra").is_ok());
    assert!(ensure_supported_openai_model("gpt-5.6-terra").is_ok());
  }
}

#[cfg(test)]
mod production_inference_regression_tests {
  use super::*;

  #[test]
  fn ollama_notes_disable_thinking_and_bound_output_without_changing_cloud_requests() {
    let messages = serde_json::json!([{"role":"user","content":"Synthetic meeting: Alice owns the Friday demo."}]);
    let body = completion_request_body("ollama", "qwen3.5:35b", messages.clone());
    assert_eq!(body["reasoning_effort"], "none");
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["messages"], messages);
    for provider in ["openai", "groq", "gemini", "trustedrouter", "openrouter"] {
      let body = completion_request_body(provider, "synthetic-model", messages.clone());
      assert!(body.get("reasoning_effort").is_none());
      assert!(body.get("max_tokens").is_none());
    }
  }

  #[tokio::test]
  async fn saturated_ollama_receives_one_bounded_request_without_retry_amplification() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.unwrap();
      let mut request = Vec::new();
      let mut chunk = [0u8; 2048];
      loop {
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0);
        request.extend_from_slice(&chunk[..count]);
        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
          let headers = String::from_utf8_lossy(&request[..end]);
          let length: usize = headers.lines().find_map(|line| {
            line.to_ascii_lowercase().strip_prefix("content-length:").map(|s| s.trim().parse().unwrap())
          }).unwrap();
          if request.len() >= end + 4 + length {
            let body: serde_json::Value = serde_json::from_slice(&request[end+4..end+4+length]).unwrap();
            assert_eq!(body["reasoning_effort"], "none");
            assert_eq!(body["max_tokens"], 4096);
            break;
          }
        }
      }
      socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy").await.unwrap();
      drop(socket);
      assert!(tokio::time::timeout(std::time::Duration::from_millis(2500), listener.accept()).await.is_err(), "Ollama must not receive a duplicate retry");
    });
    let provider = ResolvedProvider { name:"ollama".into(), api_key:"ollama-local".into(),
      model:"qwen3.5:35b".into(), base_url:format!("http://{}/v1",address), is_anthropic:false };
    let result = openai_compatible_completion(&provider, &[LlmMessage {
      sender:MessageSender::User, content:"Fictional meeting: Alice owns the Friday demo.".into()
    }]).await;
    assert!(result.is_err());
    server.await.unwrap();
  }

  #[test]
  fn truncated_or_thinking_only_notes_are_not_saved_as_success() {
    let truncated = serde_json::json!({"choices":[{"finish_reason":"length","message":{"content":"Partial notes"}}]});
    assert!(completion_content("ollama", &truncated).is_err());
    let thinking = serde_json::json!({"choices":[{"finish_reason":"stop","message":{"content":"  ","reasoning":"Private reasoning"}}]});
    assert!(completion_content("ollama", &thinking).is_err());
    let complete = serde_json::json!({"choices":[{"finish_reason":"stop","message":{"content":"Alice owns the Friday demo."}}]});
    assert_eq!(completion_content("ollama", &complete).unwrap(), "Alice owns the Friday demo.");
  }
}
