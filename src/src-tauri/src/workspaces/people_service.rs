//! Fail-closed native service boundary. No route registration or attendee control.
//! Session owner comes from backend profile, never request fields. Fresh provider
//! attestation is mandatory; unavailable authority never means cached-token consent.
use super::owned_people::{self, Owner};
use crate::db::models::workspace::Workspace;
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
  io::Read,
  path::{Path, PathBuf},
  time::{SystemTime, UNIX_EPOCH},
};
const DENIED: &str = "This meeting or People authority could not be verified. Nothing was changed.";
#[derive(Clone, PartialEq, Eq)]
struct Profile {
  uuid: String,
  email: String,
  digest: String,
  modified: SystemTime,
}
fn read_profile(home: &Path) -> Result<Profile, String> {
  let path = home.join(".knapsack/profile.dat");
  for p in [home.to_path_buf(), home.join(".knapsack"), path.clone()] {
    if std::fs::symlink_metadata(p)
      .map_err(|_| DENIED)?
      .file_type()
      .is_symlink()
    {
      return Err(DENIED.into());
    }
  }
  let mut file = std::fs::File::open(path).map_err(|_| DENIED)?;
  let metadata = file.metadata().map_err(|_| DENIED)?;
  if !metadata.is_file() || metadata.len() > 262144 {
    return Err(DENIED.into());
  }
  let mut bytes = Vec::new();
  file
    .by_ref()
    .take(262145)
    .read_to_end(&mut bytes)
    .map_err(|_| DENIED)?;
  if bytes.len() > 262144 {
    return Err(DENIED.into());
  }
  let value: Value = serde_json::from_slice(&bytes).map_err(|_| DENIED)?;
  let profile = &value["KN_PROFILE"];
  let uuid = profile["uuid"]
    .as_str()
    .filter(|s| !s.is_empty())
    .ok_or(DENIED)?
    .to_string();
  let email = profile["email"]
    .as_str()
    .filter(|s| !s.trim().is_empty())
    .ok_or(DENIED)?
    .trim()
    .to_lowercase();
  Ok(Profile {
    uuid,
    email,
    digest: format!("{:x}", Sha256::digest(&bytes)),
    modified: metadata.modified().map_err(|_| DENIED)?,
  })
}
pub(crate) struct BackendSession {
  home: PathBuf,
  profile: Profile,
  pub(super) owner: Owner,
}
impl BackendSession {
  /// Home is supplied by the native server, not an HTTP/IPC request.
  pub(crate) fn load_current(conn: &Connection) -> Result<Self, String> {
    let home = dirs::home_dir().ok_or(DENIED)?;
    Self::from_home(&home, conn)
  }
  pub(super) fn from_home(home: &Path, conn: &Connection) -> Result<Self, String> {
    let profile = read_profile(home)?;
    let owner = Owner::resolve(conn, &profile.uuid, &profile.email)?;
    Ok(Self {
      home: home.into(),
      profile,
      owner,
    })
  }
  pub(super) fn profile_binding(&self) -> String {
    // Snapshot binding only, not a durable restore-proof epoch. Never serialized.
    format!(
      "{:x}",
      Sha256::digest(format!("{}:{:?}", self.profile.digest, self.profile.modified).as_bytes())
    )
  }
  pub(super) fn current(&self, conn: &Connection) -> Result<(), String> {
    if read_profile(&self.home)? != self.profile {
      return Err(DENIED.into());
    }
    let owner = Owner::resolve(conn, &self.profile.uuid, &self.profile.email)?;
    if owner.id != self.owner.id {
      return Err(DENIED.into());
    }
    Ok(())
  }
}
#[derive(Clone)]
pub(crate) struct Occurrence {
  pub thread_id: u64,
  pub feed_id: u64,
  pub event_id: u64,
  pub start: i64,
  pub connection_id: u64,
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct GrantLease {
  pub connection_id: u64,
  pub owner_id: i64,
  pub account_email: String,
  pub generation: String,
  pub expires_at: i64,
}
pub(crate) trait CurrentGrantVerifier {
  fn current(
    &self,
    conn: &Connection,
    owner_id: i64,
    connection_id: u64,
    account: &str,
  ) -> Result<GrantLease, String>;
}
pub(crate) struct UnavailableGrantVerifier;
impl CurrentGrantVerifier for UnavailableGrantVerifier {
  fn current(&self, _: &Connection, _: i64, _: u64, _: &str) -> Result<GrantLease, String> {
    Err("Current calendar grant attestation is unavailable.".into())
  }
}
fn normalize(value: &str) -> Option<String> {
  let s = value.trim().to_lowercase();
  let (l, d) = s.split_once('@')?;
  (!l.is_empty()
    && !d.is_empty()
    && !s.chars().any(char::is_whitespace)
    && s.matches('@').count() == 1)
    .then_some(s)
}
pub(super) fn occurrence_account(
  conn: &Connection,
  session: &BackendSession,
  key: &Occurrence,
) -> Result<String, String> {
  session.current(conn)?;
  let mut query = conn
    .prepare("SELECT user_id,feed_item_id,run_params FROM automation_runs WHERE thread_id=?1")
    .map_err(|_| DENIED)?;
  let rows = query
    .query_map([key.thread_id], |r| {
      Ok((
        r.get::<_, i64>(0)?,
        r.get::<_, u64>(1)?,
        r.get::<_, String>(2)?,
      ))
    })
    .map_err(|_| DENIED)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| DENIED)?;
  if rows.len() != 1 || rows[0].0 != session.owner.id || rows[0].1 != key.feed_id {
    return Err(DENIED.into());
  }
  let params: Value = serde_json::from_str(&rows[0].2).map_err(|_| DENIED)?;
  if params["event_id"].as_u64() != Some(key.event_id)
    || params["timestamp"].as_i64() != Some(key.start)
  {
    return Err(DENIED.into());
  }
  let thread: bool = conn
    .query_row(
      "SELECT EXISTS(SELECT 1 FROM threads WHERE id=?1 AND thread_type='MEETING NOTES')",
      [key.thread_id],
      |r| r.get(0),
    )
    .map_err(|_| DENIED)?;
  let feed: bool = conn
    .query_row(
      "SELECT EXISTS(SELECT 1 FROM feed_items WHERE id=?1 AND COALESCE(deleted,0)=0)",
      [key.feed_id],
      |r| r.get(0),
    )
    .map_err(|_| DENIED)?;
  if !thread || !feed {
    return Err(DENIED.into());
  }
  let (account, start): (String, i64) = conn
    .query_row(
      "SELECT calendar_account_email,start FROM calendar_events WHERE id=?1",
      [key.event_id],
      |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(|_| DENIED)?;
  let account = normalize(&account).ok_or(DENIED)?;
  if start != key.start {
    return Err(DENIED.into());
  }
  let count:i64=conn.query_row("SELECT count(*) FROM user_connections uc JOIN connections c ON c.id=uc.connection_id WHERE uc.id=?1 AND uc.user_id=?2 AND lower(trim(uc.calendar_account_email))=?3 AND c.provider='google' AND c.scope='google_calendar_read'",params![key.connection_id,session.owner.id,account],|r|r.get(0)).map_err(|_|DENIED)?;
  if count != 1 {
    return Err(DENIED.into());
  }
  session.current(conn)?;
  Ok(account)
}
fn roster(
  conn: &Connection,
  session: &BackendSession,
  key: &Occurrence,
  grants: &impl CurrentGrantVerifier,
) -> Result<(Vec<(String, Option<String>)>, GrantLease), String> {
  let account = occurrence_account(conn, session, key)?;
  let lease = grants.current(conn, session.owner.id, key.connection_id, &account)?;
  let now = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_err(|_| DENIED)?
    .as_secs() as i64;
  if lease.owner_id != session.owner.id
    || lease.connection_id != key.connection_id
    || lease.account_email != account
    || lease.generation.is_empty()
    || lease.expires_at <= now
  {
    return Err(DENIED.into());
  }
  let aliases = {
    let mut q = conn
      .prepare("SELECT calendar_account_email FROM user_connections WHERE user_id=?1")
      .map_err(|_| DENIED)?;
    let v = q
      .query_map([session.owner.id], |r| r.get::<_, String>(0))
      .map_err(|_| DENIED)?
      .collect::<Result<Vec<_>, _>>()
      .map_err(|_| DENIED)?;
    v
  };
  let attendees: String = conn
    .query_row(
      "SELECT attendees_json FROM calendar_events WHERE id=?1",
      [key.event_id],
      |r| r.get(0),
    )
    .map_err(|_| DENIED)?;
  let value: Value = serde_json::from_str(&attendees).map_err(|_| DENIED)?;
  let array = value.as_array().ok_or(DENIED)?;
  let mut result = Vec::new();
  let mut seen = std::collections::HashSet::new();
  for item in array {
    let Some(address) = item["email"].as_str().and_then(normalize) else {
      continue;
    };
    if !seen.insert(address.clone()) {
      return Err(DENIED.into());
    }
    if address == session.profile.email
      || address == account
      || aliases
        .iter()
        .any(|x| normalize(x).as_deref() == Some(&address))
      || item["self"].as_bool() == Some(true)
    {
      continue;
    }
    let name = item["name"]
      .as_str()
      .map(str::trim)
      .filter(|x| !x.is_empty())
      .map(str::to_string);
    result.push((address, name));
  }
  session.current(conn)?;
  Ok((result, lease))
}
pub(crate) fn save_from_meeting(
  conn: &Connection,
  session: &BackendSession,
  key: &Occurrence,
  participant_email: &str,
  grants: &impl CurrentGrantVerifier,
) -> Result<Workspace, String> {
  let target = normalize(participant_email).ok_or(DENIED)?;
  let previous: std::cell::RefCell<Option<GrantLease>> = std::cell::RefCell::new(None);
  owned_people::save_attested(conn, &session.owner, |tx| {
    let (people, lease) = roster(tx, session, key, grants)?;
    let mut old = previous.borrow_mut();
    if old.as_ref().is_some_and(|prior| prior != &lease) {
      return Err(DENIED.into());
    }
    *old = Some(lease);
    let mut matches = people.into_iter().filter(|p| p.0 == target);
    let found = matches.next().ok_or(DENIED)?;
    if matches.next().is_some() {
      return Err(DENIED.into());
    }
    Ok(found)
  })
}
pub(crate) fn list_for_meeting(
  conn: &Connection,
  session: &BackendSession,
  key: &Occurrence,
  grants: &impl CurrentGrantVerifier,
) -> Result<Vec<Workspace>, String> {
  let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred).map_err(|_| DENIED)?;
  let (roster_before, lease) = roster(&tx, session, key, grants)?;
  let rows = owned_people::list(&tx, &session.owner)?
    .into_iter()
    .filter(|p| {
      roster_before
        .iter()
        .any(|r| p.entity_key.as_deref() == Some(&r.0))
    })
    .collect();
  if roster(&tx, session, key, grants)? != (roster_before, lease) {
    return Err(DENIED.into());
  }
  tx.commit().map_err(|_| DENIED)?;
  Ok(rows)
}
/// Native blocking-worker boundary: fresh provider attestation occurs before the
/// SQL write transaction. No token refresh, client owner/grant boolean or fallback.
pub(crate) fn save_current_from_meeting(
  conn: &Connection,
  key: &Occurrence,
  address: &str,
) -> Result<Workspace, String> {
  let session = BackendSession::load_current(conn)?;
  occurrence_account(conn, &session, key)?;
  let grant = super::google_people_grant::VerifiedGoogleGrant::attest_current(
    conn,
    &session,
    key.connection_id,
  )?;
  save_from_meeting(conn, &session, key, address, &grant)
}
pub(crate) fn list_current_for_meeting(
  conn: &Connection,
  key: &Occurrence,
) -> Result<Vec<Workspace>, String> {
  let session = BackendSession::load_current(conn)?;
  occurrence_account(conn, &session, key)?;
  let grant = super::google_people_grant::VerifiedGoogleGrant::attest_current(
    conn,
    &session,
    key.connection_id,
  )?;
  list_for_meeting(conn, &session, key, &grant)
}
#[cfg(test)]
mod tests {
  use super::*;
  struct Fixture {
    home: tempfile::TempDir,
    conn: Connection,
    key: Occurrence,
  }
  fn setup() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".knapsack")).unwrap();
    std::fs::write(
      home.path().join(".knapsack/profile.dat"),
      br#"{"KN_PROFILE":{"uuid":"A","email":"a@example.invalid"}}"#,
    )
    .unwrap();
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE users(id INTEGER,uuid TEXT,email TEXT);INSERT INTO users VALUES(1,'A','a@example.invalid'),(2,'B','b@example.invalid');
  CREATE TABLE threads(id INTEGER,thread_type TEXT);INSERT INTO threads VALUES(10,'MEETING NOTES');
  CREATE TABLE feed_items(id INTEGER,deleted INTEGER);INSERT INTO feed_items VALUES(20,0);
  CREATE TABLE automation_runs(thread_id INTEGER,user_id INTEGER,feed_item_id INTEGER,run_params TEXT);INSERT INTO automation_runs VALUES(10,1,20,'{\"event_id\":30,\"timestamp\":1000}');
  CREATE TABLE calendar_events(id INTEGER,calendar_account_email TEXT,start INTEGER,attendees_json TEXT);INSERT INTO calendar_events VALUES(30,'calendar@example.invalid',1000,'[{\"email\":\"p@example.invalid\",\"name\":\"Exact roster name\"},{\"email\":\"calendar@example.invalid\",\"self\":true},{\"name\":\"Unresolved\"}]');
  CREATE TABLE connections(id INTEGER,provider TEXT,scope TEXT);INSERT INTO connections VALUES(40,'google','google_calendar_read');
  CREATE TABLE user_connections(id INTEGER,user_id INTEGER,connection_id INTEGER,calendar_account_email TEXT);INSERT INTO user_connections VALUES(50,1,40,'calendar@example.invalid');
  CREATE TABLE workspaces(uuid TEXT,name TEXT,entity_key TEXT);INSERT INTO workspaces VALUES('foreign-legacy','Must not expose','p@example.invalid');
  CREATE TABLE qa_current_grants(connection_id INTEGER,owner_id INTEGER,account TEXT,generation TEXT,enabled INTEGER,expires_at INTEGER);INSERT INTO qa_current_grants VALUES(50,1,'calendar@example.invalid','grant-1',1,9223372036854775807);").unwrap();
    owned_people::initialize(&conn).unwrap();
    Fixture {
      home,
      conn,
      key: Occurrence {
        thread_id: 10,
        feed_id: 20,
        event_id: 30,
        start: 1000,
        connection_id: 50,
      },
    }
  }
  struct SyntheticGrants;
  impl CurrentGrantVerifier for SyntheticGrants {
    fn current(
      &self,
      c: &Connection,
      owner: i64,
      id: u64,
      account: &str,
    ) -> Result<GrantLease, String> {
      c.query_row("SELECT connection_id,owner_id,account,generation,expires_at FROM qa_current_grants WHERE connection_id=?1 AND owner_id=?2 AND account=?3 AND enabled=1",params![id,owner,account],|r|Ok(GrantLease{connection_id:r.get(0)?,owner_id:r.get(1)?,account_email:r.get(2)?,generation:r.get(3)?,expires_at:r.get(4)?})).map_err(|_|DENIED.into())
    }
  }
  fn count(c: &Connection) -> i64 {
    c.query_row("SELECT count(*) FROM scoped_person_workspaces", [], |r| {
      r.get(0)
    })
    .unwrap()
  }
  #[test]
  fn canonical_session_save_list_repeat_and_global_quarantine() {
    let f = setup();
    let session = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
    assert!(
      list_for_meeting(&f.conn, &session, &f.key, &SyntheticGrants)
        .unwrap()
        .is_empty()
    );
    let p = save_from_meeting(
      &f.conn,
      &session,
      &f.key,
      " P@Example.Invalid ",
      &SyntheticGrants,
    )
    .unwrap();
    let again = save_from_meeting(
      &f.conn,
      &session,
      &f.key,
      "p@example.invalid",
      &SyntheticGrants,
    )
    .unwrap();
    assert_eq!(p.uuid, again.uuid);
    assert_eq!(p.name, "Exact roster name");
    let list = list_for_meeting(&f.conn, &session, &f.key, &SyntheticGrants).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].uuid, p.uuid);
    assert_ne!(p.uuid, "foreign-legacy");
    let global: i64 = f
      .conn
      .query_row(
        "SELECT count(*) FROM workspaces WHERE uuid=?1",
        [p.uuid],
        |r| r.get(0),
      )
      .unwrap();
    assert_eq!(global, 0);
    assert_eq!(count(&f.conn), 1);
  }
  #[test]
  fn missing_current_grant_adapter_is_not_cached_token_fallback() {
    let f = setup();
    let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
    assert!(save_from_meeting(
      &f.conn,
      &s,
      &f.key,
      "p@example.invalid",
      &UnavailableGrantVerifier
    )
    .is_err());
    assert!(list_for_meeting(&f.conn, &s, &f.key, &UnavailableGrantVerifier).is_err());
    assert_eq!(count(&f.conn), 0);
  }
  #[test]
  fn wrong_account_or_changed_backend_profile_refuses() {
    let f = setup();
    let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
    std::fs::write(
      f.home.path().join(".knapsack/profile.dat"),
      br#"{"KN_PROFILE":{"uuid":"B","email":"b@example.invalid"}}"#,
    )
    .unwrap();
    assert!(save_from_meeting(&f.conn, &s, &f.key, "p@example.invalid", &SyntheticGrants).is_err());
    let b = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
    assert!(list_for_meeting(&f.conn, &b, &f.key, &SyntheticGrants).is_err());
    assert_eq!(count(&f.conn), 0);
  }
  #[test]
  fn owner_ambiguity_is_not_first_user_fallback() {
    let f = setup();
    f.conn
      .execute("INSERT INTO users VALUES(3,'A','a@example.invalid')", [])
      .unwrap();
    assert!(BackendSession::from_home(f.home.path(), &f.conn).is_err());
  }
  #[test]
  fn wrong_occurrence_feed_thread_or_connection_is_refused() {
    let f = setup();
    let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
    for key in [
      Occurrence {
        start: 1001,
        ..f.key.clone()
      },
      Occurrence {
        event_id: 31,
        ..f.key.clone()
      },
      Occurrence {
        feed_id: 21,
        ..f.key.clone()
      },
      Occurrence {
        thread_id: 11,
        ..f.key.clone()
      },
      Occurrence {
        connection_id: 51,
        ..f.key.clone()
      },
    ] {
      assert!(save_from_meeting(&f.conn, &s, &key, "p@example.invalid", &SyntheticGrants).is_err());
    }
    assert_eq!(count(&f.conn), 0);
  }
  #[test]
  fn ambiguous_run_foreign_owner_and_deleted_feed_are_denied() {
    for sql in [
      "INSERT INTO automation_runs SELECT * FROM automation_runs",
      "UPDATE automation_runs SET user_id=2",
      "UPDATE feed_items SET deleted=1",
    ] {
      let f = setup();
      let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
      f.conn.execute_batch(sql).unwrap();
      assert!(
        save_from_meeting(&f.conn, &s, &f.key, "p@example.invalid", &SyntheticGrants).is_err()
      );
      assert_eq!(count(&f.conn), 0);
    }
  }
  #[test]
  fn self_unresolved_absent_and_duplicate_roster_are_denied() {
    let f = setup();
    let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
    for address in [
      "calendar@example.invalid",
      "a@example.invalid",
      "Unresolved",
      "outside@example.invalid",
    ] {
      assert!(save_from_meeting(&f.conn, &s, &f.key, address, &SyntheticGrants).is_err());
    }
    f.conn
      .execute(
        "UPDATE calendar_events SET attendees_json=?1",
        [r#"[{"email":"p@example.invalid"},{"email":"P@example.invalid"}]"#],
      )
      .unwrap();
    assert!(list_for_meeting(&f.conn, &s, &f.key, &SyntheticGrants).is_err());
    assert_eq!(count(&f.conn), 0);
  }
  #[test]
  fn revoked_expired_or_rebound_grant_fails_closed() {
    for sql in [
      "DELETE FROM qa_current_grants",
      "UPDATE qa_current_grants SET enabled=0",
      "UPDATE qa_current_grants SET expires_at=1",
      "UPDATE qa_current_grants SET owner_id=2",
      "UPDATE user_connections SET calendar_account_email='other@example.invalid'",
      "UPDATE connections SET scope='google_profile_read'",
    ] {
      let f = setup();
      let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
      f.conn.execute_batch(sql).unwrap();
      assert!(
        save_from_meeting(&f.conn, &s, &f.key, "p@example.invalid", &SyntheticGrants).is_err()
      );
      assert_eq!(count(&f.conn), 0);
    }
  }
  struct ChangesDuringWrite {
    calls: std::cell::Cell<usize>,
    profile: Option<PathBuf>,
  }
  impl CurrentGrantVerifier for ChangesDuringWrite {
    fn current(
      &self,
      c: &Connection,
      owner: i64,
      id: u64,
      account: &str,
    ) -> Result<GrantLease, String> {
      let n = self.calls.get() + 1;
      self.calls.set(n);
      let mut lease = SyntheticGrants.current(c, owner, id, account)?;
      if n == 2 {
        if let Some(path) = &self.profile {
          std::fs::write(
            path,
            br#"{"KN_PROFILE":{"uuid":"B","email":"b@example.invalid"}}"#,
          )
          .unwrap();
        } else {
          lease.generation = "new-epoch".into();
        }
      }
      Ok(lease)
    }
  }
  #[test]
  fn account_switch_or_grant_epoch_change_before_commit_rolls_back() {
    for profile in [false, true] {
      let f = setup();
      let s = BackendSession::from_home(f.home.path(), &f.conn).unwrap();
      let grants = ChangesDuringWrite {
        calls: std::cell::Cell::new(0),
        profile: profile.then(|| f.home.path().join(".knapsack/profile.dat")),
      };
      assert!(save_from_meeting(&f.conn, &s, &f.key, "p@example.invalid", &grants).is_err());
      assert_eq!(count(&f.conn), 0);
    }
  }
  #[test]
  fn malformed_or_missing_backend_profile_is_denied() {
    let f = setup();
    let path = f.home.path().join(".knapsack/profile.dat");
    for bytes in [
      "{}",
      "not-json",
      r#"{"KN_PROFILE":{"uuid":"A","email":"b@example.invalid"}}"#,
    ] {
      std::fs::write(&path, bytes).unwrap();
      assert!(BackendSession::from_home(f.home.path(), &f.conn).is_err());
    }
    std::fs::remove_file(path).unwrap();
    assert!(BackendSession::from_home(f.home.path(), &f.conn).is_err());
  }
}
