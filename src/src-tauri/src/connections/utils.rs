use crate::connections::google::constants::KNAPSACK_ACCESS_KEY;
use crate::db::db::get_db_conn;
use crate::db::models::connection::Connection;
use crate::db::models::user::User;
use crate::db::models::user_connection::UserConnection;
use log::error;
use reqwest::{
  header::{HeaderMap, HeaderValue, AUTHORIZATION},
  Client,
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

#[derive(Deserialize)]
struct UserUuidResponse {
  success: bool,
  error_code: Option<String>,
  message: Option<String>,
  uuid: Option<String>,
}

#[derive(Debug, Error)]
pub enum FetchUuidError {
  #[error("Network error: {0}")]
  NetworkError(String),
  #[error("Failed to parse UUID response: {0}")]
  ParseError(String),
}

pub async fn fetch_user_uuid(
  email: &str,
  refresh_internal: Option<String>,
) -> Result<String, FetchUuidError> {
  let mut user = None;
  if let Ok(found_user) = User::find_by_email(email.to_string()) {
    if let Some(existing_uuid) = found_user.uuid {
      return Ok(existing_uuid);
    } else {
      user = Some(found_user);
    }
  }

  let access_token = get_api_access_token(email, refresh_internal)
    .await
    .map_err(|e| FetchUuidError::NetworkError(format!("Failed to refresh access token: {}", e)))?;

  let mut headers = HeaderMap::new();
  headers.insert(
    AUTHORIZATION,
    HeaderValue::from_str(&format!("Bearer {}", access_token))
      .map_err(|e| FetchUuidError::NetworkError(format!("Invalid header value: {}", e)))?,
  );

  let api_server: &'static str = env!("VITE_KN_API_SERVER", "Missing VITE_KN_API_SERVER env var");
  let client = Client::new();
  let user_uuid_response = client
    .get(format!("{api_server}/api/users/"))
    .headers(headers)
    .send()
    .await
    .map_err(|err| {
      error!("Failed to fetch user UUID: {:?}", err);
      FetchUuidError::NetworkError(format!("Failed to fetch user UUID: {:?}", err))
    })?;

  let response_data: UserUuidResponse = user_uuid_response.json().await.map_err(|err| {
    error!("Failed to parse user UUID response: {:?}", err);
    FetchUuidError::ParseError(format!("Failed to parse user UUID response: {:?}", err))
  })?;

  if response_data.success {
    if let Some(uuid) = response_data.uuid {
      if let Some(mut existing_user) = user {
        existing_user.uuid = Some(uuid.clone());
        if let Err(e) = existing_user.update() {
          error!("Failed to update user UUID: {:?}", e);
        }
      }
      Ok(uuid)
    } else {
      Err(FetchUuidError::ParseError(
        "UUID not found in response".into(),
      ))
    }
  } else {
    Err(FetchUuidError::NetworkError(format!(
      "Error fetching UUID: {:?}, Message: {:?}",
      response_data.error_code, response_data.message
    )))
  }
}

/// The provider credential and Knapsack's first-party broker session are
/// separate. Only the latter is exchanged here; a rejected broker credential
/// is not evidence that Google or Microsoft revoked its authorization.
#[derive(Debug, Error, PartialEq, Eq)]
enum BrokerRefreshError {
  #[error("Knapsack account sign-in expired. Restore the matching Knapsack sign-in in Settings; saved provider connections are preserved.")]
  SignInRequired,
  #[error("Knapsack account refresh is temporarily unavailable.")]
  Temporary,
  #[error("Knapsack account refresh returned an unexpected response.")]
  InvalidResponse,
  #[error("Knapsack account sign-in changed while refreshing. Retry using the current account session.")]
  SessionChanged,
}

fn broker_claims_match(token: &str, email: &str, kind: &str) -> bool {
  use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
  let mut parts = token.split('.');
  let Some(_header) = parts.next() else { return false; };
  let Some(payload) = parts.next() else { return false; };
  if parts.next().is_none() || parts.next().is_some() { return false; }
  let Ok(raw) = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')) else { return false; };
  let Ok(claims) = serde_json::from_slice::<Value>(&raw) else { return false; };
  claims.get("sub").and_then(Value::as_str)
    .is_some_and(|owner| owner == email)
    && claims.get("type").and_then(Value::as_str) == Some(kind)
    && claims.get("exp").and_then(Value::as_u64).is_some()
    && !crate::clawd::browser::knapsack_token_is_expired(token)
}

type TokenFingerprint = [u8; 32];
fn token_fingerprint(token: &str) -> TokenFingerprint {
  use sha2::{Digest, Sha256};
  Sha256::digest(token.as_bytes()).into()
}

// No refresh tokens are retained in this process-wide gate. A definitive
// rejection opens the circuit for that exact credential until replacement;
// independent owner sessions do not share a circuit or network lock.
static BROKER_GATES: once_cell::sync::Lazy<std::sync::Mutex<std::collections::HashMap<
  TokenFingerprint, std::sync::Arc<tokio::sync::Mutex<bool>>,
>>> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn broker_gate(token: &str) -> std::sync::Arc<tokio::sync::Mutex<bool>> {
  let mut gates = BROKER_GATES.lock().unwrap_or_else(|err| err.into_inner());
  gates.entry(token_fingerprint(token))
    .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(false))).clone()
}

fn broker_rejected(token: &str) -> bool {
  let gate = broker_gate(token);
  // A refresh already in progress is not an assertion of expiry.
  let rejected = gate.try_lock().map(|value| *value).unwrap_or(false);
  rejected
}

fn studio_refresh_for_owner(email: &str, token_file: &Value) -> Option<String> {
  let owner = token_file.get("knapsack_email")?.as_str()?;
  if owner != email { return None; }
  let token = token_file.get("knapsack_refresh_token")?.as_str()?;
  // The provider dropdown can change the displayed email without changing the
  // credential. Never trust that email alone: check the JWT subject and type.
  // These are routing checks, not local signature verification. The server
  // verifies the credential before returning a new access token.
  broker_claims_match(token, email, "refresh").then(|| token.to_string())
}

fn current_studio_refresh(email: &str) -> Option<String> {
  let path = crate::clawd::service::clawdbot_home_headless().ok()?.join("tokens.json");
  let content = std::fs::read_to_string(path).ok()?;
  studio_refresh_for_owner(email, &serde_json::from_str(&content).ok()?)
}

pub(crate) struct BrokerSessionSnapshot {
  owner: String,
  row_id: u64,
  user_id: u64,
  previous_token: String,
  previous_refresh: Option<String>,
}

#[cfg(test)]
pub(crate) fn synthetic_broker_snapshot() -> BrokerSessionSnapshot {
  BrokerSessionSnapshot {owner:"owner@example.test".into(),row_id:42,user_id:1,previous_token:"synthetic".into(),previous_refresh:None}
}

pub(crate) fn broker_session_snapshot(email: &str) -> Option<BrokerSessionSnapshot> {
  // An email string is not an equivalence proof. The backend resolves user
  // identities by the exact address; fail closed on case or whitespace variants.
  let owner = User::find_by_email(email.to_string()).ok()?;
  if owner.email != email { return None; }
  let row = get_knapsack_api_connection(email.to_string()).ok()?;
  let user_id = owner.id?;
  if row.user_id != user_id { return None; }
  Some(BrokerSessionSnapshot {
    owner: email.to_string(),
    row_id: row.id?,
    user_id,
    previous_token: row.token,
    previous_refresh: row.refresh_token,
  })
}

/// Replace only a preexisting first-party session, never a provider grant.
/// Compare-and-swap prevents an older outstanding sign-in from overwriting a
/// newer credential or resurrecting a disconnected account.
pub(crate) fn restore_existing_broker_session(
  snapshot: &BrokerSessionSnapshot,
  verified_email: &str,
  refresh: &str,
) -> Result<(), String> {
  let conn = get_db_conn();
  restore_broker_row(&conn, snapshot, verified_email, refresh)
}

fn restore_broker_row(
  conn: &rusqlite::Connection,
  snapshot: &BrokerSessionSnapshot,
  verified_email: &str,
  refresh: &str,
) -> Result<(), String> {
  if snapshot.owner != verified_email
    || !broker_claims_match(refresh, &snapshot.owner, "refresh") {
    return Err("The sign-in did not match the requested Knapsack account.".into());
  }
  let changed = conn.execute(
    "UPDATE user_connections SET token = ?1, refresh_token = ?1
     WHERE id = ?2 AND token = ?3 AND refresh_token IS ?4 AND user_id = ?5
     AND connection_id IN (SELECT id FROM connections WHERE scope = ?6)
     AND user_id IN (SELECT id FROM users WHERE email COLLATE BINARY = ?7)",
    params![refresh, snapshot.row_id, snapshot.previous_token.as_str(),
      snapshot.previous_refresh.as_deref(), snapshot.user_id, KNAPSACK_ACCESS_KEY, snapshot.owner.as_str()],
  ).map_err(|_| "Could not save the restored Knapsack account sign-in.".to_string())?;
  if changed != 1 {
    return Err("This Knapsack account changed while restoring sign-in. Try again.".into());
  }
  Ok(())
}

fn broker_snapshot_is_current(conn: &rusqlite::Connection, snapshot: &BrokerSessionSnapshot) -> bool {
  conn.query_row(
    "SELECT EXISTS(SELECT 1 FROM user_connections
     WHERE id = ?1 AND token = ?2 AND refresh_token IS ?3 AND user_id = ?4
     AND connection_id IN (SELECT id FROM connections WHERE scope = ?5)
     AND user_id IN (SELECT id FROM users WHERE email COLLATE BINARY = ?6))",
    params![snapshot.row_id, snapshot.previous_token.as_str(),
      snapshot.previous_refresh.as_deref(), snapshot.user_id, KNAPSACK_ACCESS_KEY, snapshot.owner.as_str()],
    |row| row.get::<_, bool>(0),
  ).unwrap_or(false)
}

fn finish_implicit_broker_refresh(
  conn: &rusqlite::Connection,
  snapshot: &BrokerSessionSnapshot,
  email: &str,
  refresh: &str,
  studio_candidate_current: bool,
) -> Result<(), BrokerRefreshError> {
  if snapshot.owner != email || !broker_snapshot_is_current(conn, snapshot) {
    return Err(BrokerRefreshError::SessionChanged);
  }
  if snapshot.previous_refresh.as_deref() != Some(refresh) {
    if !studio_candidate_current {
      return Err(BrokerRefreshError::SessionChanged);
    }
    // A verified alternate credential is usable only if the exact existing
    // broker row can be updated. A failed CAS is a revoked/stale operation,
    // never a reason to return its access token anyway.
    restore_broker_row(conn, snapshot, email, refresh)
      .map_err(|_| BrokerRefreshError::SessionChanged)?;
  }
  Ok(())
}

fn implicit_broker_candidates(email: &str, snapshot: &BrokerSessionSnapshot) -> Vec<String> {
  let mut tokens = Vec::new();
  if let Some(token) = snapshot.previous_refresh.as_ref() {
    if broker_claims_match(token, email, "refresh") {
      tokens.push(token.clone());
    }
  }
  if let Some(token) = current_studio_refresh(email) {
    if !tokens.contains(&token) { tokens.push(token); }
  }
  // Prefer the longest-lived verified-owner candidate, preserving the
  // existing broker credential on a tie. Do not overwrite a newer sign-in
  // with an older still-valid token from a historical Studio session.
  tokens.sort_by_key(|token| std::cmp::Reverse(
    crate::clawd::browser::jwt_expiry_unix(token).unwrap_or(0)));
  tokens
}

pub(crate) fn broker_session_needs_sign_in(email: &str) -> bool {
  let Some(snapshot) = broker_session_snapshot(email) else { return false; };
  !implicit_broker_candidates(email, &snapshot).iter().any(|token| !broker_rejected(token))
}

fn broker_status(status: reqwest::StatusCode) -> BrokerRefreshError {
  if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
    BrokerRefreshError::SignInRequired
  } else if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
    BrokerRefreshError::Temporary
  } else {
    BrokerRefreshError::InvalidResponse
  }
}

async fn exchange_broker_refresh(email: &str, refresh: &str, client: &Client, api_server: &str)
  -> Result<String, BrokerRefreshError> {
  if !broker_claims_match(refresh, email, "refresh") {
    return Err(BrokerRefreshError::SignInRequired);
  }
  let gate = broker_gate(refresh);
  let mut rejected = gate.lock().await;
  if *rejected { return Err(BrokerRefreshError::SignInRequired); }
  for attempt in 0..2 {
    let result = client.get(format!("{api_server}/api/authentication/refresh/app"))
      .header("refresh-token", refresh).send().await;
    let failure = match result {
      Ok(response) if response.status().is_success() => {
        let body: Value = response.json().await.map_err(|_| BrokerRefreshError::InvalidResponse)?;
        // Match the identity returned from the server after signature validation.
        // Never hand a token belonging to another profile to a relay.
        let token = body.get("access_token").and_then(Value::as_str)
          .filter(|token| broker_claims_match(token, email, "access"))
          .ok_or(BrokerRefreshError::InvalidResponse)?;
        return Ok(token.to_string());
      }
      Ok(response) => broker_status(response.status()),
      Err(_) => BrokerRefreshError::Temporary,
    };
    if failure == BrokerRefreshError::SignInRequired { *rejected = true; }
    if failure != BrokerRefreshError::Temporary || attempt == 1 { return Err(failure); }
    tokio::time::sleep(Duration::from_millis(750)).await;
  }
  Err(BrokerRefreshError::Temporary)
}

pub async fn get_api_access_token(
  email: &str,
  refresh_internal: Option<String>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
  let api_server: &'static str = env!("VITE_KN_API_SERVER", "Missing VITE_KN_API_SERVER env var");
  let client = Client::builder().connect_timeout(Duration::from_secs(5))
    .timeout(Duration::from_secs(12)).redirect(reqwest::redirect::Policy::none()).build()?;
  let snapshot;
  let candidates = if let Some(explicit) = refresh_internal {
    // OAuth completion must use its newly supplied credential, not a stored
    // session that could mask a mismatched or rejected authorization.
    snapshot = None;
    vec![explicit]
  } else {
    snapshot = broker_session_snapshot(email);
    let row = snapshot.as_ref().ok_or(BrokerRefreshError::SignInRequired)?;
    implicit_broker_candidates(email, row)
  };
  for refresh in candidates {
    if let Some(snapshot) = snapshot.as_ref() {
      if !broker_snapshot_is_current(&get_db_conn(), snapshot) {
        return Err(Box::new(BrokerRefreshError::SessionChanged));
      }
      if snapshot.previous_refresh.as_deref() != Some(refresh.as_str())
        && current_studio_refresh(email).as_deref() != Some(refresh.as_str()) {
        return Err(Box::new(BrokerRefreshError::SessionChanged));
      }
    }
    match exchange_broker_refresh(email, &refresh, &client, api_server).await {
      Ok(access) => {
        if let Some(snapshot) = snapshot.as_ref() {
          let studio_candidate_current = current_studio_refresh(email)
            .as_deref() == Some(refresh.as_str());
          // Revalidate the exact owner/row/token on every implicit path after
          // the network await. Never return an access token from a session that
          // was removed, replaced or changed while the exchange was pending.
          finish_implicit_broker_refresh(
            &get_db_conn(), snapshot, email, &refresh, studio_candidate_current)?;
        }
        return Ok(access);
      }
      Err(BrokerRefreshError::SignInRequired) => continue,
      Err(error) => return Err(Box::new(error)),
    }
  }
  Err(Box::new(BrokerRefreshError::SignInRequired))
}

#[cfg(test)]
mod broker_refresh_tests {
  use super::*;
  use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

  fn jwt(owner: &str, kind: &str, exp: u64) -> String {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(
      &json!({"sub":owner,"type":kind,"exp":exp})).unwrap());
    format!("header.{payload}.synthetic-signature")
  }

  #[test]
  fn studio_candidate_matches_both_owner_fields_and_type() {
    let valid = jwt("owner@example.test", "refresh", u64::MAX);
    let value = json!({"knapsack_email":"owner@example.test","knapsack_refresh_token":valid});
    assert!(studio_refresh_for_owner("owner@example.test", &value).is_some());
    assert!(studio_refresh_for_owner("other@example.test", &value).is_none());
    assert!(studio_refresh_for_owner("Owner@example.test", &value).is_none());
    assert!(studio_refresh_for_owner("owner@example.test ", &value).is_none());
    let case_mismatch = json!({"knapsack_email":"Owner@example.test","knapsack_refresh_token":jwt("owner@example.test","refresh",u64::MAX)});
    assert!(studio_refresh_for_owner("owner@example.test", &case_mismatch).is_none());
    let case_subject = json!({"knapsack_email":"owner@example.test","knapsack_refresh_token":jwt("Owner@example.test","refresh",u64::MAX)});
    assert!(studio_refresh_for_owner("owner@example.test", &case_subject).is_none());
    let mislabeled = json!({"knapsack_email":"owner@example.test",
      "knapsack_refresh_token":jwt("other@example.test","refresh",u64::MAX)});
    assert!(studio_refresh_for_owner("owner@example.test", &mislabeled).is_none());
    let access = json!({"knapsack_email":"owner@example.test",
      "knapsack_refresh_token":jwt("owner@example.test","access",u64::MAX)});
    assert!(studio_refresh_for_owner("owner@example.test", &access).is_none());
  }

  #[test]
  fn expired_and_malformed_sessions_fail_closed() {
    assert!(!broker_claims_match(&jwt("owner@example.test","refresh",1),"owner@example.test","refresh"));
    assert!(!broker_claims_match("invalid", "owner@example.test","refresh"));
  }

  #[test]
  fn broker_errors_never_signal_google_or_microsoft_provider_revocation() {
    // Both existing provider refresh paths delete saved grants only on these
    // strings; a first-party error must not be confused with provider rejection.
    for reason in [BrokerRefreshError::SignInRequired, BrokerRefreshError::Temporary,
      BrokerRefreshError::InvalidResponse, BrokerRefreshError::SessionChanged] {
      let message = reason.to_string();
      assert!(!message.contains("Invalid refresh token"));
      assert!(!message.contains("invalid_grant"));
      assert!(!message.contains("401 Unauthorized"));
      assert!(!message.contains("400 Bad Request"));
    }
  }

  #[test]
  fn auth_rejection_is_distinct_from_retryable_outages() {
    assert_eq!(broker_status(reqwest::StatusCode::UNAUTHORIZED), BrokerRefreshError::SignInRequired);
    assert_eq!(broker_status(reqwest::StatusCode::FORBIDDEN), BrokerRefreshError::SignInRequired);
    assert_eq!(broker_status(reqwest::StatusCode::SERVICE_UNAVAILABLE), BrokerRefreshError::Temporary);
    assert_eq!(broker_status(reqwest::StatusCode::TOO_MANY_REQUESTS), BrokerRefreshError::Temporary);
    assert_eq!(broker_status(reqwest::StatusCode::BAD_REQUEST), BrokerRefreshError::InvalidResponse);
  }

  #[test]
  fn restores_only_matching_broker_row_and_rejects_stale_completion() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch("
      CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT);
      CREATE TABLE connections(id INTEGER PRIMARY KEY, scope TEXT);
      CREATE TABLE user_connections(id INTEGER PRIMARY KEY, user_id INTEGER,
          connection_id INTEGER, token TEXT, refresh_token TEXT);
      INSERT INTO users VALUES (1, 'owner@example.test'), (2, 'other@example.test');
      INSERT INTO connections VALUES (1, 'knapsack_access_key'), (2, 'google_gmail_modify');
      INSERT INTO user_connections VALUES
        (1,1,1,'old-broker','old-broker'), (2,2,1,'other-broker','other-broker'),
        (3,1,2,'provider-grant','provider-grant');").unwrap();
    let snapshot = BrokerSessionSnapshot {owner:"owner@example.test".into(),
      row_id:1,user_id:1,previous_token:"old-broker".into(), previous_refresh:Some("old-broker".into())};
    let valid = jwt("owner@example.test","refresh",u64::MAX);
    assert!(restore_broker_row(&db, &snapshot, "other@example.test", &valid).is_err());
    assert!(restore_broker_row(&db, &snapshot, "Owner@example.test", &valid).is_err());
    assert!(restore_broker_row(&db, &snapshot, "owner@example.test ", &valid).is_err());
    assert!(broker_snapshot_is_current(&db, &snapshot));
    assert!(finish_implicit_broker_refresh(&db, &snapshot, "owner@example.test", "old-broker", false).is_ok());
    assert!(matches!(finish_implicit_broker_refresh(&db, &snapshot, "owner@example.test", &valid, false),Err(BrokerRefreshError::SessionChanged)));
    assert!(restore_broker_row(&db, &snapshot, "owner@example.test",
      &jwt("other@example.test","refresh",u64::MAX)).is_err());
    finish_implicit_broker_refresh(&db, &snapshot, "owner@example.test", &valid, true).unwrap();
    assert!(restore_broker_row(&db, &snapshot, "owner@example.test", &valid).is_err());
    assert!(!broker_snapshot_is_current(&db, &snapshot));
    assert!(matches!(finish_implicit_broker_refresh(&db, &snapshot, "owner@example.test", "old-broker", false),Err(BrokerRefreshError::SessionChanged)));
    assert!(matches!(finish_implicit_broker_refresh(&db, &snapshot, "owner@example.test", &valid, true),Err(BrokerRefreshError::SessionChanged)));
    let row = |id: u64| db.query_row("SELECT token FROM user_connections WHERE id=?1",
        [id], |row| row.get::<_, String>(0)).unwrap();
    assert_eq!(row(1), valid);
    assert_eq!(row(2), "other-broker");
    assert_eq!(row(3), "provider-grant");
    let current = BrokerSessionSnapshot {owner:"owner@example.test".into(),row_id:1,user_id:1,previous_token:valid.clone(),previous_refresh:Some(valid.clone())};
    db.execute("DELETE FROM user_connections WHERE id=1",[]).unwrap();
    assert!(matches!(finish_implicit_broker_refresh(&db,&current,"owner@example.test",&valid,false),Err(BrokerRefreshError::SessionChanged)));
  }

  async fn mock_refresh_server(responses: Vec<(u16, String)>) -> (String, tokio::task::JoinHandle<usize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
      let mut count = 0;
      for (status, body) in responses {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        let reason = if status == 200 {"OK"} else if status == 401 {"Unauthorized"} else {"Unavailable"};
        let response = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        count += 1;
      }
      count
    });
    (base, server)
  }

  #[tokio::test]
  async fn broker_401_does_not_retry_and_transient_failure_retries_once() {
    let rejected = jwt("mock-rejected@example.test","refresh",u64::MAX);
    let client = Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
    let (base, server) = mock_refresh_server(vec![(401,"{}".into())]).await;
    assert!(matches!(exchange_broker_refresh("mock-rejected@example.test",&rejected,&client,&base).await,
      Err(BrokerRefreshError::SignInRequired)));
    assert_eq!(server.await.unwrap(), 1);
    // No request after definitive auth rejection, even if a caller retries.
    assert!(matches!(exchange_broker_refresh("mock-rejected@example.test",&rejected,&client,&base).await,
      Err(BrokerRefreshError::SignInRequired)));
    let owner="mock-transient@example.test";
    let refresh=jwt(owner,"refresh",u64::MAX);
    let access=jwt(owner,"access",u64::MAX);
    let (base, server) = mock_refresh_server(vec![(503,"{}".into()),(200,json!({"access_token":access}).to_string())]).await;
    assert_eq!(exchange_broker_refresh(owner,&refresh,&client,&base).await.unwrap(),access);
    assert_eq!(server.await.unwrap(),2);
  }

  #[tokio::test]
  async fn response_with_wrong_owner_is_never_used() {
    let owner="mock-owner@example.test";
    let refresh=jwt(owner,"refresh",u64::MAX);
    let (base, server) = mock_refresh_server(vec![(200,json!({"access_token":jwt("wrong@example.test","access",u64::MAX)}).to_string())]).await;
    assert!(matches!(exchange_broker_refresh(owner,&refresh,&Client::new(),&base).await,
      Err(BrokerRefreshError::InvalidResponse)));
    assert_eq!(server.await.unwrap(),1);
  }

  #[tokio::test]
  async fn rejection_circuit_is_per_credential() {
    let first = jwt("owner@example.test","refresh",u64::MAX);
    let replacement = jwt("owner@example.test","refresh",u64::MAX-1);
    *broker_gate(&first).lock().await = true;
    assert!(broker_rejected(&first));
    assert!(!broker_rejected(&replacement));
  }
}

pub fn create_knapsack_api_connection(
  user_email: String,
  refresh_internal: &str,
) -> Result<(), Box<dyn std::error::Error>> {
  let connection = Connection::find_by_scope(KNAPSACK_ACCESS_KEY.to_string())?;
  let user = User::find_by_email(user_email.clone())?;

  let mut user_conn = match get_knapsack_api_connection(user_email.clone()) {
    Ok(uc) => Some(uc),
    Err(_) => None,
  };

  if user_conn.is_none() {
    let user_connection = UserConnection {
      id: None,
      user_id: user.id.unwrap(),
      connection_id: connection.id.unwrap(),
      token: refresh_internal.to_string(),
      refresh_token: Some(refresh_internal.to_string()),
      connection: None,
      last_synced: None,
      calendar_account_email: String::new(),
    };
    user_connection.upsert();
  } else {
    let user_connection = user_conn.as_mut().unwrap();
    user_connection.token = refresh_internal.to_string();
    user_connection.refresh_token = Some(refresh_internal.to_string());
    user_connection.update();
  }

  Ok(())
}

pub fn get_knapsack_api_connection(
  user_email: String,
) -> Result<UserConnection, Box<dyn std::error::Error + Send + Sync>> {
  let user_connection =
    match UserConnection::find_by_user_email_and_scope(user_email, KNAPSACK_ACCESS_KEY.to_string())
    {
      Ok(uc) => uc,
      Err(error) => {
        return Err("Failed to find user connection".into());
      }
    };

  Ok(user_connection)
}
