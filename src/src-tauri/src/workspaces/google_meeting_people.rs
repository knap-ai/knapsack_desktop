//! Mock-only first-party read contract; no HTTP client, credential URL or route.
//! A future transport must pin Google origins, use Authorization headers and deny
//! redirects. Effective UserInfo + primary calendar/event reads use one token.
use super::{
  owned_people,
  people_service::{self, BackendSession, CurrentGrantVerifier, GrantLease, Occurrence},
};
use crate::db::models::workspace::Workspace;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
const DENIED: &str = "Google meeting authority unavailable. Nothing was changed.";
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GoogleRead {
  UserInfo,
  PrimaryCalendar,
  Event { calendar: String, event: String },
}
impl GoogleRead {
  pub(crate) fn origin(&self) -> &'static str {
    match self {
      Self::UserInfo => "https://openidconnect.googleapis.com",
      _ => "https://www.googleapis.com",
    }
  }
}
#[derive(Clone, Deserialize)]
pub(crate) struct UserInfo {
  pub subject: String,
  pub email: String,
  pub verified: bool,
}
#[derive(Clone, Deserialize)]
pub(crate) struct CalendarIdentity {
  pub id: String,
  pub primary: bool,
}
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct RecurringOccurrence {
  pub series: String,
  pub original_start: i64,
}
#[derive(Clone, Deserialize)]
pub(crate) struct EventProof {
  pub id: String,
  pub start: i64,
  pub recurring: Option<RecurringOccurrence>,
  pub confirmed: bool,
  pub attendees_omitted: bool,
  pub participants: Vec<Participant>,
}
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Participant {
  #[serde(default)]
  pub resource: bool,
  pub email: String,
  pub name: Option<String>,
}
pub(crate) enum GoogleResponse {
  User(UserInfo),
  Calendar(CalendarIdentity),
  Event(EventProof),
}
/// Native-only binding for an issuer-validated Calendar access grant. No raw refresh credential.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CalendarGrantContext {
  owner_id: i64,
  owner_uuid: String,
  profile_binding: String,
  connection_id: u64,
  generation: i64,
  calendar_account: String,
  refresh_binding: String,
}
/// Intentionally non-Debug/non-Serialize. No production constructor until issuance
/// lineage and restore-proof epoch are supplied by the native OAuth authority.
pub(crate) struct CalendarAccess {
  context: CalendarGrantContext,
  subject: String,
  access_token: String,
  deadline: Instant,
}
impl CalendarAccess {
  fn current(&self, context: &CalendarGrantContext) -> Result<(), String> {
    if &self.context != context
      || self.subject.is_empty()
      || self.subject.len() > 255
      || !self.subject.is_ascii()
      || self.access_token.is_empty()
      || Instant::now() >= self.deadline
    {
      return Err(DENIED.into());
    }
    Ok(())
  }
  #[cfg(test)]
  pub(crate) fn synthetic(context: &CalendarGrantContext) -> Self {
    Self {
      context: context.clone(),
      subject: "synthetic-sub".into(),
      access_token: "synthetic-calendar-access".into(),
      deadline: Instant::now() + Duration::from_secs(2),
    }
  }
}
pub(crate) trait GoogleReads {
  /// Default refuses legacy refresh-token storage; UserInfo alone is not issuance lineage.
  fn calendar_access(&self, _: &CalendarGrantContext) -> Result<CalendarAccess, String> {
    Err(DENIED.into())
  }
  fn read(&self, endpoint: GoogleRead, bearer: &str) -> Result<GoogleResponse, String>;
}
/// Explicit additive migration only; never invoked by a read or startup.
/// Tombstones retain generation across delete/reinsert, including token ABA.
pub(crate) fn initialize_generations(c: &Connection) -> Result<(), String> {
  let exists: bool = c
    .query_row(
      "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='people_grant_generations')",
      [],
      |r| r.get(0),
    )
    .map_err(|_| DENIED)?;
  if exists {
    return generation_schema(c);
  }
  let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
    .map_err(|_| DENIED)?;
  tx.execute_batch("CREATE TABLE IF NOT EXISTS people_grant_generations(id INTEGER PRIMARY KEY,generation INTEGER NOT NULL CHECK(generation>0));
 INSERT OR IGNORE INTO people_grant_generations SELECT id,1 FROM user_connections;
 CREATE TRIGGER IF NOT EXISTS people_grant_insert AFTER INSERT ON user_connections BEGIN INSERT INTO people_grant_generations VALUES(NEW.id,1) ON CONFLICT(id) DO UPDATE SET generation=generation+1; END;
 CREATE TRIGGER IF NOT EXISTS people_grant_update AFTER UPDATE ON user_connections BEGIN INSERT INTO people_grant_generations VALUES(NEW.id,1) ON CONFLICT(id) DO UPDATE SET generation=generation+1; END;
 CREATE TRIGGER IF NOT EXISTS people_grant_delete AFTER DELETE ON user_connections BEGIN INSERT INTO people_grant_generations VALUES(OLD.id,1) ON CONFLICT(id) DO UPDATE SET generation=generation+1; END;
 CREATE TRIGGER IF NOT EXISTS people_provider_insert AFTER INSERT ON connections BEGIN UPDATE people_grant_generations SET generation=generation+1 WHERE id IN(SELECT id FROM user_connections WHERE connection_id=NEW.id); END;
 CREATE TRIGGER IF NOT EXISTS people_owner_insert AFTER INSERT ON users BEGIN UPDATE people_grant_generations SET generation=generation+1 WHERE id IN(SELECT id FROM user_connections WHERE user_id=NEW.id); END;
 CREATE TRIGGER IF NOT EXISTS people_owner_update AFTER UPDATE ON users BEGIN UPDATE people_grant_generations SET generation=generation+1 WHERE id IN(SELECT id FROM user_connections WHERE user_id=OLD.id OR user_id=NEW.id); END;
 CREATE TRIGGER IF NOT EXISTS people_owner_delete AFTER DELETE ON users BEGIN UPDATE people_grant_generations SET generation=generation+1 WHERE id IN(SELECT id FROM user_connections WHERE user_id=OLD.id); END;
 CREATE TRIGGER IF NOT EXISTS people_provider_update AFTER UPDATE ON connections BEGIN UPDATE people_grant_generations SET generation=generation+1 WHERE id IN(SELECT id FROM user_connections WHERE connection_id=OLD.id); END;
 CREATE TRIGGER IF NOT EXISTS people_provider_delete AFTER DELETE ON connections BEGIN UPDATE people_grant_generations SET generation=generation+1 WHERE id IN(SELECT id FROM user_connections WHERE connection_id=OLD.id); END;
 ").map_err(|_|DENIED)?;
  tx.commit().map_err(|_| DENIED.into())
}
fn normalize(v: &str) -> Result<String, String> {
  let v = v.trim().to_lowercase();
  let Some((a, b)) = v.split_once('@') else {
    return Err(DENIED.into());
  };
  if a.is_empty()
    || b.is_empty()
    || v.matches('@').count() != 1
    || v.chars().any(char::is_whitespace)
  {
    return Err(DENIED.into());
  }
  Ok(v)
}
fn participants(items: Vec<Participant>) -> Result<Vec<Participant>, String> {
  let mut result = Vec::new();
  let mut seen = std::collections::HashSet::new();
  for mut p in items {
    if p.resource {
      return Err(DENIED.into());
    }
    p.email = normalize(&p.email)?;
    if !seen.insert(p.email.clone()) {
      return Err(DENIED.into());
    }
    p.name = p
      .name
      .map(|n| n.trim().to_string())
      .filter(|n| !n.is_empty());
    result.push(p)
  }
  result.sort();
  Ok(result)
}
struct Binding {
  context: CalendarGrantContext,
  generation: i64,
  stamp: String,
}
fn generation_schema(c: &Connection) -> Result<(), String> {
  let triggers:i64=c.query_row("SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name IN('people_grant_insert','people_grant_update','people_grant_delete','people_provider_update','people_provider_delete','people_provider_insert','people_owner_insert','people_owner_update','people_owner_delete') AND instr(sql,'people_grant_generations')>0",[],|r|r.get(0)).map_err(|_|DENIED)?;
  if triggers != 9 {
    return Err(DENIED.into());
  }
  Ok(())
}
fn binding(c: &Connection, session: &BackendSession, key: &Occurrence) -> Result<Binding, String> {
  session.current(c)?;
  generation_schema(c)?;
  let (token,generation,account):(String,i64,String)=c.query_row("SELECT uc.token,g.generation,uc.calendar_account_email FROM user_connections uc JOIN connections p ON p.id=uc.connection_id JOIN people_grant_generations g ON g.id=uc.id WHERE uc.id=?1 AND uc.user_id=?2 AND p.provider='google' AND p.scope='google_calendar_read'",params![key.connection_id,session.owner.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(|_|DENIED)?;
  if token.is_empty() || generation <= 0 {
    return Err(DENIED.into());
  }
  let stamp = format!(
    "{:x}",
    Sha256::digest(
      serde_json::to_vec(&(
        session.owner.id,
        key.connection_id,
        generation,
        normalize(&account)?,
        &token
      ))
      .map_err(|_| DENIED)?
    )
  );
  Ok(Binding {
    context: CalendarGrantContext {
      owner_id: session.owner.id,
      owner_uuid: session.owner.uuid.clone(),
      profile_binding: session.profile_binding(),
      connection_id: key.connection_id,
      generation,
      calendar_account: normalize(&account)?,
      refresh_binding: format!("{:x}", Sha256::digest(token.as_bytes())),
    },
    generation,
    stamp,
  })
}
#[derive(PartialEq, Eq)]
struct LocalEvidence {
  provider_event_id: String,
  recurring: Option<RecurringOccurrence>,
  revision: i64,
  roster: Vec<Participant>,
}

pub(crate) fn roster_digest(roster: &[Participant]) -> Result<String, String> {
  let bytes = serde_json::to_vec(roster).map_err(|_| DENIED)?;
  Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// Read-only consumer seam. No legacy fallback, write API, backfill, or migration.
/// Only an authoritative new ingestion writer may populate this receipt. It
/// must bind account/grant, exact occurrence, and normalized complete roster
/// in one transaction; the current application has no such writer.
fn local(
  c: &Connection,
  session: &BackendSession,
  key: &Occurrence,
  generation: i64,
) -> Result<LocalEvidence, String> {
  let (id, start, legacy_series, raw): (String, i64, Option<String>, String) = c
    .query_row(
      "SELECT event_id,start,recurrence_id,attendees_json FROM calendar_events WHERE id=?1",
      [key.event_id],
      |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .map_err(|_| DENIED)?;
  if id.is_empty() || start != key.start {
    return Err(DENIED.into());
  }
  let (series, original, revision, hash): (Option<String>, Option<i64>, i64, String) = c
    .query_row(
      "SELECT series_id, original_start, roster_revision, roster_hash FROM people_occurrence_receipts
       WHERE owner_uuid=?1 AND connection_id=?2 AND grant_generation=?3 AND event_id=?4
         AND provider_event_id=?5 AND start=?6 AND complete=1",
      params![session.owner.uuid, key.connection_id, generation, key.event_id, id, start],
      |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .map_err(|_| DENIED)?;
  let recurring = match (series, original) {
    (None, None) if legacy_series.is_none() => None,
    (Some(series), Some(original_start))
      if !series.is_empty()
        && series != id
        && legacy_series.as_deref() == Some(series.as_str()) =>
    {
      Some(RecurringOccurrence {
        series,
        original_start,
      })
    }
    _ => return Err(DENIED.into()),
  };
  let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| DENIED)?;
  let rows = value.as_array().ok_or(DENIED)?;
  if rows
    .iter()
    .any(|r| r["resource"].as_bool() == Some(true) || r["self"].as_bool() == Some(true))
  {
    return Err(DENIED.into());
  }
  let roster = participants(serde_json::from_value(value).map_err(|_| DENIED)?)?;
  if revision <= 0 || roster_digest(&roster)? != hash {
    return Err(DENIED.into());
  }
  Ok(LocalEvidence {
    provider_event_id: id,
    recurring,
    revision,
    roster,
  })
}
struct VerifiedMeeting<'a> {
  session: &'a BackendSession,
  key: Occurrence,
  account: String,
  stamp: String,
  local: LocalEvidence,
  generation: i64,
  expires_at: i64,
  deadline: Instant,
}
impl<'a> VerifiedMeeting<'a> {
  fn attest(
    c: &Connection,
    session: &'a BackendSession,
    key: &Occurrence,
    reads: &impl GoogleReads,
  ) -> Result<Self, String> {
    let account = people_service::occurrence_account(c, session, key)?;
    let before = binding(c, session, key)?;
    let evidence = local(c, session, key, before.generation)?;
    let access = reads.calendar_access(&before.context).map_err(|_| DENIED)?;
    access.current(&before.context)?;
    // A stored connection token is a refresh credential, never a resource bearer.
    session.current(c)?;
    if binding(c, session, key)?.context != before.context {
      return Err(DENIED.into());
    }
    let GoogleResponse::User(user) = reads
      .read(GoogleRead::UserInfo, &access.access_token)
      .map_err(|_| DENIED)?
    else {
      return Err(DENIED.into());
    };
    if !user.verified || user.subject != access.subject || normalize(&user.email)? != account {
      return Err(DENIED.into());
    }
    let GoogleResponse::Calendar(calendar) = reads
      .read(GoogleRead::PrimaryCalendar, &access.access_token)
      .map_err(|_| DENIED)?
    else {
      return Err(DENIED.into());
    };
    if !calendar.primary || normalize(&calendar.id)? != account {
      return Err(DENIED.into());
    }
    let GoogleResponse::Event(event) = reads
      .read(
        GoogleRead::Event {
          calendar: calendar.id,
          event: evidence.provider_event_id.clone(),
        },
        &access.access_token,
      )
      .map_err(|_| DENIED)?
    else {
      return Err(DENIED.into());
    };
    if event.id != evidence.provider_event_id
      || event.start != key.start
      || event.recurring != evidence.recurring
      || !event.confirmed
      || event.attendees_omitted
      || participants(event.participants)? != evidence.roster
    {
      return Err(DENIED.into());
    }
    access.current(&binding(c, session, key)?.context)?;
    session.current(c)?;
    if binding(c, session, key)?.stamp != before.stamp
      || local(c, session, key, before.generation)? != evidence
    {
      return Err(DENIED.into());
    }
    Ok(Self {
      session,
      key: key.clone(),
      account,
      stamp: before.stamp,
      local: evidence,
      generation: before.generation,
      expires_at: SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DENIED)?
        .as_secs() as i64
        + 2,
      deadline: std::cmp::min(access.deadline, Instant::now() + Duration::from_secs(2)),
    })
  }
}
impl CurrentGrantVerifier for VerifiedMeeting<'_> {
  fn current(
    &self,
    c: &Connection,
    owner: i64,
    id: u64,
    account: &str,
  ) -> Result<GrantLease, String> {
    if Instant::now() >= self.deadline
      || owner != self.session.owner.id
      || id != self.key.connection_id
      || account != self.account
    {
      return Err(DENIED.into());
    }
    self.session.current(c)?;
    if people_service::occurrence_account(c, self.session, &self.key)? != self.account
      || binding(c, self.session, &self.key)?.stamp != self.stamp
      || local(c, self.session, &self.key, self.generation)? != self.local
    {
      return Err(DENIED.into());
    }
    Ok(GrantLease {
      connection_id: id,
      owner_id: owner,
      account_email: account.into(),
      generation: self.generation.to_string(),
      expires_at: self.expires_at,
    })
  }
}
// The occurrence-bound proof is private and cannot be reused by another route.
pub(crate) fn save(
  c: &Connection,
  s: &BackendSession,
  k: &Occurrence,
  email: &str,
  reads: &impl GoogleReads,
) -> Result<Workspace, String> {
  let proof = VerifiedMeeting::attest(c, s, k, reads)?;
  people_service::save_from_meeting(c, s, k, email, &proof)
}
pub(crate) fn list(
  c: &Connection,
  s: &BackendSession,
  k: &Occurrence,
  reads: &impl GoogleReads,
) -> Result<Vec<Workspace>, String> {
  let proof = VerifiedMeeting::attest(c, s, k, reads)?;
  people_service::list_for_meeting(c, s, k, &proof)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CardSnapshot {
  scope_key: String,
  participants: Vec<CardPerson>,
}
#[derive(Serialize)]
pub(crate) struct CardPerson {
  email: String,
  name: Option<String>,
  person: Option<Workspace>,
}
fn scope_key(s: &BackendSession, k: &Occurrence, account: &str) -> Result<String, String> {
  serde_json::to_string(&(
    "google",
    &s.owner.uuid,
    &s.owner.email,
    k.thread_id,
    k.feed_id,
    k.event_id,
    k.start,
    k.connection_id,
    account,
  ))
  .map_err(|_| DENIED.into())
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CardSave {
  scope_key: String,
  person: Workspace,
}
pub(crate) fn save_card(
  c: &Connection,
  s: &BackendSession,
  k: &Occurrence,
  email: &str,
  reads: &impl GoogleReads,
) -> Result<CardSave, String> {
  save_card_with(c, s, k, email, reads, |operation| operation())
}
pub(crate) fn save_card_with(
  c: &Connection, s: &BackendSession, k: &Occurrence, email: &str,
  reads: &impl GoogleReads,
  during_commit: impl FnOnce(&mut dyn FnMut() -> Result<CardSave, String>) -> Result<CardSave, String>,
) -> Result<CardSave, String> {
  // All provider reads happen before acquiring the native/process fence.
  let proof = VerifiedMeeting::attest(c, s, k, reads)?;
  let mut performed = false;
  during_commit(&mut || {
    if std::mem::replace(&mut performed, true) { return Err(DENIED.into()); }
    let person = people_service::save_from_meeting(c, s, k, email, &proof)?;
    s.current(c)?;
    Ok(CardSave { scope_key: scope_key(s, k, &proof.account)?, person })
  })
}

/// Complete attested roster joined only to this owner's private saved People.
/// This is the UI DTO, not an exposed HTTP route or a global People lookup.
pub(crate) fn card(
  c: &Connection,
  s: &BackendSession,
  k: &Occurrence,
  reads: &impl GoogleReads,
) -> Result<CardSnapshot, String> {
  let proof = VerifiedMeeting::attest(c, s, k, reads)?;
  let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Deferred)
    .map_err(|_| DENIED)?;
  proof.current(&tx, s.owner.id, k.connection_id, &proof.account)?;
  let saved = owned_people::list(&tx, &s.owner)?;
  let aliases = {
    let mut q = tx
      .prepare("SELECT calendar_account_email FROM user_connections WHERE user_id=?1")
      .map_err(|_| DENIED)?;
    let rows = q
      .query_map([s.owner.id], |r| r.get::<_, String>(0))
      .map_err(|_| DENIED)?
      .collect::<rusqlite::Result<Vec<_>>>()
      .map_err(|_| DENIED)?;
    rows
  };
  let mut participants = Vec::new();
  for p in &proof.local.roster {
    if p.email == s.owner.email
      || p.email == proof.account
      || aliases
        .iter()
        .any(|a| normalize(a).ok().as_deref() == Some(&p.email))
    {
      continue;
    }
    let existing = saved
      .iter()
      .find(|w| w.entity_key.as_deref() == Some(&p.email))
      .cloned();
    participants.push(CardPerson {
      email: p.email.clone(),
      name: p.name.clone(),
      person: existing,
    });
  }
  proof.current(&tx, s.owner.id, k.connection_id, &proof.account)?;
  let result = CardSnapshot {
    scope_key: scope_key(s, k, &proof.account)?,
    participants,
  };
  tx.commit().map_err(|_| DENIED)?;
  Ok(result)
}
#[cfg(test)]
pub(crate) mod tests {
  use super::*;
  use std::cell::RefCell;
  pub(crate) struct Fixture {
    pub(crate) home: tempfile::TempDir,
    pub(crate) c: Connection,
    pub(crate) key: Occurrence,
  }
  pub(crate) fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".knapsack")).unwrap();
    std::fs::write(
      home.path().join(".knapsack/profile.dat"),
      br#"{"KN_PROFILE":{"uuid":"A","email":"a@example.invalid"}}"#,
    )
    .unwrap();
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE users(id INTEGER,uuid TEXT,email TEXT);INSERT INTO users VALUES(1,'A','a@example.invalid'),(2,'B','b@example.invalid');CREATE TABLE connections(id INTEGER,provider TEXT,scope TEXT);INSERT INTO connections VALUES(1,'google','google_calendar_read');CREATE TABLE user_connections(id INTEGER,user_id INTEGER,connection_id INTEGER,calendar_account_email TEXT,token TEXT);INSERT INTO user_connections VALUES(2,1,1,'calendar@example.invalid','synthetic-only');CREATE TABLE threads(id INTEGER,thread_type TEXT);INSERT INTO threads VALUES(10,'MEETING NOTES');CREATE TABLE feed_items(id INTEGER,deleted INTEGER);INSERT INTO feed_items VALUES(20,0);CREATE TABLE automation_runs(thread_id INTEGER,user_id INTEGER,feed_item_id INTEGER,run_params TEXT);INSERT INTO automation_runs VALUES(10,1,20,'{\"event_id\":30,\"timestamp\":1000}');CREATE TABLE calendar_events(id INTEGER,event_id TEXT,calendar_account_email TEXT,start INTEGER,attendees_json TEXT);INSERT INTO calendar_events VALUES(30,'provider-event-instance','calendar@example.invalid',1000,'[{\"email\":\"p@example.invalid\",\"name\":\"Fictional Person\"}]');").unwrap();
    owned_people::initialize(&c).unwrap();
    initialize_generations(&c).unwrap();
    // Only this synthetic fixture seeds a receipt. There is no production
    // migration or authorized ingestion writer in this checkout.
    c.execute_batch("ALTER TABLE calendar_events ADD COLUMN recurrence_id TEXT;
      UPDATE calendar_events SET recurrence_id='series-1';
      CREATE TABLE people_occurrence_receipts(owner_uuid TEXT NOT NULL, connection_id INTEGER NOT NULL,
        grant_generation INTEGER NOT NULL, event_id INTEGER NOT NULL, provider_event_id TEXT NOT NULL,
        start INTEGER NOT NULL, complete INTEGER NOT NULL, series_id TEXT, original_start INTEGER,
        roster_revision INTEGER NOT NULL, roster_hash TEXT NOT NULL,
        PRIMARY KEY(owner_uuid,connection_id,grant_generation,event_id));").unwrap();
    let roster = vec![Participant {
      email: "p@example.invalid".into(),
      name: Some("Fictional Person".into()),
      resource: false,
    }];
    c.execute(
      "INSERT INTO people_occurrence_receipts SELECT 'A',2,generation,30,'provider-event-instance',
      1000,1,'series-1',900,1,?1 FROM people_grant_generations WHERE id=2",
      [roster_digest(&roster).unwrap()],
    )
    .unwrap();
    Fixture {
      home,
      c,
      key: Occurrence {
        thread_id: 10,
        feed_id: 20,
        event_id: 30,
        start: 1000,
        connection_id: 2,
      },
    }
  }
  struct Mock<'a> {
    f: &'a Fixture,
    mode: &'static str,
    calls: RefCell<Vec<GoogleRead>>,
  }
  impl GoogleReads for Mock<'_> {
    fn calendar_access(&self, context: &CalendarGrantContext) -> Result<CalendarAccess, String> {
      if self.mode == "missing-lineage" {
        return Err(DENIED.into());
      }
      let mut access = CalendarAccess::synthetic(context);
      if self.mode == "wrong-subject" {
        access.subject = "another-subject".into()
      }
      if self.mode == "expired-access" {
        access.deadline = Instant::now() - Duration::from_secs(1)
      }
      if self.mode == "access-relink" {
        self.f.c.execute_batch("UPDATE user_connections SET token='new';UPDATE user_connections SET token='synthetic-only';").unwrap();
      }
      Ok(access)
    }
    fn read(&self, endpoint: GoogleRead, bearer: &str) -> Result<GoogleResponse, String> {
      assert_eq!(bearer, "synthetic-calendar-access");
      assert!(endpoint.origin().starts_with("https://"));
      self.calls.borrow_mut().push(endpoint.clone());
      if self.mode == "revoked" {
        return Err(DENIED.into());
      }
      match endpoint {
        GoogleRead::UserInfo => Ok(GoogleResponse::User(UserInfo {
          subject: "synthetic-sub".into(),
          email: if self.mode == "userinfo" {
            "foreign@example.invalid"
          } else {
            "calendar@example.invalid"
          }
          .into(),
          verified: self.mode != "unverified",
        })),
        GoogleRead::PrimaryCalendar => Ok(GoogleResponse::Calendar(CalendarIdentity {
          id: if self.mode == "calendar" {
            "other@example.invalid"
          } else {
            "calendar@example.invalid"
          }
          .into(),
          primary: true,
        })),
        GoogleRead::Event { calendar, event } => {
          assert_eq!(calendar, "calendar@example.invalid");
          assert_eq!(event, "provider-event-instance");
          if self.mode == "aba" {
            self.f.c.execute_batch("UPDATE user_connections SET token='new';UPDATE user_connections SET token='synthetic-only';").unwrap();
          }
          if self.mode == "owner-switch" {
            std::fs::write(
              self.f.home.path().join(".knapsack/profile.dat"),
              br#"{"KN_PROFILE":{"uuid":"B","email":"b@example.invalid"}}"#,
            )
            .unwrap();
          }
          let mut roster = vec![Participant {
            resource: self.mode == "resource",
            email: "p@example.invalid".into(),
            name: Some("Fictional Person".into()),
          }];
          if self.mode == "roster" {
            roster.push(Participant {
              resource: false,
              email: "unmatched@example.invalid".into(),
              name: None,
            })
          }
          Ok(GoogleResponse::Event(EventProof {
            id: if self.mode == "event" {
              "different-instance"
            } else {
              "provider-event-instance"
            }
            .into(),
            start: if self.mode == "time" { 1001 } else { 1000 },
            recurring: (self.mode != "missing-series").then(|| RecurringOccurrence {
              series: if self.mode == "different-series" {
                "series-2"
              } else {
                "series-1"
              }
              .into(),
              original_start: if self.mode == "different-original" {
                901
              } else {
                900
              },
            }),
            confirmed: self.mode != "cancelled",
            attendees_omitted: self.mode == "omitted",
            participants: roster,
          }))
        }
      }
    }
  }
  fn mock<'a>(f: &'a Fixture, mode: &'static str) -> Mock<'a> {
    Mock {
      f,
      mode,
      calls: RefCell::new(vec![]),
    }
  }
  fn count(f: &Fixture) -> i64 {
    f.c
      .query_row("SELECT count(*) FROM scoped_person_workspaces", [], |r| {
        r.get(0)
      })
      .unwrap()
  }
  #[test]
  fn issuance_lineage_required_and_refresh_secret_never_used_as_bearer() {
    for mode in [
      "missing-lineage",
      "wrong-subject",
      "expired-access",
      "access-relink",
    ] {
      let f = fixture();
      let session = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      let reads = mock(&f, mode);
      assert!(save(&f.c, &session, &f.key, "p@example.invalid", &reads).is_err());
      assert_eq!(count(&f), 0);
      if mode != "wrong-subject" {
        assert!(reads.calls.borrow().is_empty());
      }
    }
  }
  #[test]
  fn access_scope_does_not_survive_profile_connection_or_owner_rebinding() {
    let f = fixture();
    let session = BackendSession::from_home(f.home.path(), &f.c).unwrap();
    let context = binding(&f.c, &session, &f.key).unwrap().context;
    let access = CalendarAccess::synthetic(&context);
    for changed in [
      "owner",
      "profile",
      "connection",
      "generation",
      "account",
      "refresh",
    ] {
      let mut other = context.clone();
      match changed {
        "owner" => other.owner_id += 1,
        "profile" => other.profile_binding.push('x'),
        "connection" => other.connection_id += 1,
        "generation" => other.generation += 1,
        "account" => other.calendar_account = "foreign@example.invalid".into(),
        _ => other.refresh_binding.push('x'),
      };
      assert!(access.current(&other).is_err());
    }
  }
  #[test]
  fn same_token_first_party_reads_save_list_and_existing_noop() {
    let f = fixture();
    let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
    let m = mock(&f, "ok");
    assert!(list(&f.c, &s, &f.key, &m).unwrap().is_empty());
    let a = save(&f.c, &s, &f.key, "p@example.invalid", &m).unwrap();
    let b = save(&f.c, &s, &f.key, "P@example.invalid", &m).unwrap();
    assert_eq!(a.uuid, b.uuid);
    assert_eq!(count(&f), 1);
    assert_eq!(list(&f.c, &s, &f.key, &m).unwrap()[0].uuid, a.uuid);
    for batch in m.calls.borrow().chunks(3) {
      assert_eq!(batch[0], GoogleRead::UserInfo);
      assert_eq!(batch[1], GoogleRead::PrimaryCalendar);
      assert!(matches!(&batch[2], GoogleRead::Event { .. }));
    }
  }
  #[test]
  fn wrong_owner_microsoft_or_missing_receipt_never_read_provider() {
    for sql in [
      "UPDATE user_connections SET user_id=2",
      "UPDATE connections SET provider='microsoft'",
      "DROP TABLE people_occurrence_receipts",
      "UPDATE people_occurrence_receipts SET roster_hash='mismatch'",
      "UPDATE people_occurrence_receipts SET complete=0",
    ] {
      let f = fixture();
      let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      f.c.execute_batch(sql).unwrap();
      let m = mock(&f, "ok");
      assert!(save(&f.c, &s, &f.key, "p@example.invalid", &m).is_err());
      assert!(m.calls.borrow().is_empty());
      assert_eq!(count(&f), 0);
    }
  }
  #[test]
  fn wrong_occurrence_and_unrostered_target_never_save() {
    let f = fixture();
    let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
    let m = mock(&f, "ok");
    let mut key = f.key.clone();
    key.start += 1;
    assert!(save(&f.c, &s, &key, "p@example.invalid", &m).is_err());
    assert!(m.calls.borrow().is_empty());
    assert!(save(&f.c, &s, &f.key, "unrostered@example.invalid", &m).is_err());
    assert_eq!(count(&f), 0);
  }
  #[test]
  fn incomplete_or_wrong_remote_occurrence_roster_denies() {
    for mode in [
      "event",
      "time",
      "cancelled",
      "missing-series",
      "different-series",
      "different-original",
      "omitted",
      "roster",
      "resource",
    ] {
      let f = fixture();
      let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      assert!(save(&f.c, &s, &f.key, "p@example.invalid", &mock(&f, mode)).is_err());
      assert_eq!(count(&f), 0);
    }
  }
  #[test]
  fn userinfo_primary_calendar_and_revoked_reads_deny() {
    for mode in ["userinfo", "unverified", "calendar", "revoked"] {
      let f = fixture();
      let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      assert!(save(&f.c, &s, &f.key, "p@example.invalid", &mock(&f, mode)).is_err());
      assert_eq!(count(&f), 0);
    }
  }
  #[test]
  fn token_aba_and_profile_change_during_reads_deny() {
    for mode in ["aba", "owner-switch"] {
      let f = fixture();
      let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      assert!(save(&f.c, &s, &f.key, "p@example.invalid", &mock(&f, mode)).is_err());
      assert_eq!(count(&f), 0);
    }
  }
  #[test]
  fn mutation_rechecks_local_generation_occurrence_and_expiry() {
    for mode in [
      "token",
      "roster",
      "receipt-revision",
      "receipt-disappears",
      "expired",
    ] {
      let f = fixture();
      let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      let mut proof = VerifiedMeeting::attest(&f.c, &s, &f.key, &mock(&f, "ok")).unwrap();
      match mode {
        "token" => {
          f.c
            .execute_batch("UPDATE user_connections SET token='synthetic-only'")
            .unwrap();
        }
        "roster" => {
          f.c
            .execute_batch("UPDATE calendar_events SET attendees_json='[]'")
            .unwrap();
        }
        "receipt-revision" => {
          f.c
            .execute_batch("UPDATE people_occurrence_receipts SET roster_revision=2")
            .unwrap();
        }
        "receipt-disappears" => {
          f.c
            .execute_batch("DELETE FROM people_occurrence_receipts")
            .unwrap();
        }
        _ => proof.deadline = Instant::now() - Duration::from_secs(1),
      }
      assert!(
        people_service::save_from_meeting(&f.c, &s, &f.key, "p@example.invalid", &proof).is_err()
      );
      assert_eq!(count(&f), 0);
    }
  }
  #[test]
  fn generation_survives_delete_reinsert_and_provider_changes() {
    let f = fixture();
    let generation = || {
      f.c
        .query_row(
          "SELECT generation FROM people_grant_generations WHERE id=2",
          [],
          |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let before = generation();
    f.c.execute_batch("DELETE FROM user_connections WHERE id=2;INSERT INTO user_connections VALUES(2,1,1,'calendar@example.invalid','synthetic-only');UPDATE connections SET scope='disabled';").unwrap();
    assert_eq!(generation(), before + 3);
  }
  #[test]
  fn malformed_or_ambiguous_local_roster_never_saves() {
    for raw in [
      "[{}]",
      "[{\"email\":\"p@example.invalid\"},{\"email\":\"P@example.invalid\"}]",
      "[{\"email\":\"p@example.invalid\",\"resource\":true}]",
    ] {
      let f = fixture();
      let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
      f.c
        .execute("UPDATE calendar_events SET attendees_json=?1", [raw])
        .unwrap();
      assert!(save(&f.c, &s, &f.key, "p@example.invalid", &mock(&f, "ok")).is_err());
      assert_eq!(count(&f), 0);
    }
  }
  #[test]
  fn missing_generation_trigger_refuses_without_repair_or_reset() {
    let f = fixture();
    let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
    f.c
      .execute_batch("DROP TRIGGER people_grant_update")
      .unwrap();
    assert!(initialize_generations(&f.c).is_err());
    assert!(save(&f.c, &s, &f.key, "p@example.invalid", &mock(&f, "ok")).is_err());
    assert_eq!(count(&f), 0);
  }
  #[test]
  fn card_dto_uses_attested_roster_and_private_saved_state_only() {
    let f = fixture();
    let s = BackendSession::from_home(f.home.path(), &f.c).unwrap();
    let before = serde_json::to_value(card(&f.c, &s, &f.key, &mock(&f, "ok")).unwrap()).unwrap();
    assert_eq!(
      before["scopeKey"],
      "[\"google\",\"A\",\"a@example.invalid\",10,20,30,1000,2,\"calendar@example.invalid\"]"
    );
    assert!(before["participants"][0]["person"].is_null());
    let saved = save_card(&f.c, &s, &f.key, "p@example.invalid", &mock(&f, "ok")).unwrap();
    let p = saved.person;
    let after = serde_json::to_value(card(&f.c, &s, &f.key, &mock(&f, "ok")).unwrap()).unwrap();
    assert_eq!(after["participants"][0]["person"]["uuid"], p.uuid);
    assert_eq!(after["participants"].as_array().unwrap().len(), 1);
  }
  #[test]
  fn provider_and_owner_aba_replacements_invalidate_prior_proof() {
    for sql in [
      "INSERT OR REPLACE INTO connections VALUES(1,'microsoft','disabled');INSERT OR REPLACE INTO connections VALUES(1,'google','google_calendar_read');",
      "INSERT OR REPLACE INTO users VALUES(1,'B','b@example.invalid');INSERT OR REPLACE INTO users VALUES(1,'A','a@example.invalid');",
    ] {
      let f=fixture();
      f.c.execute_batch("CREATE UNIQUE INDEX qa_connection_ids ON connections(id);CREATE UNIQUE INDEX qa_user_ids ON users(id);").unwrap();
      let s=BackendSession::from_home(f.home.path(),&f.c).unwrap();
      let proof=VerifiedMeeting::attest(&f.c,&s,&f.key,&mock(&f,"ok")).unwrap();
      f.c.execute_batch(sql).unwrap();
      assert!(people_service::save_from_meeting(&f.c,&s,&f.key,"p@example.invalid",&proof).is_err());
      assert_eq!(count(&f),0);
    }
  }
}
