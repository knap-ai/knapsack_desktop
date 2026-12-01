//! Owner-qualified People storage core. No HTTP/IPC entry point yet: callers must
//! additionally attest the active profile, exact meeting roster and current grant.
//! Never reads, claims, duplicates or deletes unattributed legacy workspaces.
use crate::db::models::workspace::Workspace;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
const BLOCKED: &str = "People ownership or storage could not be verified.";
const FORMAT: i64 = 1;
#[derive(Clone)]
pub(crate) struct Owner {
  pub(super) id: i64,
  pub(super) uuid: String,
  pub(super) email: String,
}
fn email(value: &str) -> Result<String, String> {
  let value = value.trim().to_lowercase();
  if value.is_empty() || value.chars().any(char::is_whitespace) || value.matches('@').count() != 1 {
    return Err(BLOCKED.into());
  }
  let (local, domain) = value.split_once('@').ok_or(BLOCKED)?;
  if local.is_empty() || domain.is_empty() {
    return Err(BLOCKED.into());
  }
  Ok(value)
}
impl Owner {
  pub(crate) fn resolve(
    conn: &Connection,
    uuid: &str,
    account_email: &str,
  ) -> Result<Self, String> {
    if uuid.trim().is_empty() {
      return Err(BLOCKED.into());
    }
    let account_email = email(account_email)?;
    let mut statement = conn
      .prepare("SELECT id FROM users WHERE uuid=?1 AND lower(trim(email))=?2")
      .map_err(|_| BLOCKED)?;
    let ids = statement
      .query_map(params![uuid, account_email], |row| row.get::<_, i64>(0))
      .map_err(|_| BLOCKED)?
      .collect::<Result<Vec<_>, _>>()
      .map_err(|_| BLOCKED)?;
    if ids.len() != 1 {
      return Err(BLOCKED.into());
    }
    Ok(Self {
      id: ids[0],
      uuid: uuid.into(),
      email: account_email,
    })
  }
  fn current(&self, conn: &Connection) -> Result<(), String> {
    let now = Self::resolve(conn, &self.uuid, &self.email)?;
    if now.id != self.id {
      return Err(BLOCKED.into());
    }
    Ok(())
  }
}
fn schema(conn: &Connection) -> Result<(), String> {
  let format: i64 = conn
    .query_row(
      "SELECT version FROM scoped_people_format WHERE singleton=1",
      [],
      |r| r.get(0),
    )
    .map_err(|_| BLOCKED)?;
  if format != FORMAT {
    return Err(BLOCKED.into());
  }
  Ok(())
}
/// Explicit additive migration; not called by a read or profile switch.
pub(crate) fn initialize(conn: &Connection) -> Result<(), String> {
  let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(|_| BLOCKED)?;
  let exists: bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='scoped_person_workspaces')",[],|r|r.get(0)).map_err(|_|BLOCKED)?;
  if exists {
    schema(&tx)?;
  } else {
    // A leftover/unknown format marker is not permission to repair or reset.
    let marker: bool = tx
      .query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='scoped_people_format')",
        [],
        |r| r.get(0),
      )
      .map_err(|_| BLOCKED)?;
    if marker {
      return Err(BLOCKED.into());
    }
    tx.execute_batch("CREATE TABLE scoped_people_format(singleton INTEGER PRIMARY KEY CHECK(singleton=1), version INTEGER NOT NULL); INSERT INTO scoped_people_format VALUES(1,1);
      CREATE TABLE scoped_person_workspaces(id INTEGER PRIMARY KEY, uuid TEXT NOT NULL UNIQUE, owner_id INTEGER NOT NULL, owner_uuid TEXT NOT NULL, owner_email TEXT NOT NULL, email TEXT NOT NULL, name TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE(owner_id,owner_uuid,owner_email,email));").map_err(|_|BLOCKED)?;
  }
  tx.commit().map_err(|_| BLOCKED.into())
}
fn record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Workspace> {
  Ok(Workspace {
    id: Some(row.get(0)?),
    uuid: row.get(1)?,
    name: row.get(2)?,
    description: None,
    icon: None,
    created_at: Some(row.get(4)?),
    updated_at: Some(row.get(4)?),
    documents: None,
    auto_curated: Some(0),
    entity_type: Some("person".into()),
    entity_key: Some(row.get(3)?),
    last_curated_at: None,
  })
}
/// No caller-provided identity bypass: resolve and re-attest inside the write transaction.
pub(super) fn save_attested(
  conn: &Connection,
  owner: &Owner,
  attest: impl Fn(&Connection) -> Result<(String, Option<String>), String>,
) -> Result<Workspace, String> {
  let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(|_| BLOCKED)?;
  schema(&tx)?;
  owner.current(&tx)?;
  let identity = attest(&tx)?;
  let address = email(&identity.0)?;
  if address == owner.email {
    return Err(BLOCKED.into());
  }
  let name = identity.1.as_deref();
  let uuid = uuid::Uuid::new_v4().to_string();
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_err(|_| BLOCKED)?
    .as_secs() as i64;
  // Exact roster name only; missing name remains the verified email, never guessed.
  let label = name
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .unwrap_or(&address);
  tx.execute("INSERT INTO scoped_person_workspaces(uuid,owner_id,owner_uuid,owner_email,email,name,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(owner_id,owner_uuid,owner_email,email) DO NOTHING",params![uuid,owner.id,owner.uuid,owner.email,address,label,now]).map_err(|_|BLOCKED)?;
  let person=tx.query_row("SELECT id,uuid,name,email,created_at FROM scoped_person_workspaces WHERE owner_id=?1 AND owner_uuid=?2 AND owner_email=?3 AND email=?4",params![owner.id,owner.uuid,owner.email,address],record).map_err(|_|BLOCKED)?;
  owner.current(&tx)?;
  if attest(&tx)? != identity {
    return Err(BLOCKED.into());
  }
  tx.commit().map_err(|_| BLOCKED)?;
  Ok(person)
}
#[cfg(test)]
fn save_resolved(
  conn: &Connection,
  owner: &Owner,
  address: &str,
  name: Option<&str>,
) -> Result<Workspace, String> {
  save_attested(conn, owner, |_| {
    Ok((address.to_string(), name.map(str::to_string)))
  })
}
pub(crate) fn list(conn: &Connection, owner: &Owner) -> Result<Vec<Workspace>, String> {
  schema(conn)?;
  owner.current(conn)?;
  let mut query=conn.prepare("SELECT id,uuid,name,email,created_at FROM scoped_person_workspaces WHERE owner_id=?1 AND owner_uuid=?2 AND owner_email=?3 ORDER BY id").map_err(|_|BLOCKED)?;
  let records = query
    .query_map(params![owner.id, owner.uuid, owner.email], record)
    .map_err(|_| BLOCKED)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| BLOCKED)?;
  owner.current(conn)?;
  Ok(records)
}
pub(crate) fn get(
  conn: &Connection,
  owner: &Owner,
  uuid: &str,
) -> Result<Option<Workspace>, String> {
  schema(conn)?;
  owner.current(conn)?;
  let value=conn.query_row("SELECT id,uuid,name,email,created_at FROM scoped_person_workspaces WHERE owner_id=?1 AND owner_uuid=?2 AND owner_email=?3 AND uuid=?4",params![owner.id,owner.uuid,owner.email,uuid],record).optional().map_err(|_|BLOCKED)?;
  owner.current(conn)?;
  Ok(value)
}
#[cfg(test)]
mod tests {
  use super::*;
  fn fixture() -> (Connection, Owner, Owner) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE users(id INTEGER,uuid TEXT,email TEXT);INSERT INTO users VALUES(1,'A','a@example.invalid'),(2,'B','b@example.invalid'); CREATE TABLE workspaces(uuid TEXT,name TEXT,entity_key TEXT); INSERT INTO workspaces VALUES('legacy','Private legacy','person@example.invalid');").unwrap();
    initialize(&conn).unwrap();
    let a = Owner::resolve(&conn, "A", "a@example.invalid").unwrap();
    let b = Owner::resolve(&conn, "B", "b@example.invalid").unwrap();
    (conn, a, b)
  }
  #[test]
  fn separate_accounts_can_save_same_email_without_existence_leak() {
    let (c, a, b) = fixture();
    let first = save_resolved(&c, &a, "Person@Example.Invalid", Some("Roster name")).unwrap();
    assert!(list(&c, &b).unwrap().is_empty());
    assert!(get(&c, &b, &first.uuid).unwrap().is_none());
    let second = save_resolved(&c, &b, "person@example.invalid", None).unwrap();
    assert_ne!(first.uuid, second.uuid);
    assert_eq!(second.name, "person@example.invalid");
    assert_eq!(list(&c, &a).unwrap().len(), 1);
  }
  #[test]
  fn repeat_save_is_exact_no_op_not_name_deduplication() {
    let (c, a, _) = fixture();
    let p = save_resolved(&c, &a, " P@Example.Invalid ", Some("First")).unwrap();
    let again = save_resolved(&c, &a, "p@example.invalid", Some("Changed")).unwrap();
    assert_eq!(p.uuid, again.uuid);
    assert_eq!(again.name, "First");
    save_resolved(&c, &a, "different@example.invalid", Some("First")).unwrap();
    assert_eq!(list(&c, &a).unwrap().len(), 2);
  }
  #[test]
  fn legacy_stays_unclaimed_and_unchanged() {
    let (c, a, _) = fixture();
    assert!(list(&c, &a).unwrap().is_empty());
    initialize(&c).unwrap();
    let n: i64 = c
      .query_row(
        "SELECT count(*) FROM workspaces WHERE uuid='legacy' AND name='Private legacy'",
        [],
        |r| r.get(0),
      )
      .unwrap();
    assert_eq!(n, 1);
  }
  #[test]
  fn ambiguous_or_stale_owner_fails_closed() {
    let (c, a, _) = fixture();
    c.execute("INSERT INTO users VALUES(3,'A','a@example.invalid')", [])
      .unwrap();
    assert!(list(&c, &a).is_err());
    assert!(save_resolved(&c, &a, "p@example.invalid", None).is_err());
    c.execute("DELETE FROM users WHERE id=3", []).unwrap();
    c.execute("UPDATE users SET uuid='new' WHERE id=1", [])
      .unwrap();
    assert!(get(&c, &a, "any").is_err());
    assert!(Owner::resolve(&c, "A", "b@example.invalid").is_err());
  }
  #[test]
  fn self_and_unresolved_identity_do_not_insert() {
    let (c, a, _) = fixture();
    for x in [
      "",
      "Person",
      "a@example.invalid",
      "p @example.invalid",
      "@invalid",
      "p@",
    ] {
      assert!(save_resolved(&c, &a, x, None).is_err());
    }
    assert!(list(&c, &a).unwrap().is_empty());
  }
  #[test]
  fn unknown_schema_is_never_reset() {
    let (c, a, _) = fixture();
    c.execute("UPDATE scoped_people_format SET version=99", [])
      .unwrap();
    assert!(initialize(&c).is_err());
    assert!(list(&c, &a).is_err());
    let version: i64 = c
      .query_row("SELECT version FROM scoped_people_format", [], |r| r.get(0))
      .unwrap();
    assert_eq!(version, 99);
  }
  #[test]
  fn persisted_owner_record_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.db");
    let c = Connection::open(&path).unwrap();
    c.execute_batch("CREATE TABLE users(id INTEGER,uuid TEXT,email TEXT);INSERT INTO users VALUES(1,'A','a@example.invalid');").unwrap();
    initialize(&c).unwrap();
    let a = Owner::resolve(&c, "A", "a@example.invalid").unwrap();
    let saved = save_resolved(&c, &a, "p@example.invalid", Some("Name")).unwrap();
    drop(c);
    let c = Connection::open(path).unwrap();
    let a = Owner::resolve(&c, "A", "a@example.invalid").unwrap();
    assert_eq!(
      get(&c, &a, &saved.uuid)
        .unwrap()
        .unwrap()
        .entity_key
        .as_deref(),
      Some("p@example.invalid")
    );
  }
  #[test]
  fn concurrent_same_owner_saves_are_one_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.db");
    let c = Connection::open(&path).unwrap();
    c.execute_batch("CREATE TABLE users(id INTEGER,uuid TEXT,email TEXT);INSERT INTO users VALUES(1,'A','a@example.invalid');").unwrap();
    initialize(&c).unwrap();
    drop(c);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut threads = Vec::new();
    for _ in 0..2 {
      let path = path.clone();
      let barrier = barrier.clone();
      threads.push(std::thread::spawn(move || {
        let c = Connection::open(path).unwrap();
        c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let a = Owner::resolve(&c, "A", "a@example.invalid").unwrap();
        barrier.wait();
        save_resolved(&c, &a, "p@example.invalid", Some("Same"))
          .unwrap()
          .uuid
      }));
    }
    let ids = threads
      .into_iter()
      .map(|t| t.join().unwrap())
      .collect::<Vec<_>>();
    assert_eq!(ids[0], ids[1]);
    let c = Connection::open(path).unwrap();
    assert_eq!(
      c.query_row("SELECT count(*) FROM scoped_person_workspaces", [], |r| r
        .get::<_, i64>(
        0
      ))
      .unwrap(),
      1
    );
  }
  #[test]
  fn partial_schema_marker_refuses_migration_without_claiming_legacy() {
    let (c, _, _) = fixture();
    c.execute("DROP TABLE scoped_person_workspaces", [])
      .unwrap();
    assert!(initialize(&c).is_err());
    assert_eq!(
      c.query_row("SELECT count(*) FROM workspaces", [], |r| r
        .get::<_, i64>(0))
        .unwrap(),
      1
    );
    assert_eq!(
      c.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name='scoped_person_workspaces'",
        [],
        |r| r.get::<_, i64>(0)
      )
      .unwrap(),
      0
    );
  }
}
