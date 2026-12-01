//! Mock-only issuer claim validation. Production attestation is unavailable.
//! Provider contract: https://www.googleapis.com/discovery/v1/apis/oauth2/v2/rest
//! Construct/attest on a blocking worker BEFORE the SQLite write transaction.
use super::people_service::{BackendSession, CurrentGrantVerifier, GrantLease};
use rusqlite::{params, Connection};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const DENIED: &str = "Current calendar permission could not be verified. Nothing was changed.";
const CALENDAR: &str = "https://www.googleapis.com/auth/calendar.readonly";
const EMAIL: &str = "https://www.googleapis.com/auth/userinfo.email";
struct Binding {
  owner: i64,
  id: u64,
  account: String,
  token: String,
}
fn binding(conn: &Connection, owner: i64, id: u64) -> Result<Binding, String> {
  let mut q=conn.prepare("SELECT uc.user_id,uc.id,uc.calendar_account_email,uc.token FROM user_connections uc JOIN connections c ON c.id=uc.connection_id WHERE uc.id=?1 AND uc.user_id=?2 AND c.provider='google' AND c.scope='google_calendar_read'").map_err(|_|DENIED)?;
  let rows = q
    .query_map(params![id, owner], |r| {
      Ok(Binding {
        owner: r.get(0)?,
        id: r.get(1)?,
        account: r.get::<_, String>(2)?.trim().to_lowercase(),
        token: r.get(3)?,
      })
    })
    .map_err(|_| DENIED)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| DENIED)?;
  if rows.len() != 1 {
    return Err(DENIED.into());
  }
  let value = rows.into_iter().next().ok_or(DENIED)?;
  if value.account.is_empty() || value.token.trim().is_empty() {
    return Err(DENIED.into());
  }
  Ok(value)
}
fn fingerprint(value: &Binding) -> String {
  format!(
    "{:x}",
    Sha256::digest(
      serde_json::to_vec(&(value.owner, value.id, &value.account, &value.token))
        .unwrap_or_default()
    )
  )
}
pub(super) struct ProviderResponse {
  pub status: u16,
  pub body: Vec<u8>,
}
pub(super) trait TokenInfoTransport {
  fn inspect(&self, token: &str) -> Result<ProviderResponse, String>;
}
// No credential transport until an issuer-bound, credential-safe protocol is reviewed.
// Deliberately no client, URL, serialization, refresh or fallback.
pub(crate) struct GoogleTokenInfo;
impl GoogleTokenInfo {
  pub(crate) fn new() -> Result<Self, String> { Err(DENIED.into()) }
}
impl TokenInfoTransport for GoogleTokenInfo {
  fn inspect(&self, _token: &str) -> Result<ProviderResponse, String> { Err(DENIED.into()) }
}
#[derive(Deserialize)]
struct TokenInfo {
  audience: String,
  issued_to: String,
  email: String,
  verified_email: bool,
  expires_in: u64,
  scope: String,
  user_id: String,
}
pub(crate) struct VerifiedGoogleGrant {
  lease: GrantLease,
  binding: String,
  deadline: Instant,
}
impl VerifiedGoogleGrant {
  /// Client ID must be backend configuration, never a caller-supplied audience.
  pub(crate) fn attest_current(
    conn: &Connection,
    session: &BackendSession,
    id: u64,
  ) -> Result<Self, String> {
    let client = option_env!("VITE_GOOGLE_CLIENT_ID")
      .filter(|s| !s.is_empty())
      .ok_or(DENIED)?;
    Self::attest(conn, session, id, client, &GoogleTokenInfo::new()?)
  }
  fn attest(
    conn: &Connection,
    session: &BackendSession,
    id: u64,
    client: &str,
    http: &impl TokenInfoTransport,
  ) -> Result<Self, String> {
    if client.is_empty() {
      return Err(DENIED.into());
    }
    session.current(conn)?;
    let source = binding(conn, session.owner.id, id)?;
    let stamp = fingerprint(&source);
    let response = http.inspect(&source.token)?;
    if response.status != 200 || response.body.len() > 65536 {
      return Err(DENIED.into());
    }
    let info: TokenInfo = serde_json::from_slice(&response.body).map_err(|_| DENIED)?;
    let scopes = info
      .scope
      .split_ascii_whitespace()
      .collect::<std::collections::HashSet<_>>();
    if info.audience != client
      || info.issued_to != client
      || !info.verified_email
      || info.email.trim().to_lowercase() != source.account
      || info.user_id.is_empty()
      || info.expires_in < 3
      || !scopes.contains(CALENDAR)
      || !scopes.contains(EMAIL)
    {
      return Err(DENIED.into());
    }
    session.current(conn)?;
    if fingerprint(&binding(conn, session.owner.id, id)?) != stamp {
      return Err(DENIED.into());
    }
    let now = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_err(|_| DENIED)?
      .as_secs() as i64;
    // A short request-local lease, not a persistent promise that revocation cannot
    // happen after the provider response. Every operation obtains a fresh check.
    Ok(Self {
      lease: GrantLease {
        connection_id: id,
        owner_id: source.owner,
        account_email: source.account,
        generation: format!(
          "{:x}",
          Sha256::digest(format!("{}:{}:{}", stamp, info.user_id, client))
        ),
        expires_at: now + 2,
      },
      binding: stamp,
      deadline: Instant::now() + Duration::from_secs(2),
    })
  }
}
impl CurrentGrantVerifier for VerifiedGoogleGrant {
  fn current(
    &self,
    conn: &Connection,
    owner: i64,
    id: u64,
    account: &str,
  ) -> Result<GrantLease, String> {
    if Instant::now() >= self.deadline
      || owner != self.lease.owner_id
      || id != self.lease.connection_id
      || account != self.lease.account_email
      || fingerprint(&binding(conn, owner, id)?) != self.binding
    {
      return Err(DENIED.into());
    }
    Ok(self.lease.clone())
  }
}
#[cfg(test)]
mod tests {
  use super::*;
  struct FakeHttp {
    value: serde_json::Value,
    status: u16,
  }
  impl TokenInfoTransport for FakeHttp {
    fn inspect(&self, token: &str) -> Result<ProviderResponse, String> {
      assert_eq!(token, "synthetic-only");
      Ok(ProviderResponse {
        status: self.status,
        body: serde_json::to_vec(&self.value).unwrap(),
      })
    }
  }
  fn setup() -> (tempfile::TempDir, Connection, BackendSession) {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".knapsack")).unwrap();
    std::fs::write(
      home.path().join(".knapsack/profile.dat"),
      br#"{"KN_PROFILE":{"uuid":"A","email":"a@example.invalid"}}"#,
    )
    .unwrap();
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE users(id INTEGER,uuid TEXT,email TEXT);INSERT INTO users VALUES(1,'A','a@example.invalid');CREATE TABLE connections(id INTEGER,provider TEXT,scope TEXT);INSERT INTO connections VALUES(1,'google','google_calendar_read');CREATE TABLE user_connections(id INTEGER,user_id INTEGER,connection_id INTEGER,calendar_account_email TEXT,token TEXT);INSERT INTO user_connections VALUES(2,1,1,'calendar@example.invalid','synthetic-only');").unwrap();
    let session = BackendSession::from_home(home.path(), &conn).unwrap();
    (home, conn, session)
  }
  fn ok() -> FakeHttp {
    FakeHttp {
      status: 200,
      value: serde_json::json!({"audience":"client","issued_to":"client","email":"calendar@example.invalid","verified_email":true,"expires_in":3600,"scope":format!("{CALENDAR} {EMAIL}"),"user_id":"subject"}),
    }
  }
  #[test]
  fn fresh_provider_claims_and_current_exact_connection_required() {
    let (_h, c, s) = setup();
    let grant = VerifiedGoogleGrant::attest(&c, &s, 2, "client", &ok()).unwrap();
    assert!(grant.current(&c, 1, 2, "calendar@example.invalid").is_ok());
    assert!(grant.current(&c, 2, 2, "calendar@example.invalid").is_err());
    c.execute("UPDATE user_connections SET token='different'", [])
      .unwrap();
    assert!(grant.current(&c, 1, 2, "calendar@example.invalid").is_err());
  }
  #[test]
  fn revoked_insufficient_expired_foreign_or_unverified_provider_is_denied() {
    let (_h, c, s) = setup();
    for (status, key, value) in [
      (401, "email", serde_json::json!("calendar@example.invalid")),
      (200, "scope", serde_json::json!(EMAIL)),
      (200, "expires_in", serde_json::json!(0)),
      (200, "email", serde_json::json!("foreign@example.invalid")),
      (200, "verified_email", serde_json::json!(false)),
      (200, "audience", serde_json::json!("foreign-client")),
      (200, "issued_to", serde_json::json!("foreign-client")),
      (200, "user_id", serde_json::json!("")),
    ] {
      let mut http = ok();
      http.status = status;
      http.value[key] = value;
      assert!(VerifiedGoogleGrant::attest(&c, &s, 2, "client", &http).is_err());
    }
  }
  #[test]
  fn stale_lease_or_removed_connection_is_denied() {
    let (_h, c, s) = setup();
    let mut grant = VerifiedGoogleGrant::attest(&c, &s, 2, "client", &ok()).unwrap();
    grant.deadline = Instant::now();
    assert!(grant.current(&c, 1, 2, "calendar@example.invalid").is_err());
    let grant = VerifiedGoogleGrant::attest(&c, &s, 2, "client", &ok()).unwrap();
    c.execute("DELETE FROM user_connections", []).unwrap();
    assert!(grant.current(&c, 1, 2, "calendar@example.invalid").is_err());
  }
  struct OwnerSwitch {
    path: std::path::PathBuf,
  }
  impl TokenInfoTransport for OwnerSwitch {
    fn inspect(&self, _: &str) -> Result<ProviderResponse, String> {
      std::fs::write(
        &self.path,
        br#"{"KN_PROFILE":{"uuid":"B","email":"b@example.invalid"}}"#,
      )
      .unwrap();
      ok().inspect("synthetic-only")
    }
  }
  #[test]
  fn owner_switch_during_http_response_never_returns_a_lease() {
    let (h, c, s) = setup();
    let http = OwnerSwitch {
      path: h.path().join(".knapsack/profile.dat"),
    };
    assert!(VerifiedGoogleGrant::attest(&c, &s, 2, "client", &http).is_err());
  }
  #[test]
  fn production_transport_is_unavailable_without_constructing_a_client() {
    assert!(GoogleTokenInfo::new().is_err());
    assert!(GoogleTokenInfo.inspect("synthetic-only").is_err());
  }
  #[test]
  fn production_adapter_refuses_valid_local_binding_without_external_io() {
    let (_h,c,s) = setup();
    assert!(VerifiedGoogleGrant::attest_current(&c,&s,2).is_err());
    assert!(VerifiedGoogleGrant::attest(&c,&s,2,"client",&GoogleTokenInfo).is_err());
  }
}
