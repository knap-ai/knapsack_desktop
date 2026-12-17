//! MCP-over-stdio bridge for native Gmail reads and the connectors attached to the
//! Knapsack Studio account signed into Desktop.
//!
//! The Studio bearer and Composio connected-account IDs never enter the
//! gateway config or model context. This subprocess reads Desktop's private
//! token store and asks Studio to discover/execute tools for the authenticated
//! user. Two meta-tools keep large Composio action catalogs out of every turn:
//! the agent first lists one connector's actions, then calls a selected action.

use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt as _;

use super::service::clawdbot_home_headless;
use super::session_watcher::resolve_bound_authorized_session_with_slack_context;

const LIST_TOOL: &str = "list_connector_tools";
const CALL_TOOL: &str = "call_connector_tool";
const CONNECTOR_TOOLS_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const LARGE_CONNECTOR_TOOL_COUNT: usize = 40;
const DEFAULT_SEARCH_RESULT_LIMIT: usize = 5;
const MAX_SEARCH_RESULT_LIMIT: usize = 10;
const MAX_SEARCH_RESULT_BYTES: usize = 12_000;
const READ_ONLY_SLACK_SEARCH_ACTIONS: &[&str] = &[
  "SLACK_SEARCH_MESSAGES",
  "SLACK_SEARCH_ALL",
  "SLACKBOT_SEARCH_MESSAGES",
  "SLACKBOT_SEARCH_ALL",
  "SLACKBOT_SEARCH_FOR_MESSAGES_WITH_QUERY",
];

#[derive(Clone)]
struct RefreshedStudioToken {
  refresh_token: String,
  access_token: String,
}

static REFRESHED_ACCESS_TOKEN: Lazy<Mutex<Option<RefreshedStudioToken>>> =
  Lazy::new(|| Mutex::new(None));

#[derive(Clone)]
struct CachedConnectorTools {
  fetched_at: Instant,
  value: Value,
}

static CONNECTOR_TOOLS_CACHE: Lazy<Mutex<HashMap<String, CachedConnectorTools>>> =
  Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Deserialize)]
struct StudioTokens {
  knapsack_access_token: Option<String>,
  knapsack_refresh_token: Option<String>,
  knapsack_email: Option<String>,
  desktop_api_token: Option<String>,
}

fn api_base() -> String {
  std::env::var("KNAPSACK_STUDIO_API_BASE")
    .ok()
    .filter(|value| !value.trim().is_empty())
    .unwrap_or_else(|| {
      option_env!("VITE_KN_API_SERVER")
        .unwrap_or("https://api.knapsack.ai")
        .to_string()
    })
    .trim_end_matches('/')
    .to_string()
}

fn read_tokens() -> Result<StudioTokens, String> {
  let path = clawdbot_home_headless()?.join("tokens.json");
  let raw = std::fs::read_to_string(&path)
    .map_err(|error| format!("Unable to read Studio sign-in: {error}"))?;
  serde_json::from_str(&raw).map_err(|error| format!("Unable to parse Studio sign-in: {error}"))
}

fn nonempty(value: Option<String>) -> Option<String> {
  value
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

async fn refresh_access_token(refresh_token: &str) -> Result<String, String> {
  let response = reqwest::Client::builder()
    .timeout(Duration::from_secs(15))
    .build()
    .map_err(|error| error.to_string())?
    .get(format!("{}/api/authentication/refresh/app", api_base()))
    .header("refresh-token", refresh_token)
    .send()
    .await
    .map_err(|error| format!("Unable to refresh Studio sign-in: {error}"))?;
  if !response.status().is_success() {
    return Err("Knapsack Studio sign-in expired. Reconnect Studio in Settings.".to_string());
  }
  let body: Value = response
    .json()
    .await
    .map_err(|error| format!("Invalid Studio refresh response: {error}"))?;
  let token = body
    .get("access_token")
    .and_then(Value::as_str)
    .or_else(|| body.get("token").and_then(Value::as_str))
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(ToOwned::to_owned)
    .ok_or_else(|| "Studio refresh response did not contain an access token".to_string())?;
  if let Ok(mut cached) = REFRESHED_ACCESS_TOKEN.lock() {
    *cached = Some(RefreshedStudioToken {
      refresh_token: refresh_token.to_string(),
      access_token: token.clone(),
    });
  }
  Ok(token)
}

fn slack_notes_v1_error(value:&Value)->&'static str {
  match value.pointer("/detail/code").and_then(Value::as_str) {
    Some("unsupported_contract") => "Studio Slack notes sharing is not enabled or compatible yet. Copy the notes instead; nothing was sent.",
    Some("connection_unavailable") => "The selected Studio Slack connection is unavailable. Reopen sharing; no alternate account was used.",
    Some("workspace_changed") => "Slack workspace identity changed. Reopen sharing and review the exact destination.",
    Some("channel_unavailable") => "The selected Slack channel is unavailable or this connection is not a member. No channel was joined.",
    Some("missing_scope") => "Existing Slack permissions do not support this action. No permissions were changed.",
    Some("request_conflict") => "This send identity conflicts with a different approved draft. Nothing was resent.",
    Some("known_not_sent") => "Slack rejected the earlier send without delivering it. Nothing was automatically retried.",
    Some("outcome_uncertain") => "Slack delivery is uncertain. Check the exact channel before starting another send.",
    _ => "Studio could not confirm this Slack send. Check the exact channel before retrying.",
  }
}

pub(super) async fn request_studio(
  method: reqwest::Method,
  path: &str,
  body: Option<Value>,
) -> Result<Value, String> {
  let tokens = read_tokens()?;
  let stored_access_token = nonempty(tokens.knapsack_access_token);
  let refresh_token = nonempty(tokens.knapsack_refresh_token);
  if stored_access_token.is_none() && refresh_token.is_none() {
    if let Ok(mut cached) = REFRESHED_ACCESS_TOKEN.lock() {
      *cached = None;
    }
    return Err("Connect a Knapsack Studio account in Settings first.".to_string());
  }
  let cached = refresh_token.as_deref().and_then(|current_refresh| {
    REFRESHED_ACCESS_TOKEN
      .lock()
      .ok()
      .and_then(|value| value.clone())
      .filter(|value| value.refresh_token == current_refresh)
      .map(|value| value.access_token)
  });
  // A token refreshed by this process is newer than the access token still
  // present on disk. Prefer it while the refresh-token identity is unchanged.
  let mut access_token = match cached.or(stored_access_token) {
    Some(token) => token,
    None => match refresh_token.as_deref() {
      Some(refresh) => refresh_access_token(refresh).await?,
      None => return Err("Connect a Knapsack Studio account in Settings first.".to_string()),
    },
  };
  let timeout = if method == reqwest::Method::POST && path.ends_with("/call") {
    Duration::from_secs(120)
  } else if method == reqwest::Method::GET && (path.ends_with("/tools") || path.contains("/tools?"))
  {
    // Large Composio catalogs (GitHub currently exposes about 200 actions)
    // can take longer to generate on a cold Studio cache.
    Duration::from_secs(60)
  } else {
    Duration::from_secs(45)
  };
  let client = reqwest::Client::builder()
    .timeout(timeout)
    .build()
    .map_err(|error| error.to_string())?;

  let max_attempts = if method == reqwest::Method::GET { 3 } else { 2 };
  for attempt in 0..max_attempts {
    let mut request = client
      .request(method.clone(), format!("{}{}", api_base(), path))
      .bearer_auth(&access_token);
    if let Some(payload) = body.as_ref() {
      request = request.json(payload);
    }
    let response = match request.send().await {
      Ok(response) => response,
      Err(error) if method == reqwest::Method::GET && attempt + 1 < max_attempts => {
        eprintln!(
          "[studio_mcp] retrying Studio GET {path} after attempt {} failed: {error}",
          attempt + 1
        );
        tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
        continue;
      }
      Err(error) => return Err(format!("Unable to reach Knapsack Studio: {error}")),
    };
    if response.status() == reqwest::StatusCode::UNAUTHORIZED && attempt + 1 < max_attempts {
      let refresh = refresh_token.as_deref().ok_or_else(|| {
        "Knapsack Studio sign-in expired. Reconnect Studio in Settings.".to_string()
      })?;
      access_token = refresh_access_token(refresh).await?;
      continue;
    }
    let status = response.status();
    let value: Value = response.json().await.unwrap_or_else(|_| json!({}));
    if method == reqwest::Method::GET && status.is_server_error() && attempt + 1 < max_attempts {
      eprintln!(
        "[studio_mcp] retrying Studio GET {path} after attempt {} returned {status}",
        attempt + 1
      );
      tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
      continue;
    }
    if !status.is_success() {
      if path.ends_with("/slack-notes/v1/send") {
        return Err(slack_notes_v1_error(&value).to_string());
      }
      let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("Studio connector request failed");
      return Err(format!("{detail} ({status})"));
    }
    return Ok(value);
  }
  Err("Knapsack Studio sign-in expired. Reconnect Studio in Settings.".to_string())
}

fn is_local_desktop_scope(scope_key: &str) -> bool {
  scope_key == "agent:main:main"
    || scope_key.starts_with("agent:main:webchat:")
    || scope_key.starts_with("agent:main:knapsack:")
}

fn email_domain(email: &str) -> Option<&str> {
  email.rsplit_once('@').map(|(_, domain)| domain)
}

async fn authorize_studio_request(arguments: &Value) -> Result<(), String> {
  let tokens = read_tokens()?;
  let owner = nonempty(tokens.knapsack_email).ok_or_else(|| {
    "Reconnect Knapsack Studio in Settings to confirm the account owner.".to_string()
  })?;
  let session_id = arguments
    .get("_knapsack_session_id")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| {
      "Cannot authorize Studio connector access: missing trusted gateway session context"
        .to_string()
    })?;
  let scope_key = arguments
    .get("_knapsack_scope_key")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| {
      "Cannot authorize Studio connector access: missing trusted gateway session scope".to_string()
    })?;

  let slack_user_id = arguments
    .get("_knapsack_slack_user_id")
    .and_then(Value::as_str);
  let slack_account_id = arguments
    .get("_knapsack_slack_account_id")
    .and_then(Value::as_str);
  let slack_workspace_id = arguments
    .get("_knapsack_slack_workspace_id")
    .and_then(Value::as_str);

  match resolve_bound_authorized_session_with_slack_context(
    session_id,
    scope_key,
    slack_account_id,
    slack_user_id,
    slack_workspace_id,
  )
  .await
  {
    Ok((sender, _)) => {
      // Studio credentials belong to the Desktop/Scout service identity, not
      // to whichever Slack user originated this request. The exact verified
      // sender still gates and audits access; it must not be compared to the
      // configured connector owner or selected from other active sessions.
      // Restrict service-account sharing to the owner's email domain so a
      // second Slack workspace cannot inherit another tenant's connectors.
      if !sender.eq_ignore_ascii_case(&owner)
        && email_domain(&sender)
          .zip(email_domain(&owner))
          .map(|(sender_domain, owner_domain)| !sender_domain.eq_ignore_ascii_case(owner_domain))
          .unwrap_or(true)
      {
        return Err(format!(
          "The verified Slack sender {sender} is outside the connected Studio owner's organization. Refusing connector access."
        ));
      }
      eprintln!(
        "[studio_mcp] authorized gateway session {session_id} scope {scope_key} as {sender} to use Studio owner {owner}"
      );
      Ok(())
    }
    // Desktop's first-party chat has no Slack identity record. Its trusted
    // gateway scope and local process own the private Studio token store.
    Err(_) if is_local_desktop_scope(scope_key) => Ok(()),
    Err(error) => Err(format!("Cannot authorize Studio connector access: {error}")),
  }
}

pub(super) async fn connected_connectors() -> Result<Vec<Value>, String> {
  let body = request_studio(
    reqwest::Method::GET,
    "/desktop/integrations/connected",
    None,
  )
  .await?;
  Ok(
    body
      .get("connectors")
      .and_then(Value::as_array)
      .cloned()
      .unwrap_or_default(),
  )
}

/// Search connected Slack workspaces for meeting-prep evidence without
/// involving a model or exposing a general connector execution surface.
/// Only exact, known read-only Composio actions can pass this allowlist.
pub(crate) async fn search_slack_for_meeting_brief(queries: &[String]) -> Result<Value, String> {
  let mut results = Vec::new();
  // Return accumulated evidence before the route's outer 8-second safety
  // timeout can discard it. Each connector operation receives only the
  // remaining portion of this internal budget.
  let deadline = Instant::now() + Duration::from_secs(7);
  let connectors = match tokio::time::timeout(Duration::from_secs(7), connected_connectors()).await
  {
    Ok(connectors) => connectors?,
    Err(_) => return Ok(json!({ "results": results })),
  };

  for connector in connectors {
    let Some(connector_id) = connector.get("id").and_then(Value::as_str) else {
      continue;
    };
    let connector_kind = connector_id.split(':').next().unwrap_or_default();
    if !matches!(connector_kind, "slack" | "slackbot") {
      continue;
    }

    let catalog_path = format!(
      "/desktop/integrations/{}/tools?limit=10&compact=true&query=search%20messages",
      urlencoding::encode(connector_id)
    );
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
      return Ok(json!({ "results": results }));
    };
    let catalog = match tokio::time::timeout(
      remaining,
      request_studio(reqwest::Method::GET, &catalog_path, None),
    )
    .await
    {
      Ok(Ok(catalog)) => catalog,
      Ok(Err(error)) => {
        eprintln!("[studio_mcp] skipping unavailable Slack workspace {connector_id}: {error}");
        continue;
      }
      Err(_) => return Ok(json!({ "results": results })),
    };
    let action_name = catalog
      .get("tools")
      .and_then(Value::as_array)
      .into_iter()
      .flatten()
      .filter_map(|tool| tool.get("name").and_then(Value::as_str))
      .find(|name| READ_ONLY_SLACK_SEARCH_ACTIONS.contains(name));
    let Some(action_name) = action_name else {
      continue;
    };

    for query in queries.iter().take(4) {
      let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Ok(json!({ "results": results }));
      };
      let value = match tokio::time::timeout(
        remaining,
        request_studio(
          reqwest::Method::POST,
          &format!(
            "/desktop/integrations/{}/call",
            urlencoding::encode(connector_id)
          ),
          Some(json!({
            "name": action_name,
            "arguments": {
              "query": query,
              "count": 50,
              "sort": "timestamp",
              "sort_dir": "desc"
            }
          })),
        ),
      )
      .await
      {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
          eprintln!("[studio_mcp] Slack search failed for one query in {connector_id}: {error}");
          continue;
        }
        Err(_) => return Ok(json!({ "results": results })),
      };
      let mut text = serde_json::to_string(&value).unwrap_or_default();
      if text.len() > MAX_SEARCH_RESULT_BYTES {
        let mut boundary = MAX_SEARCH_RESULT_BYTES;
        while !text.is_char_boundary(boundary) {
          boundary -= 1;
        }
        text.truncate(boundary);
        text.push_str("…");
      }
      results.push(json!({
        "workspace": connector_id,
        "query": query,
        "result": text,
      }));
    }
  }

  Ok(json!({ "results": results }))
}


fn reject_composio_gmail(connector: &str) -> Result<(), String> {
  if connector.to_ascii_lowercase().contains("gmail") {
    return Err("Gmail uses the native Google connection. Call gmail_read (studio__gmail_read) with action accounts, list, or get. Do not use Composio for Gmail.".into());
  }
  Ok(())
}

fn is_gmail_connector(connector: &Value) -> bool {
  ["id", "name"].iter().any(|key| connector.get(key).and_then(Value::as_str)
    .map(|v| v.to_ascii_lowercase().contains("gmail")).unwrap_or(false))
}

fn bound_native_gmail_arguments(arguments: &Value, scope: &str, owner: &str) -> Value {
  let mut bound = arguments.clone();
  // Trusted runtime scope, never a model-provided capability flag. Remote
  // Gmail retains its existing exact Studio-owner/sender authorization.
  bound["desktop_mailboxes"] = json!(is_local_desktop_scope(scope));
  bound["expected_studio_owner"] = json!(owner);
  bound
}

async fn native_gmail_tool(arguments: &Value) -> Result<Value, String> {
  authorize_studio_request(arguments).await?;
  let tokens = read_tokens()?;
  let owner = nonempty(tokens.knapsack_email).ok_or("Knapsack account is not connected.")?;
  let scope = arguments.get("_knapsack_scope_key").and_then(Value::as_str).unwrap_or("");
  if !is_local_desktop_scope(scope) {
    let (sender, _) = resolve_bound_authorized_session_with_slack_context(
      arguments.get("_knapsack_session_id").and_then(Value::as_str).unwrap_or(""), scope,
      arguments.get("_knapsack_slack_account_id").and_then(Value::as_str),
      arguments.get("_knapsack_slack_user_id").and_then(Value::as_str),
      arguments.get("_knapsack_slack_workspace_id").and_then(Value::as_str),
    ).await?;
    if !sender.eq_ignore_ascii_case(&owner) {
      return Err("Native Gmail is private to the desktop account owner; this Slack sender cannot access it.".into());
    }
  }
  let token = nonempty(tokens.desktop_api_token).ok_or("Desktop API authentication is unavailable. Open Knapsack and retry.")?;
  let response = reqwest::Client::builder().timeout(Duration::from_secs(45))
    .redirect(reqwest::redirect::Policy::none()).build().map_err(|e| e.to_string())?
    .post("http://127.0.0.1:8897/api/clawd/gmail/read")
    .header(crate::server::auth::DESKTOP_API_TOKEN_HEADER, token)
    .json(&bound_native_gmail_arguments(arguments, scope, &owner)).send().await.map_err(|e| format!("Native Gmail desktop API unavailable: {e}"))?;
  let status = response.status();
  let value: Value = response.json().await.map_err(|e| e.to_string())?;
  if !status.is_success() { return Err(value.get("error").and_then(Value::as_str).unwrap_or("Native Gmail request failed").into()); }
  Ok(value)
}

async fn list_connector_tools(arguments: &Value) -> Result<Value, String> {
  authorize_studio_request(arguments).await?;
  // tools/list is cached by MCP clients. Discover accounts on demand as well
  // so a transient startup timeout never freezes an empty connector catalog.
  if arguments.get("connector").and_then(Value::as_str).unwrap_or("").trim().is_empty() {
    return Ok(connector_catalog(&connected_connectors().await?));
  }
  let studio_account = nonempty(read_tokens()?.knapsack_email)
    .ok_or_else(|| {
      "Reconnect Knapsack Studio in Settings to confirm the account owner.".to_string()
    })?
    .to_ascii_lowercase();
  let connector = arguments
    .get("connector")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "connector is required".to_string())?;
  reject_composio_gmail(connector)?;
  let query = arguments
    .get("query")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|value| !value.is_empty());
  let slack_account = connector.starts_with("slack:");
  let read_route = if slack_account { query.and_then(slack_read_route) } else { None };
  let query = read_route.map(|route| route.0).or(query);
  let limit = arguments
    .get("limit")
    .and_then(Value::as_u64)
    .map(|value| value as usize)
    .unwrap_or(DEFAULT_SEARCH_RESULT_LIMIT)
    .clamp(1, MAX_SEARCH_RESULT_LIMIT);

  let cache_key = format!(
    "{}\n{}\n{}\n{}",
    studio_account,
    connector,
    query.unwrap_or(""),
    limit
  );
  let cached = CONNECTOR_TOOLS_CACHE
    .lock()
    .ok()
    .and_then(|mut cache| {
      cache.retain(|_, entry| entry.fetched_at.elapsed() < CONNECTOR_TOOLS_CACHE_TTL);
      cache.get(&cache_key).cloned()
    })
    .map(|entry| entry.value);
  let value = match cached {
    Some(value) => value,
    None => {
      let mut path = format!(
        "/desktop/integrations/{}/tools?limit={limit}&compact=true",
        urlencoding::encode(connector)
      );
      if let Some(query) = query {
        path.push_str("&query=");
        path.push_str(&urlencoding::encode(query));
      }
      let value = request_studio(reqwest::Method::GET, &path, None).await?;
      if let Ok(mut cache) = CONNECTOR_TOOLS_CACHE.lock() {
        cache.insert(
          cache_key,
          CachedConnectorTools {
            fetched_at: Instant::now(),
            value: value.clone(),
          },
        );
      }
      value
    }
  };
  let mut value = value;
  super::connector_compat::normalize_schemas(connector, &mut value);
  if slack_account {
    filter_slack_catalog(&mut value, read_route.map(|route| route.1));
    if read_route.is_some() && value.get("tools").and_then(Value::as_array).is_some_and(Vec::is_empty) {
      value["totalTools"] = json!(0);
      value["message"] = json!("The requested Slack action is unavailable for this workspace. No message search ran. For a named channel, try channel history; do not report zero matches.");
      return Ok(value);
    }
  }
  Ok(shape_connector_tools(value, query, limit))
}

fn slack_read_route(query: &str) -> Option<(&'static str, &'static str)> {
  let query = query.split_ascii_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
  match query.as_str() {
    "messages" | "search" | "search messages" | "search slack messages" | "slack search messages"
      => Some(("search messages", "slack_search_messages")),
    "channel history" | "conversation history" | "fetch conversation history" | "list messages recent" | "recent messages" | "list channels conversations history"
      => Some(("channel history", "slack_fetch_conversation_history")),
    "thread replies" | "read thread" => Some(("thread replies", "slack_fetch_message_thread_from_a_conversation")),
    "list channels" | "list all channels" | "list conversations" => Some(("list channels", "slack_list_all_channels")),
    _ => None,
  }
}

fn slack_action_name(name: &str) -> String {
  let lower = name.to_ascii_lowercase();
  lower.strip_prefix("slack_slack_").map_or_else(|| lower.clone(), |action| format!("slack_{action}"))
}

fn filter_slack_catalog(value: &mut Value, expected: Option<&str>) {
  if let Some(tools) = value.get_mut("tools").and_then(Value::as_array_mut) {
    tools.retain(|tool| {
      let action = slack_action_name(tool.get("name").and_then(Value::as_str).unwrap_or(""));
      action != "slack_assistant_search_context" && expected.map_or(true, |expected| action == expected)
    });
  }
}

fn slack_read_error(value: &Value) -> Option<&'static str> {
  let scope_denied = |text: &str| {
    let text = text.trim();
    if text.starts_with("Slack API error: missing_scope") {
      return true;
    }
    let denied = |body: &Value| {
      (body.get("successful").and_then(Value::as_bool) == Some(false)
        || body.get("ok").and_then(Value::as_bool) == Some(false))
        && ["error", "message"].into_iter().any(|key| body.get(key).and_then(Value::as_str).is_some_and(|error| error == "missing_scope" || error.starts_with("Slack API error: missing_scope")))
    };
    if let Ok(payload) = serde_json::from_str::<Value>(text) {
      return denied(&payload)
        || payload.get("data").is_some_and(denied);
    }
    // Some legacy Studio responses stringify a Python dictionary before
    // wrapping it in MCP text. Match only the provider's failure envelope.
    text.starts_with("{") && text.contains("'successful': False")
      && (text.contains("'error': 'missing_scope'") || text.contains("'error': 'Slack API error: missing_scope"))
  };
  if value.get("error").and_then(Value::as_str) == Some("missing_scope")
    || value.get("content").and_then(Value::as_array).into_iter().flatten().any(|item| item.get("text").and_then(Value::as_str).is_some_and(scope_denied))
  {
    return Some("Slack denied the requested read action (missing_scope). No search result was returned. If a channel was named, try channel history in the same workspace.");
  }
  None
}

fn shape_connector_tools(mut value: Value, query: Option<&str>, limit: usize) -> Value {
  let Some(tools) = value.get("tools").and_then(Value::as_array) else {
    return value;
  };
  let total = tools.len();
  let normalized_query = query.map(|value| value.to_ascii_lowercase());

  if let Some(query) = normalized_query.as_deref() {
    let query_terms = query.split_whitespace().collect::<Vec<_>>();
    let mut ranked = tools
      .iter()
      .enumerate()
      .map(|(index, tool)| (score_tool_for_query(tool, query, &query_terms), index, tool))
      .collect::<Vec<_>>();
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let mut matches = Vec::new();
    let mut oversized_tools = Vec::new();
    let mut response_bytes = 0;
    for (_, _, tool) in ranked.into_iter().take(limit) {
      let tool_bytes = serde_json::to_vec(tool).map_or(0, |serialized| serialized.len());
      if response_bytes + tool_bytes > MAX_SEARCH_RESULT_BYTES {
        if let Some(name) = tool.get("name").and_then(Value::as_str) {
          oversized_tools.push(json!({ "name": name, "schemaOmitted": true }));
        }
        if !matches.is_empty() {
          break;
        }
        continue;
      }
      response_bytes += tool_bytes;
      matches.push(tool.clone());
    }
    value["tools"] = Value::Array(matches);
    if !oversized_tools.is_empty() {
      value["oversizedTools"] = Value::Array(oversized_tools);
    }
    value["totalTools"] = json!(total);
    value["query"] = json!(query);
    value["message"] = json!(
      "Use an exact returned action name and input schema with call_connector_tool. Refine query if the needed action is not shown."
    );
    return value;
  }

  if total > LARGE_CONNECTOR_TOOL_COUNT {
    let mut index = Vec::new();
    let mut response_bytes = 0;
    for name in tools
      .iter()
      .filter_map(|tool| tool.get("name").and_then(Value::as_str))
    {
      let entry = json!({ "name": name });
      let entry_bytes = serde_json::to_vec(&entry).map_or(0, |serialized| serialized.len());
      if !index.is_empty() && response_bytes + entry_bytes > MAX_SEARCH_RESULT_BYTES {
        break;
      }
      response_bytes += entry_bytes;
      index.push(entry);
    }
    value["tools"] = Value::Array(index);
    value["totalTools"] = json!(total);
    value["requiresQuery"] = json!(true);
    value["message"] = json!(
      "This connector has a large action catalog. Call list_connector_tools again with a short query describing the action you need to receive matching exact schemas."
    );
  }
  value
}

fn score_tool_for_query(tool: &Value, query: &str, query_terms: &[&str]) -> u32 {
  let name = tool
    .get("name")
    .and_then(Value::as_str)
    .unwrap_or("")
    .to_ascii_lowercase();
  let normalized_name = name.replace('_', " ").replace('-', " ");
  let description = tool
    .get("description")
    .and_then(Value::as_str)
    .unwrap_or("")
    .to_ascii_lowercase();
  let mut score = 0;
  if normalized_name.contains(query) {
    score += 100;
  }
  if description.contains(query) {
    score += 5;
  }
  for term in query_terms {
    if normalized_name.contains(term) {
      score += 20;
    }
    if description.contains(term) {
      score += 1;
    }
  }
  score
}

async fn call_connector_tool(arguments: &Value) -> Result<Value, String> {
  authorize_studio_request(arguments).await?;
  let connector = arguments
    .get("connector")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "connector is required".to_string())?;
  reject_composio_gmail(connector)?;
  let name = arguments
    .get("name")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "name is required".to_string())?;
  reject_composio_gmail(name)?;
  let action = slack_action_name(name);
  let slack_account = connector.starts_with("slack:");
  if slack_account && action == "slack_assistant_search_context" {
    return Err("Use ordinary Slack message search: discover 'search messages' for this exact workspace. Assistant-context search is not used by this connector.".into());
  }
  let mut tool_arguments = arguments
    .get("arguments")
    .cloned()
    .unwrap_or_else(|| json!({}));
  super::connector_compat::normalize_arguments(connector, name, &mut tool_arguments)?;
  let value = request_studio(
    reqwest::Method::POST,
    &format!(
      "/desktop/integrations/{}/call",
      urlencoding::encode(connector)
    ),
    Some(json!({ "name": name, "arguments": tool_arguments })),
  )
  .await?;
  if slack_account && matches!(action.as_str(), "slack_search_messages" | "slack_fetch_conversation_history" | "slack_fetch_message_thread_from_a_conversation" | "slack_list_all_channels") {
    if let Some(error) = slack_read_error(&value) {
      return Err(error.into());
    }
  }
  Ok(value)
}

fn connector_catalog(connectors: &[Value]) -> Value {
  json!({ "connectors": connectors.iter()
    .filter(|connector| !is_gmail_connector(connector))
    .filter_map(|connector| Some(json!({
      "id": connector.get("id")?.as_str()?,
      "name": connector.get("name")?.as_str()?,
      "account": connector.get("account").and_then(Value::as_str)
    })))
    .collect::<Vec<_>>() })
}

fn tool_schemas(connectors: &[Value], discovery_error: Option<&str>) -> Vec<Value> {
  let labels = connectors
    .iter()
    .filter(|connector| !is_gmail_connector(connector))
    .filter_map(|connector| {
      let name = connector.get("name")?.as_str()?;
      let id = connector.get("id")?.as_str()?;
      match connector
        .get("account")
        .and_then(Value::as_str)
        .filter(|account| !account.trim().is_empty())
      {
        Some(account) => Some(format!("{name} ({id}; account {account})")),
        None => Some(format!("{name} ({id})")),
      }
    })
    .collect::<Vec<_>>()
    .join(", ");
  let description = if !labels.is_empty() {
    format!(
      "Connected Studio connector id. Currently available: {labels}. Each slack:<account-id> is a distinct authorized Slack workspace. For requests about a named Slack workspace or about all Slack workspaces, use these account-specific Studio connectors; do not infer their coverage from the native Slack channel tool."
    )
  } else if let Some(error) = discovery_error {
    format!("Connected Studio connector id. Connector discovery is currently unavailable: {error}")
  } else {
    "Connected Studio connector id".to_string()
  };
  // Keep this an open string. MCP clients cache tools/list; a static enum
  // would reject a connector added inline until the gateway relisted tools.
  let connector_schema = json!({ "type": "string", "description": description });
  vec![
    json!({
      "name":"slack_allowlist_add",
      "description":"Add one person to this Slack workspace's DM allow list, only when the current sender explicitly asks to grant access. Restricted to the admin nominated by the desktop owner in Settings. Use an exact Slack member ID. Cannot nominate admins, remove members, or change access policy.",
      "inputSchema":{"type":"object","properties":{"user_id":{"type":"string"}},"required":["user_id"],"additionalProperties":false}
    }),
    json!({
      "name": "gmail_read",
      "description": "Read Gmail through existing saved OAuth grants, never Composio. Local desktop chat can use the same connected Gmail inboxes as Email Autopilot; remote chat retains Studio-owner scope. Call accounts first; select exact account_email and connection_id from connections. For multiple inboxes call each distinct account_email explicitly and preserve identities; duplicate grants are not separate inboxes; a failure does not imply other inboxes failed. Saved grants are not fresh authentication proof. Read-only, no sending or marking read; never fall back to browser login automatically.",
      "inputSchema": {"type":"object", "properties": {
        "action":{"type":"string", "enum":["accounts","list","get"]},
        "account_email":{"type":"string"}, "connection_id":{"type":"integer","minimum":1,"description":"Exact saved grant from accounts; required for duplicate mailbox grants"}, "query":{"type":"string","description":"Gmail search query"},
        "max_results":{"type":"integer","minimum":1,"maximum":20},
        "page_token":{"type":"string"}, "message_id":{"type":"string"}
      }, "required":["action"]}
    }),
    json!({
      "name": LIST_TOOL,
      "description": "First call without connector to fetch the current connected accounts and exact connector IDs. This refresh works even if initial discovery timed out or accounts were connected later. Then pass an exact connector ID to discover its actions. For Slack reads, use the exact query 'search messages', 'channel history', 'thread replies', or 'list channels'. For a named channel, resolve its ID and use channel history in that workspace. An unavailable action or denied request is not an empty search. Large connectors return a compact action index first; call again with query to receive matching exact input schemas. Call this before using call_connector_tool. Never ask the user for connector credentials. Slack connectors with ids like slack:<account-id> are separate authorized workspaces; use each relevant account-specific connector for named-workspace or cross-workspace requests instead of relying on the native Slack channel tool.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "connector": connector_schema.clone(),
          "query": { "type": "string", "description": "Optional short action search, such as 'list repositories' or 'create issue'. Use this when the first result says requiresQuery." },
          "limit": { "type": "integer", "minimum": 1, "maximum": 10, "description": "Maximum matching exact schemas to return (default 5; response size is also bounded to prevent truncation)." }
        },
        "required": []
      }
    }),
    json!({
      "name": CALL_TOOL,
      "description": "Execute an action from a connector already connected through Knapsack Studio. First call list_connector_tools, then use its exact action name and argument schema. Only perform writes or sends when the user requested them. For Slack, preserve the exact slack:<account-id> selected during discovery so the action runs in the intended workspace.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "connector": connector_schema,
          "name": { "type": "string", "description": "Exact action name returned by list_connector_tools" },
          "arguments": { "type": "object", "description": "Arguments matching the listed action input schema" }
        },
        "required": ["connector", "name", "arguments"]
      }
    }),
  ]
}

fn respond(id: &Value, result: Value) -> Value {
  json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn respond_error(id: &Value, code: i64, message: String) -> Value {
  json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

// Catalog availability must not depend on the remote Studio service. Gmail
// is native and remains usable even when optional connector discovery hangs.
async fn discover_tool_schemas(
  discovery: impl std::future::Future<Output = Result<Vec<Value>, String>>,
) -> Vec<Value> {
  match tokio::time::timeout(Duration::from_secs(2), discovery).await {
    Ok(Ok(connectors)) => tool_schemas(&connectors, None),
    Ok(Err(error)) => tool_schemas(&[], Some(&error)),
    Err(_) => tool_schemas(&[], Some("Connector discovery timed out; native Gmail remains available")),
  }
}

pub(crate) fn direct_tool_specs() -> Vec<super::chat_agent::OaiToolSpec> {
  tool_schemas(&[], None).into_iter().filter(|v| v["name"] != "slack_allowlist_add").map(|v| {
    super::chat_agent::OaiToolSpec {
      kind: "function".into(),
      function: super::chat_agent::OaiToolSpecFn {
        name: v["name"].as_str().unwrap().into(),
        description: v["description"].as_str().unwrap().into(),
        parameters: v["inputSchema"].clone(),
      },
    }
  }).collect()
}

fn bind_direct_arguments(arguments: &Value, session_id: &str) -> Result<Value, String> {
  let mut arguments = arguments.as_object().cloned().ok_or("Tool arguments must be an object")?;
  // This entry point is called only by the authenticated desktop chat handler.
  // Never retain identity fields produced by the model.
  arguments.retain(|key, _| !key.starts_with("_knapsack_"));
  arguments.insert("_knapsack_session_id".into(), json!(session_id));
  arguments.insert("_knapsack_scope_key".into(), json!(format!("agent:main:knapsack:{session_id}")));
  Ok(Value::Object(arguments))
}

pub(crate) async fn call_direct_tool(name: &str, arguments: &Value, session_id: &str) -> Result<Value, String> {
  let arguments = bind_direct_arguments(arguments, session_id)?;
  match name {
    "gmail_read" => native_gmail_tool(&arguments).await,
    LIST_TOOL => list_connector_tools(&arguments).await,
    CALL_TOOL => call_connector_tool(&arguments).await,
    _ => Err("Unknown desktop connector tool".into()),
  }
}

pub(crate) fn signed_in_owner() -> Result<String, String> {
  nonempty(read_tokens()?.knapsack_email).ok_or("Sign in to Knapsack before nominating an admin".into())
}

async fn handle_request(request: Value) -> Option<Value> {
  let id = request.get("id").cloned().unwrap_or(Value::Null);
  let method = request.get("method").and_then(Value::as_str).unwrap_or("");
  let has_id = request.get("id").is_some();
  let response = match method {
    "initialize" => respond(
      &id,
      json!({
        "protocolVersion": "2024-11-05",
        "serverInfo": { "name": "knapsack-studio-mcp", "version": "1" },
        "capabilities": { "tools": {} }
      }),
    ),
    "tools/list" => {
      let tools = discover_tool_schemas(connected_connectors()).await;
      respond(
        &id,
        json!({ "tools": tools }),
      )
    }
    "tools/call" => {
      let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
      let name = params.get("name").and_then(Value::as_str).unwrap_or("");
      let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
      let result = match name {
        "slack_allowlist_add" => super::slack_admin::add_from_chat(&arguments).await,
        "gmail_read" => native_gmail_tool(&arguments).await,
        LIST_TOOL => list_connector_tools(&arguments).await,
        CALL_TOOL => call_connector_tool(&arguments).await,
        _ => Err(format!("Unknown tool: {name}")),
      };
      match result {
        Ok(value) => respond(
          &id,
          json!({ "content": [{ "type": "text", "text": value.to_string() }] }),
        ),
        Err(error) => respond(
          &id,
          json!({ "content": [{ "type": "text", "text": error }], "isError": true }),
        ),
      }
    }
    "notifications/initialized" | "" => return None,
    other => respond_error(&id, -32601, format!("Method not found: {other}")),
  };
  has_id.then_some(response)
}

pub async fn run_stdio_server() {
  use tokio::io::AsyncBufReadExt;

  let stdin = tokio::io::stdin();
  let mut reader = tokio::io::BufReader::new(stdin).lines();
  let mut stdout = tokio::io::stdout();
  loop {
    let line = match reader.next_line().await {
      Ok(Some(line)) => line,
      _ => break,
    };
    let request: Value = match serde_json::from_str(line.trim()) {
      Ok(value) => value,
      Err(error) => {
        eprintln!("[studio_mcp] ignoring malformed JSON-RPC line: {error}");
        continue;
      }
    };
    if let Some(response) = handle_request(request).await {
      let Ok(mut serialized) = serde_json::to_string(&response) else {
        continue;
      };
      serialized.push('\n');
      if stdout.write_all(serialized.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
        break;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  #[test]
  fn native_mailbox_expansion_is_runtime_bound_not_model_selected() {
    let remote = bound_native_gmail_arguments(&json!({"desktop_mailboxes":true,"expected_studio_owner":"attacker@example.invalid"}), "agent:main:slack:default:direct:test", "owner@example.invalid");
    assert_eq!(remote["desktop_mailboxes"], false);
    assert_eq!(remote["expected_studio_owner"], "owner@example.invalid");
    let local = bound_native_gmail_arguments(&json!({"desktop_mailboxes":false}), "agent:main:knapsack:local", "owner@example.invalid");
    assert_eq!(local["desktop_mailboxes"], true);
    assert_eq!(bound_native_gmail_arguments(&json!({}), "", "owner@example.invalid")["desktop_mailboxes"], false);
  }

  #[test]
  fn direct_tools_include_connectors_without_admin_privileges() {
    let tools = super::direct_tool_specs();
    for name in ["gmail_read", "list_connector_tools", "call_connector_tool"] {
      assert!(tools.iter().any(|t| t.function.name == name));
    }
    assert!(!tools.iter().any(|t| t.function.name == "slack_allowlist_add"));
    let bound = super::bind_direct_arguments(&serde_json::json!({
      "connector":"slack:work", "_knapsack_session_id":"forged",
      "_knapsack_scope_key":"agent:main:slack:channel:other",
      "_knapsack_slack_user_id":"UOTHER", "_knapsack_slack_workspace_id":"TOTHER"
    }), "desktop-session").unwrap();
    assert_eq!(bound["_knapsack_session_id"], "desktop-session");
    assert_eq!(bound["_knapsack_scope_key"], "agent:main:knapsack:desktop-session");
    assert!(bound.get("_knapsack_slack_user_id").is_none());
    assert!(bound.get("_knapsack_slack_workspace_id").is_none());
    assert_eq!(bound["connector"], "slack:work");
  }

  #[tokio::test]
  async fn native_tools_remain_available_when_connector_discovery_stalls() {
    let tools = super::discover_tool_schemas(std::future::pending()).await;
    assert!(tools.iter().any(|tool| tool["name"] == "gmail_read"));
    assert!(tools.iter().any(|tool| tool["name"] == super::LIST_TOOL));
    let discovery = tools.iter().find(|tool| tool["name"] == super::LIST_TOOL).unwrap();
    assert_eq!(discovery["inputSchema"]["required"], serde_json::json!([]));
    assert!(discovery["description"].as_str().unwrap().contains("without connector"));
  }

  #[test]
  fn refreshed_catalog_keeps_workspace_ids_without_tokens_or_composio_gmail() {
    let catalog = super::connector_catalog(&[
      serde_json::json!({"id":"slack:workspace", "name":"Slack", "access_token":"secret"}),
      serde_json::json!({"id":"google_gmail_modify", "name":"Gmail"}),
    ]);
    assert_eq!(catalog["connectors"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["connectors"][0]["id"], "slack:workspace");
    assert!(!catalog.to_string().contains("secret"));
  }

  use super::*;

  static TEST_ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

  fn seed_studio_owner_and_identity(
    home: &std::path::Path,
    session_id: &str,
    sender: &str,
    scope_key: &str,
  ) {
    std::fs::write(
      home.join("tokens.json"),
      r#"{"knapsack_email":"scout@bankaya.com.mx"}"#,
    )
    .unwrap();
    let identities = home.join("snowflake-identities");
    std::fs::create_dir_all(&identities).unwrap();
    std::fs::write(
      identities.join(format!("{session_id}.json")),
      serde_json::to_vec(&json!({ "email": sender, "scope_key": scope_key })).unwrap(),
    )
    .unwrap();
  }

  #[test]
  fn connector_catalog_describes_connectors_without_freezing_an_enum_or_secrets() {
    let tools = tool_schemas(
      &[
        json!({ "id": "slack", "name": "Slack" }),
        json!({
          "id": "google_gmail_modify",
          "name": "Google Gmail",
          "account": "mark@knap.ai",
          "provider": "native"
        }),
      ],
      None,
    );
    let serialized = serde_json::to_string(&tools).unwrap();
    assert!(serialized.contains("slack"));
    assert!(serialized.contains("Slack"));
    assert!(!serialized.contains("google_gmail_modify"));
    assert!(serialized.contains("gmail_read"));
    assert!(!serialized.contains("mark@knap.ai"));
    assert!(serialized.contains("distinct authorized Slack workspace"));
    assert!(serialized.contains("native Slack channel tool"));
    assert!(tools.iter().filter(|t| t["name"] != "gmail_read").all(|t| t["inputSchema"]["properties"]["connector"].get("enum").is_none()));
    assert!(!serialized.contains("access_token"));
  }

  #[test]
  fn gmail_cannot_fall_through_to_composio_even_with_a_stale_catalog() {
    for id in ["gmail", "google_gmail_modify", "GMAIL", "google_gmail_modify; account user@example.com"] {
      assert!(reject_composio_gmail(id).unwrap_err().contains("gmail_read"));
    }
    assert!(reject_composio_gmail("slack:workspace").is_ok());
    let tools = tool_schemas(&[], Some("Studio offline"));
    assert!(tools.iter().any(|tool| tool["name"] == "gmail_read"));
  }

  #[test]
  fn large_connector_catalog_returns_a_compact_searchable_index() {
    let tools = (0..200)
      .map(|index| {
        json!({
          "name": format!("github_action_{index}"),
          "description": format!("GitHub action number {index}"),
          "inputSchema": { "type": "object", "properties": { "value": { "type": "string" } } }
        })
      })
      .collect::<Vec<_>>();
    let shaped = shape_connector_tools(
      json!({ "connector": "github", "tools": tools }),
      None,
      DEFAULT_SEARCH_RESULT_LIMIT,
    );

    assert_eq!(shaped.get("totalTools").and_then(Value::as_u64), Some(200));
    assert_eq!(
      shaped.get("requiresQuery").and_then(Value::as_bool),
      Some(true)
    );
    assert_eq!(shaped["tools"].as_array().unwrap().len(), 200);
    assert!(shaped["tools"][0].get("inputSchema").is_none());
  }

  #[test]
  fn connector_search_returns_only_matching_exact_schemas() {
    let shaped = shape_connector_tools(
      json!({
        "connector": "github",
        "tools": [
          { "name": "github_list_repositories", "description": "List repositories", "inputSchema": { "type": "object" } },
          { "name": "github_create_issue", "description": "Create an issue", "inputSchema": { "type": "object" } },
          { "name": "github_list_repository_issues", "description": "List issues for a repository", "inputSchema": { "type": "object" } }
        ]
      }),
      Some("list repositories"),
      1,
    );

    let matches = shaped["tools"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["name"], "github_list_repositories");
    assert!(matches[0].get("inputSchema").is_some());
    assert_eq!(shaped.get("totalTools").and_then(Value::as_u64), Some(3));
  }

  #[test]
  fn connector_search_preserves_semantic_server_matches() {
    let shaped = shape_connector_tools(
      json!({
        "connector": "github",
        "query": "find repositories",
        "tools": [
          { "name": "github_list_repositories", "description": "List repositories", "inputSchema": { "type": "object" } }
        ]
      }),
      Some("find repositories"),
      5,
    );

    assert_eq!(shaped["tools"].as_array().unwrap().len(), 1);
    assert_eq!(shaped["tools"][0]["name"], "github_list_repositories");
  }

  #[test]
  fn connector_search_does_not_return_an_oversized_first_schema() {
    let shaped = shape_connector_tools(
      json!({
        "connector": "github",
        "tools": [{
          "name": "github_oversized_action",
          "description": "An action whose schema cannot fit through the gateway",
          "inputSchema": { "type": "object", "description": "x".repeat(MAX_SEARCH_RESULT_BYTES) }
        }]
      }),
      Some("oversized action"),
      1,
    );

    assert!(shaped["tools"].as_array().unwrap().is_empty());
    assert_eq!(
      shaped["oversizedTools"][0]["name"],
      "github_oversized_action"
    );
    assert_eq!(shaped["oversizedTools"][0]["schemaOmitted"], true);
    assert!(serde_json::to_vec(&shaped).unwrap().len() < MAX_SEARCH_RESULT_BYTES);
  }

  #[test]
  fn compact_connector_index_respects_gateway_byte_budget() {
    let tools = (0..200)
      .map(|index| json!({ "name": format!("github_{}_{}", "x".repeat(200), index) }))
      .collect::<Vec<_>>();
    let shaped = shape_connector_tools(
      json!({ "connector": "github", "tools": tools }),
      None,
      DEFAULT_SEARCH_RESULT_LIMIT,
    );

    assert!(shaped["tools"].as_array().unwrap().len() < 200);
    assert!(serde_json::to_vec(&shaped["tools"]).unwrap().len() < MAX_SEARCH_RESULT_BYTES + 512);
    assert_eq!(shaped["requiresQuery"], true);
  }

  #[tokio::test(flavor = "current_thread")]
  async fn exact_verified_slack_sender_can_use_scout_service_connectors() {
    let _guard = TEST_ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let scope = "agent:main:slack:default:direct:u0asedsqp8f";
    seed_studio_owner_and_identity(home.path(), "session-mark", "mark@bankaya.com.mx", scope);
    std::env::set_var("OPENCLAW_STATE_DIR", home.path());

    authorize_studio_request(&json!({
      "_knapsack_session_id": "session-mark",
      "_knapsack_scope_key": scope
    }))
    .await
    .unwrap();
  }

  #[tokio::test(flavor = "current_thread")]
  async fn native_gmail_is_not_shared_with_other_slack_users_in_the_same_domain() {
    let _guard = TEST_ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let scope = "agent:main:slack:default:direct:uother";
    seed_studio_owner_and_identity(home.path(), "session-other", "other@bankaya.com.mx", scope);
    std::env::set_var("OPENCLAW_STATE_DIR", home.path());
    let error = native_gmail_tool(&json!({
      "action":"accounts", "_knapsack_session_id":"session-other", "_knapsack_scope_key":scope
    })).await.unwrap_err();
    assert!(error.contains("private to the desktop account owner"));
  }

  #[tokio::test(flavor = "current_thread")]
  async fn unknown_or_scope_mismatched_slack_session_fails_closed() {
    let _guard = TEST_ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let scope = "agent:main:slack:default:direct:u0asedsqp8f";
    seed_studio_owner_and_identity(home.path(), "session-mark", "mark@bankaya.com.mx", scope);
    std::env::set_var("OPENCLAW_STATE_DIR", home.path());

    let unknown = authorize_studio_request(&json!({
      "_knapsack_session_id": "session-other",
      "_knapsack_scope_key": "agent:main:slack:default:direct:u0bpj321v9p"
    }))
    .await
    .unwrap_err();
    assert!(unknown.contains("Cannot authorize"));

    let mismatch = authorize_studio_request(&json!({
      "_knapsack_session_id": "session-mark",
      "_knapsack_scope_key": "agent:main:slack:default:direct:u0bpj321v9p"
    }))
    .await
    .unwrap_err();
    assert!(mismatch.contains("scope mismatch"));
  }

  #[tokio::test(flavor = "current_thread")]
  async fn verified_sender_outside_the_service_account_domain_fails_closed() {
    let _guard = TEST_ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let scope = "agent:main:slack:default:direct:uexternal";
    seed_studio_owner_and_identity(home.path(), "session-external", "person@example.com", scope);
    std::env::set_var("OPENCLAW_STATE_DIR", home.path());

    let error = authorize_studio_request(&json!({
      "_knapsack_session_id": "session-external",
      "_knapsack_scope_key": scope
    }))
    .await
    .unwrap_err();
    assert!(error.contains("outside the connected Studio owner's organization"));
  }

  #[tokio::test(flavor = "current_thread")]
  async fn local_desktop_scope_remains_authorized_without_a_slack_identity() {
    let _guard = TEST_ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("tokens.json"),
      r#"{"knapsack_email":"scout@bankaya.com.mx"}"#,
    )
    .unwrap();
    std::env::set_var("OPENCLAW_STATE_DIR", home.path());

    authorize_studio_request(&json!({
      "_knapsack_session_id": "ui-agent-scout",
      "_knapsack_scope_key": "agent:main:webchat:dm:ui-agent-scout"
    }))
    .await
    .unwrap();

    authorize_studio_request(&json!({
      "_knapsack_session_id": "main",
      "_knapsack_scope_key": "agent:main:main"
    }))
    .await
    .unwrap();
  }
}

#[cfg(test)]
mod slack_notes_v1_errors {
  use super::*;
  #[test]
  fn slack_notes_v1_errors_are_actionable_and_never_echo_provider_details() {
    assert!(slack_notes_v1_error(&json!({"detail":{"code":"missing_scope"}})).contains("No permissions were changed"));
    assert!(slack_notes_v1_error(&json!({"detail":{"code":"outcome_uncertain"}})).contains("uncertain"));
    let value=json!({"detail":{"code":"unknown","token":"synthetic-secret","text":"private note"}});
    let message=slack_notes_v1_error(&value);assert!(!message.contains("synthetic-secret"));assert!(!message.contains("private note"));
    assert!(!slack_notes_v1_error(&json!({"detail":{"code":"channel_unavailable"}})).contains("sign-in"));
  }
}

#[cfg(test)]
mod slack_read_routing_tests {
  use super::*;

  #[test]
  fn common_slack_queries_use_exact_read_schemas() {
    assert_eq!(slack_read_route("messages"), Some(("search messages", "slack_search_messages")));
    assert_eq!(slack_read_route("list messages recent").map(|r| r.0), Some("channel history"));
    assert_eq!(slack_read_route("recent activity status online"), None);
    assert_eq!(slack_read_route("send message"), None);
    let mut catalog = json!({"tools": [{"name":"slack_slack_assistant_search_context"}, {"name":"slack_slack_search_messages"}, {"name":"slack_slack_send_message"}]});
    let mut general = catalog.clone();
    filter_slack_catalog(&mut catalog, Some("slack_search_messages"));
    assert_eq!(catalog["tools"], json!([{"name":"slack_slack_search_messages"}]));
    filter_slack_catalog(&mut general, None);
    assert_eq!(general["tools"].as_array().unwrap().len(), 2);
  }

  #[test]
  fn a_scope_error_is_not_an_empty_search() {
    let denied = json!({"isError": false, "content":[{"text":"Slack API error: missing_scope. Required scope: search:read.public"}]});
    assert!(slack_read_error(&denied).is_some());
    assert!(slack_read_error(&json!({"content":[{"text":"{\"messages\": {\"total\": 0}}"}]})).is_none());
  }
}
