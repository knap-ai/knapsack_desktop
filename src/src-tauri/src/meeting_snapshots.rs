//! Explicit, local-only still images for the active meeting.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use std::{
  fs::{self, File},
  io::Read,
  path::{Path, PathBuf},
};
use tauri::{AppHandle, Manager, State, Window};

const MAX_PNG_BYTES: u64 = 12 * 1024 * 1024;
const MAX_SNAPSHOTS: usize = 20;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
  id: String,
  captured_at_ms: i64,
}

// Take the identity from the same local profile used by the native app, not from
// a connected calendar identity or a path supplied by a webview.
pub(crate) fn profile_key(expected_email: Option<&str>) -> Option<String> {
  let (uuid, email) = crate::utils::log::get_user_uuid_from_profile()?;
  let email = email.trim().to_ascii_lowercase();
  if uuid.trim().is_empty() || email.is_empty()
    || expected_email.is_some_and(|expected| !email.eq_ignore_ascii_case(expected.trim()))
  {
    return None;
  }
  Some(sha256::digest(format!("{}\n{}", uuid.trim(), email)))
}

fn owner_root(app: &AppHandle, owner: &str) -> Result<PathBuf, String> {
  Ok(app.path_resolver().app_local_data_dir()
    .ok_or("Local snapshot storage is unavailable.")?
    .join("meeting-snapshots-v1").join(owner))
}

fn root(app: &AppHandle, owner: &str, thread_id: u64) -> Result<PathBuf, String> {
  if thread_id == 0 {
    return Err("This meeting is not saved yet.".into());
  }
  Ok(owner_root(app, owner)?.join(thread_id.to_string()))
}

// Feed deletion stages these regular PNG files alongside audio and notes in
// the existing journal. Never sweep other owners or non-snapshot files.
pub(crate) fn deletion_paths(app: &AppHandle, thread_ids: &[u64]) -> Result<Vec<PathBuf>, String> {
  let Some(owner) = profile_key(None) else { return Ok(vec![]); };
  deletion_paths_for_owner(&owner_root(app, &owner)?, thread_ids)
}

pub(crate) fn deletion_paths_for_owner(root: &Path, thread_ids: &[u64]) -> Result<Vec<PathBuf>, String> {
  let is_directory = |path: &Path| -> Result<bool, String> {
    match fs::symlink_metadata(path) {
      Ok(meta) if meta.file_type().is_dir() => Ok(true),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
      _ => Err("Could not safely inspect the meeting snapshot directory.".into()),
    }
  };
  if let Some(base) = root.parent() {
    if !is_directory(base)? { return Ok(vec![]); }
  }
  if !is_directory(root)? { return Ok(vec![]); }
  let mut paths = Vec::new();
  for &thread_id in thread_ids {
    let meeting = root.join(thread_id.to_string());
    if !is_directory(&meeting)? { continue; }
    for entry in fs::read_dir(&meeting).map_err(|_| "Could not enumerate meeting snapshots.")? {
      let entry = entry.map_err(|_| "Could not inspect a meeting snapshot.")?;
      if !entry.file_type().map_err(|_| "Could not inspect a meeting snapshot.")?.is_file() { continue; }
      if entry.file_name().to_str().and_then(|name| name.strip_suffix(".png")).and_then(parse_id).is_some() {
        paths.push(entry.path());
      }
    }
  }
  Ok(paths)
}

fn parse_id(id: &str) -> Option<i64> {
  let (time, random) = id.split_once('_')?;
  let ts: i64 = time.parse().ok()?;
  if ts <= 0 || time != ts.to_string() || uuid::Uuid::parse_str(random).ok()?.to_string() != random {
    return None;
  }
  Some(ts)
}

fn list_at(path: &Path) -> Result<Vec<Snapshot>, String> {
  let entries = match fs::read_dir(path) {
    Ok(entries) => entries,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
    Err(_) => return Err("Could not read this meeting’s snapshots.".into()),
  };
  let mut snapshots: Vec<_> = entries.flatten().filter_map(|entry| {
    if !entry.file_type().ok()?.is_file() { return None; }
    let name = entry.file_name();
    let id = name.to_str()?.strip_suffix(".png")?;
    Some(Snapshot { captured_at_ms: parse_id(id)?, id: id.to_owned() })
  }).collect();
  snapshots.sort_unstable_by(|a, b| b.captured_at_ms.cmp(&a.captured_at_ms).then(b.id.cmp(&a.id)));
  Ok(snapshots)
}

fn read_png(path: &Path) -> Result<Vec<u8>, String> {
  let metadata = fs::symlink_metadata(path).map_err(|_| "Snapshot not found.")?;
  if !metadata.file_type().is_file() || metadata.len() > MAX_PNG_BYTES {
    return Err("The snapshot is unavailable or too large. Try a smaller selection.".into());
  }
  let mut bytes = Vec::new();
  File::open(path).and_then(|f| f.take(MAX_PNG_BYTES + 1).read_to_end(&mut bytes))
    .map_err(|_| "Could not read the snapshot.")?;
  if bytes.len() as u64 > MAX_PNG_BYTES || bytes.len() < 33 || !bytes.starts_with(PNG_SIGNATURE) {
    return Err("No valid snapshot was saved. Try a smaller selection.".into());
  }
  Ok(bytes)
}

fn meeting_scope(window: &Window, thread_id: u64, profile_email: &str) -> Result<PathBuf, String> {
  if window.label() != "main" || profile_email.trim().is_empty() {
    return Err("Open the meeting in Knapsack to view its snapshots.".into());
  }
  let owner = profile_key(Some(profile_email)).ok_or("The active Knapsack profile changed.")?;
  root(&window.app_handle(), &owner, thread_id)
}

fn image_path(path: &Path, id: &str) -> Result<PathBuf, String> {
  parse_id(id).ok_or("Invalid snapshot ID.")?;
  Ok(path.join(format!("{id}.png")))
}

#[tauri::command]
pub fn list_meeting_snapshots(window: Window, thread_id: u64, profile_email: String) -> Result<Vec<Snapshot>, String> {
  list_at(&meeting_scope(&window, thread_id, &profile_email)?)
}

#[tauri::command]
pub fn read_meeting_snapshot(window: Window, thread_id: u64, profile_email: String, id: String) -> Result<String, String> {
  let path = image_path(&meeting_scope(&window, thread_id, &profile_email)?, &id)?;
  Ok(STANDARD.encode(read_png(&path)?))
}

#[tauri::command]
pub fn remove_meeting_snapshot(window: Window, thread_id: u64, profile_email: String, id: String) -> Result<(), String> {
  let path = image_path(&meeting_scope(&window, thread_id, &profile_email)?, &id)?;
  fs::remove_file(path).map_err(|_| "Could not remove the snapshot.".into())
}

#[tauri::command]
pub async fn take_meeting_snapshot(window: Window, recording: State<'_, crate::RecordingState>, thread_id: u64, profile_email: Option<String>) -> Result<Option<Snapshot>, String> {
  #[cfg(not(target_os = "macos"))]
  {
    let _ = (window, recording, thread_id, profile_email);
    Err("Taking meeting snapshots is currently available on Mac.".into())
  }
  #[cfg(target_os = "macos")]
  {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::{process::Command, sync::Semaphore, time::timeout};
    use once_cell::sync::Lazy;
    use std::os::unix::fs::DirBuilderExt;
    static PICKER: Lazy<Semaphore> = Lazy::new(|| Semaphore::new(1));
    let _permit = PICKER.try_acquire().map_err(|_| "A snapshot selection is already open.")?;
    if !matches!(window.label(), "main" | "recording-indicator")
      || (window.label() == "main" && profile_email.as_deref().map_or(true, |email| email.trim().is_empty()))
    {
      return Err("Use the active meeting’s snapshot button.".into());
    }
    let owner = profile_key(profile_email.as_deref()).ok_or("The active Knapsack profile could not be verified.")?;
    let active_recording = || -> Option<String> {
      if !recording.capture_is_active() || *recording.thread_id.lock().ok()? != Some(thread_id)
        || recording.snapshot_profile.lock().ok()?.as_deref() != Some(owner.as_str())
      {
        return None;
      }
      recording.input_filename.lock().ok()?.clone()
    };
    let capture = active_recording().ok_or("That meeting is no longer recording on this profile.")?;
    let root = root(&window.app_handle(), &owner, thread_id)?;
    if list_at(&root)?.len() >= MAX_SNAPSHOTS {
      return Err("This meeting already has 20 snapshots. Remove one before taking another.".into());
    }
    if !crate::audio::permission::check_screen_capture_via_cg_preflight()
      && !crate::audio::permission::request_screen_capture_access()
    {
      return Err("Allow Knapsack under System Settings → Privacy & Security → Screen & System Audio Recording, then try again.".into());
    }

    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root)
      .map_err(|_| "Could not create private snapshot storage.")?;
    let pending = tempfile::Builder::new().prefix(".selection-").tempdir_in(&root)
      .map_err(|_| "Could not prepare a snapshot.")?;
    let candidate = pending.path().join("selection.png");
    // Region picker only. No unattended display capture, audio, video, clipboard,
    // file chooser input, or shell interpretation.
    let outcome = timeout(Duration::from_secs(90), Command::new("/usr/sbin/screencapture")
      .args(["-i", "-s", "-x", "-t", "png"]).arg(&candidate)
      .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
      .kill_on_drop(true).status()).await
      .map_err(|_| "Snapshot selection timed out. Try again.")?
      .map_err(|_| "Could not open the Mac snapshot picker.")?;
    if !candidate.exists() { return Ok(None); }
    if !outcome.success() { return Err("The Mac could not save the snapshot.".into()); }
    read_png(&candidate)?;
    // Serialize the final commit with Stop/Start and Delete Recording.
    let lifecycle = crate::audio::audio::RECORDING_LIFECYCLE_LOCK.lock()
      .map_err(|_| "Could not verify the active recording.")?;
    if profile_key(None).as_deref() != Some(owner.as_str()) || active_recording().as_ref() != Some(&capture) {
      return Err("The recording or profile changed; the snapshot was not saved.".into());
    }
    let captured_at_ms = chrono::Utc::now().timestamp_millis();
    let id = format!("{captured_at_ms}_{}", uuid::Uuid::new_v4());
    fs::rename(candidate, image_path(&root, &id)?).map_err(|_| "Could not save the snapshot.")?;
    drop(lifecycle);
    if let Some(main) = window.app_handle().get_window("main") {
      let _ = main.emit("meeting-snapshots-changed", thread_id);
    }
    Ok(Some(Snapshot { id, captured_at_ms }))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn snapshots_are_meeting_scoped_and_only_generated_png_names_are_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let meeting = tmp.path().join("42");
    fs::create_dir(&meeting).unwrap();
    let first = format!("100_{}", uuid::Uuid::new_v4());
    let next = format!("101_{}", uuid::Uuid::new_v4());
    fs::write(image_path(&meeting, &first).unwrap(), []).unwrap();
    fs::write(image_path(&meeting, &next).unwrap(), []).unwrap();
    fs::write(meeting.join("unrelated.png"), []).unwrap();
    assert_eq!(list_at(&meeting).unwrap().iter().map(|s| &s.id).collect::<Vec<_>>(), vec![&next, &first]);
    assert!(list_at(&tmp.path().join("43")).unwrap().is_empty());
    assert!(image_path(&meeting, "../43/secret").is_err());
    assert!(read_png(&image_path(&meeting, &first).unwrap()).is_err());
  }
}
