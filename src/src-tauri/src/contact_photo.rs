//! One explicit macOS address-book lookup. No background calls, persistence, or network.

#[derive(serde::Serialize)]
pub struct ContactPhotoResult {
  status: &'static str,
  photo: Option<String>,
}

impl ContactPhotoResult {
  fn unavailable(status: &'static str) -> Self {
    Self { status, photo: None }
  }
}

#[tauri::command]
pub async fn read_mac_contact_photo(
  window: tauri::Window,
  owner_uuid: String,
  owner_email: String,
  person_email: String,
) -> Result<ContactPhotoResult, String> {
  if window.label() != "main" || crate::qa_launch::is_synthetic_build() {
    return Ok(ContactPhotoResult::unavailable("unavailable"));
  }
  #[cfg(target_os = "macos")]
  {
    use std::sync::atomic::{AtomicBool, Ordering};
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT.swap(true, Ordering::AcqRel) {
      return Ok(ContactPhotoResult::unavailable("busy"));
    }
    struct ResetBusy;
    impl Drop for ResetBusy {
      fn drop(&mut self) { IN_FLIGHT.store(false, Ordering::Release); }
    }
    let reset = ResetBusy;
    return tauri::async_runtime::spawn_blocking(move || {
      let _reset = reset;
      macos::lookup(&owner_uuid, &owner_email, &person_email)
    })
    .await
    .map_err(|_| "Local contact photo lookup did not complete.".to_string());
  }
  #[cfg(not(target_os = "macos"))]
  {
    let _ = (owner_uuid, owner_email, person_email);
    Ok(ContactPhotoResult::unavailable("unsupported"))
  }
}

#[cfg(target_os = "macos")]
mod macos {
  use super::ContactPhotoResult;
  use crate::workspaces::timeline::{read_reader_profile, resolve_reader};
  use std::ffi::{c_char, c_int, CStr, CString};

  extern "C" {
    fn knap_contact_photo_permission() -> c_int;
    fn knap_copy_contact_photo(email: *const c_char, status: *mut c_int) -> *mut c_char;
    fn knap_free_contact_photo(photo: *mut c_char);
  }
  struct OwnedPhoto(*mut c_char);
  impl Drop for OwnedPhoto {
    fn drop(&mut self) {
      if !self.0.is_null() { unsafe { knap_free_contact_photo(self.0) }; }
    }
  }
  fn label(status: i32) -> &'static str {
    match status {
      2 => "permission-pending", 3 => "denied", 4 => "ambiguous", 5 => "not-found",
      _ => "unavailable",
    }
  }
  fn owner_id(uuid: &str, email: &str) -> Option<i64> {
    if !crate::db::db::database_ready() { return None; }
    let path = crate::db::db::resolve_db_path();
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() { return None; }
    let conn = rusqlite::Connection::open_with_flags(path,
      rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    resolve_reader(&conn, uuid, email)
  }

  pub(super) fn lookup(owner_uuid: &str, owner_email: &str, person_email: &str) -> ContactPhotoResult {
    let unavailable = ContactPhotoResult::unavailable;
    if person_email.len() > 254 || person_email.chars().any(|c| c.is_control()) {
      return unavailable("unavailable");
    }
    let Ok(address) = CString::new(person_email) else { return unavailable("unavailable"); };
    let Some(home) = dirs::home_dir() else { return unavailable("profile-changed"); };
    let Some(profile) = read_reader_profile(&home) else { return unavailable("profile-changed"); };
    if profile.uuid != owner_uuid || profile.email != owner_email.trim().to_lowercase() {
      return unavailable("profile-changed");
    }
    let Some(owner) = owner_id(&profile.uuid, &profile.email) else { return unavailable("profile-changed"); };
    let current = || read_reader_profile(&home).as_ref() == Some(&profile)
      && owner_id(&profile.uuid, &profile.email) == Some(owner);
    // Permission, exact-address query, and result are separate so a profile switch
    // while the user is answering the OS prompt cannot trigger a delayed query.
    let permission = unsafe { knap_contact_photo_permission() };
    if !current() { return unavailable("profile-changed"); }
    if permission != 1 { return unavailable(label(permission)); }
    let mut status = 0;
    let owned = OwnedPhoto(unsafe { knap_copy_contact_photo(address.as_ptr(), &mut status) });
    if !current() { return unavailable("profile-changed"); }
    if owned.0.is_null() { return unavailable(label(status)); }
    let photo = unsafe { CStr::from_ptr(owned.0) }.to_str().ok()
      .filter(|s| s.len() < 512 * 1024 && (s.starts_with("data:image/png;base64,") || s.starts_with("data:image/jpeg;base64,")))
      .map(str::to_owned);
    if photo.is_none() || status != 1 { return unavailable("unavailable"); }
    ContactPhotoResult { status: "found", photo }
  }
}
