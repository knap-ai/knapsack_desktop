//! Side-effect-free Desktop recovery source snapshot; no shared write protocol.
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
  collections::HashSet,
  io::Read,
  path::{Component, Path},
};
const LIMIT: u64 = 2 * 1024 * 1024;
#[derive(Clone, Copy, Debug)]
pub enum ProtocolError {
  Owner,
  Unavailable,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
  pub thread_id: u64,
  pub owner_uuid: String,
  pub owner_email: String,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
  pub protocol_version: u8,
  pub scope: Scope,
  pub notes: Option<String>,
  pub exists: bool,
  pub source: &'static str,
  pub snapshot_revision: String,
  pub conditional_save: bool,
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
  format!("{:x}", Sha256::digest(bytes.as_ref()))
}
fn no_link(path: &Path) -> Result<(), ProtocolError> {
  match std::fs::symlink_metadata(path) {
    Ok(m) if m.file_type().is_symlink() => Err(ProtocolError::Unavailable),
    Ok(_) => Ok(()),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(_) => Err(ProtocolError::Unavailable),
  }
}
fn read(home: &Path, name: &str) -> Result<Option<(String, String)>, ProtocolError> {
  let mut parts = Path::new(name).components();
  if !matches!(
    (parts.next(), parts.next()),
    (Some(Component::Normal(_)), None)
  ) {
    return Err(ProtocolError::Unavailable);
  }
  let folder = home.join(".knapsack/notes");
  let path = folder.join(name);
  for p in [home.join(".knapsack"), folder, path.clone()] {
    no_link(&p)?;
  }
  let file = match std::fs::File::open(&path) {
    Ok(f) => f,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
    Err(_) => return Err(ProtocolError::Unavailable),
  };
  let before = file.metadata().map_err(|_| ProtocolError::Unavailable)?;
  if !before.is_file() || before.len() > LIMIT {
    return Err(ProtocolError::Unavailable);
  }
  let mut bytes = Vec::new();
  file
    .take(LIMIT + 1)
    .read_to_end(&mut bytes)
    .map_err(|_| ProtocolError::Unavailable)?;
  let after = std::fs::metadata(path).map_err(|_| ProtocolError::Unavailable)?;
  if bytes.len() as u64 > LIMIT
    || before.len() != after.len()
    || before.modified().ok() != after.modified().ok()
  {
    return Err(ProtocolError::Unavailable);
  }
  let stamp = hash(format!(
    "{}:{:?}:{}",
    after.len(),
    after.modified().map_err(|_| ProtocolError::Unavailable)?,
    hash(&bytes)
  ));
  Ok(Some((
    String::from_utf8(bytes).map_err(|_| ProtocolError::Unavailable)?,
    stamp,
  )))
}
// A manual recording may never create an automation run. Its finalized local
// capture journal can prove ownership, but an unowned or mixed legacy base cannot.
#[derive(Deserialize)]
struct CaptureProjection {
  owner: String,
  target: String,
  base: String,
  projected: String,
  pending_desired: Option<String>,
  captures: Vec<String>,
}
#[derive(Deserialize)]
struct CaptureReceipt {
  owner: String,
  thread_id: u64,
  input: String,
  target: String,
  base: String,
  stopped: bool,
}
fn proof_file(path: &Path, limit: u64) -> Result<Vec<u8>, ProtocolError> {
  let meta = std::fs::symlink_metadata(path).map_err(|_| ProtocolError::Owner)?;
  if !meta.is_file() || meta.len() > limit {
    return Err(ProtocolError::Owner);
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    if meta.nlink() != 1 {
      return Err(ProtocolError::Owner);
    }
  }
  let mut bytes = Vec::new();
  std::fs::File::open(path)
    .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
    .map_err(|_| ProtocolError::Owner)?;
  if bytes.len() as u64 != meta.len() {
    return Err(ProtocolError::Owner);
  }
  Ok(bytes)
}
fn recording_proof(
  home: &Path,
  conn: &Connection,
  id: u64,
  email: &str,
) -> Result<String, ProtocolError> {
  // The legacy capture journal binds an email (not a UUID). Accept it only
  // when this email has exactly one local user and the profile check above
  // already matched that user by both UUID and email.
  let unique_user: bool = conn
    .query_row(
      "SELECT count(*)=1 FROM users WHERE lower(trim(email))=?1",
      [email],
      |row| row.get(0),
    )
    .map_err(|_| ProtocolError::Owner)?;
  if !unique_user {
    return Err(ProtocolError::Owner);
  }
  let mut rows = conn
    .prepare("SELECT filename FROM transcripts WHERE thread_id=?1 LIMIT 2")
    .map_err(|_| ProtocolError::Owner)?;
  let names = rows
    .query_map([id], |r| r.get::<_, String>(0))
    .map_err(|_| ProtocolError::Owner)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| ProtocolError::Owner)?;
  let [target] = names.as_slice() else {
    return Err(ProtocolError::Owner);
  };
  // The native recorder generates UUID basenames for a fresh transcript.
  if uuid::Uuid::parse_str(target)
    .map(|v| v.to_string())
    .ok()
    .as_ref()
    != Some(target)
  {
    return Err(ProtocolError::Owner);
  }
  let unique_target: bool = conn
    .query_row(
      "SELECT count(*)=1 FROM transcripts WHERE filename=?1 COLLATE NOCASE",
      [target],
      |row| row.get(0),
    )
    .map_err(|_| ProtocolError::Owner)?;
  if !unique_target {
    return Err(ProtocolError::Owner);
  }
  let root = home.join(".knapsack");
  let queue = root.join("transcription-queue-v1");
  let transcripts = root.join("transcripts");
  for path in [home, &root, &queue, &transcripts] {
    no_link(path).map_err(|_| ProtocolError::Owner)?;
  }
  const JOURNAL_LIMIT: u64 = 8 * LIMIT;
  let bytes = proof_file(&queue.join(format!("{id}_projection.json")), JOURNAL_LIMIT)?;
  let proof: CaptureProjection =
    serde_json::from_slice(&bytes).map_err(|_| ProtocolError::Owner)?;
  if !proof.owner.eq_ignore_ascii_case(email)
    || proof.target != *target
    || !proof.base.trim().is_empty()
    || proof.pending_desired.is_some()
    || proof.projected.trim().is_empty()
    || proof.captures.is_empty()
    || proof.captures.len() > 32
    || proof_file(&transcripts.join(target), LIMIT)? != proof.projected.as_bytes()
  {
    return Err(ProtocolError::Owner);
  }
  let mut seen = HashSet::new();
  let prefix = format!("{id}_input_");
  let mut stamp = Sha256::new();
  let mut remaining = 2 * JOURNAL_LIMIT - bytes.len() as u64;
  stamp.update(hash(bytes));
  for name in &proof.captures {
    let capture = name.strip_prefix(&prefix).ok_or(ProtocolError::Owner)?;
    if uuid::Uuid::parse_str(capture)
      .map(|v| v.to_string())
      .ok()
      .as_deref()
      != Some(capture)
      || !seen.insert(name)
    {
      return Err(ProtocolError::Owner);
    }
    let bytes = proof_file(&queue.join(format!("{name}.json")), JOURNAL_LIMIT.min(remaining))?;
    remaining -= bytes.len() as u64;
    let receipt: CaptureReceipt =
      serde_json::from_slice(&bytes).map_err(|_| ProtocolError::Owner)?;
    if receipt.owner != proof.owner
      || receipt.thread_id != id
      || receipt.target != *target
      || receipt.input != *name
      || !receipt.stopped
      || (seen.len() == 1 && !receipt.base.trim().is_empty())
    {
      return Err(ProtocolError::Owner);
    }
    stamp.update(hash(bytes));
  }
  Ok(format!("{:x}", stamp.finalize()))
}
fn owner(home: &Path, conn: &Connection, id: u64) -> Result<(Scope, String), ProtocolError> {
  let path = home.join(".knapsack/profile.dat");
  for p in [home.to_path_buf(), home.join(".knapsack"), path.clone()] {
    no_link(&p)?;
  }
  let file = std::fs::File::open(path).map_err(|_| ProtocolError::Owner)?;
  let metadata = file.metadata().map_err(|_| ProtocolError::Owner)?;
  if !metadata.is_file() || metadata.len() > 262144 {
    return Err(ProtocolError::Owner);
  }
  let mut bytes = Vec::new();
  file
    .take(262145)
    .read_to_end(&mut bytes)
    .map_err(|_| ProtocolError::Owner)?;
  if bytes.len() > 262144 {
    return Err(ProtocolError::Owner);
  }
  let value: serde_json::Value =
    serde_json::from_slice(&bytes).map_err(|_| ProtocolError::Owner)?;
  let uuid = value["KN_PROFILE"]["uuid"]
    .as_str()
    .filter(|s| !s.is_empty())
    .ok_or(ProtocolError::Owner)?
    .to_string();
  let email = value["KN_PROFILE"]["email"]
    .as_str()
    .filter(|s| !s.trim().is_empty())
    .ok_or(ProtocolError::Owner)?
    .trim()
    .to_lowercase();
  let mut query = conn
    .prepare("SELECT id FROM users WHERE uuid=?1 AND lower(trim(email))=?2")
    .map_err(|_| ProtocolError::Owner)?;
  let users = query
    .query_map(params![uuid, email], |r| r.get::<_, i64>(0))
    .map_err(|_| ProtocolError::Owner)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| ProtocolError::Owner)?;
  if users.len() != 1 {
    return Err(ProtocolError::Owner);
  }
  let mut query = conn
    .prepare("SELECT DISTINCT user_id FROM automation_runs WHERE thread_id=?1")
    .map_err(|_| ProtocolError::Owner)?;
  let owners = query
    .query_map([id], |r| r.get::<_, i64>(0))
    .map_err(|_| ProtocolError::Owner)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| ProtocolError::Owner)?;
  let valid:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM threads WHERE id=?1 AND thread_type='MEETING NOTES') AND NOT EXISTS(SELECT 1 FROM messages WHERE thread_id=?1 AND user_id IS NOT NULL AND user_id<>?2)",params![id,users[0]],|r|r.get(0)).map_err(|_|ProtocolError::Owner)?;
  if !valid {
    return Err(ProtocolError::Owner);
  }
  let recording = if owners == users {
    String::new()
  } else if owners.is_empty() {
    recording_proof(home, conn, id, &email)?
  } else {
    // A positive but conflicting automation owner always wins over a fallback.
    return Err(ProtocolError::Owner);
  };
  Ok((
    Scope {
      thread_id: id,
      owner_uuid: uuid,
      owner_email: email,
    },
    {
      let modified = metadata.modified().map_err(|_| ProtocolError::Owner)?;
      let profile = format!("{}:{modified:?}", hash(bytes));
      if recording.is_empty() {
        hash(profile)
      } else {
        hash(format!("{profile}:capture:{recording}"))
      }
    },
  ))
}
pub fn scope_at(home: &Path, conn: &Connection, id: u64) -> Result<Scope, ProtocolError> {
  let (scope, stamp) = owner(home, conn, id)?;
  if owner(home, conn, id)?.1 != stamp {
    return Err(ProtocolError::Owner);
  }
  Ok(scope)
}
pub fn snapshot_at(home: &Path, conn: &Connection, id: u64) -> Result<Snapshot, ProtocolError> {
  let (scope, stamp) = owner(home, conn, id)?;
  let selected = if let Some(value) = read(home, &id.to_string())? {
    Some(("canonical", value))
  } else {
    let mut q = conn
      .prepare("SELECT filename FROM transcripts WHERE thread_id=?1")
      .map_err(|_| ProtocolError::Unavailable)?;
    let names = q
      .query_map([id], |r| r.get::<_, String>(0))
      .map_err(|_| ProtocolError::Unavailable)?
      .collect::<Result<Vec<_>, _>>()
      .map_err(|_| ProtocolError::Unavailable)?;
    if names.len() > 1 {
      return Err(ProtocolError::Unavailable);
    }
    match names.first() {
      Some(name) => {
        // A numeric basename could address another canonical thread file. A shared
        // transcript basename has ambiguous legacy ownership. Never guess either.
        if name.parse::<u64>().is_ok() || !name.is_ascii() {
          return Err(ProtocolError::Unavailable);
        }
        let linked: i64 = conn
          .query_row(
            "SELECT count(*) FROM transcripts WHERE filename=?1 COLLATE NOCASE",
            [name],
            |r| r.get(0),
          )
          .map_err(|_| ProtocolError::Unavailable)?;
        if linked != 1 {
          return Err(ProtocolError::Unavailable);
        }
        read(home, name)?.map(|value| ("legacy", value))
      }
      None => None,
    }
  };
  if owner(home, conn, id)?.1 != stamp {
    return Err(ProtocolError::Owner);
  }
  let (source, notes, file_stamp) = match selected {
    Some((source, (notes, file_stamp))) => (source, Some(notes), file_stamp),
    None => ("missing", None, String::new()),
  };
  let revision = format!(
    "read-v1:{}",
    hash(
      serde_json::to_vec(&(&scope, &stamp, source, &file_stamp, &notes))
        .map_err(|_| ProtocolError::Unavailable)?
    )
  );
  Ok(Snapshot {
    protocol_version: 1,
    scope,
    exists: notes.is_some(),
    notes,
    source,
    snapshot_revision: revision,
    conditional_save: false,
  })
}
