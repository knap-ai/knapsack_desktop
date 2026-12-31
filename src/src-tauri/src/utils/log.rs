use log::LevelFilter;
use log4rs::{
  append::console::ConsoleAppender,
  append::rolling_file::{
    policy::compound::{
      roll::fixed_window::FixedWindowRoller, trigger::size::SizeTrigger, CompoundPolicy,
    },
    RollingFileAppender,
  },
  config::{Appender, Config, Root},
  encode::pattern::PatternEncoder,
  filter::threshold::ThresholdFilter,
};
use sentry;

use crate::crash_reporter::CrashLogAppender;
use crate::error::Error;
use serde_json::Value;
use std::{fs, path::Path};

pub(crate) fn get_user_uuid_from_profile() -> Option<(String, String)> {
  let home_dir = dirs::home_dir()?;
  let profile_path = home_dir.join(".knapsack").join("profile.dat");

  match fs::read_to_string(profile_path) {
    Ok(content) => match serde_json::from_str::<Value>(&content) {
      Ok(json) => {
        let profile = json.get("KN_PROFILE")?;
        let uuid = profile.get("uuid")?.as_str()?.to_string();
        let email = profile.get("email")?.as_str()?.to_string();
        Some((uuid, email))
      }
      Err(e) => {
        log::warn!("Failed to parse profile.dat: {}", e);
        None
      }
    },
    Err(e) => {
      log::warn!("Failed to read profile.dat: {}", e);
      None
    }
  }
}

pub fn knap_log_error(msg: String, error: Option<Error>, slack_flag: Option<bool>) -> Error {
  let should_notify_slack = slack_flag.unwrap_or(false);
  let error_detail = error
    .as_ref()
    .map(|e| format!(": {:?}", e))
    .unwrap_or_default();
  let full_msg = format!("{}{}", msg, error_detail);

  if let Some((uuid, email)) = get_user_uuid_from_profile() {
    sentry::configure_scope(|scope| {
      scope.set_user(Some(sentry::User {
        id: Some(uuid.clone()),
        email: Some(email.clone()),
        ..Default::default()
      }));
      if should_notify_slack {
        scope.set_tag("slackNotification", "true");
      } else {
        scope.set_tag("slackNotification", "false");
      }
    });

    // Log with user UUID
    log::error!("[User: {}] {}", uuid, full_msg);
  }
  sentry::capture_message(&full_msg, sentry::Level::Error);
  log::error!("{}", full_msg);
  Error::KSError(full_msg)
}

pub fn knap_log_debug(msg: String, error: Option<Error>) -> Error {
  let error_detail = error
    .as_ref()
    .map(|e| format!(": {:?}", e))
    .unwrap_or_default();
  let full_msg = format!("{}{}", msg, error_detail);

  if let Some((uuid, email)) = get_user_uuid_from_profile() {
    sentry::configure_scope(|scope| {
      scope.set_user(Some(sentry::User {
        id: Some(uuid.clone()),
        email: Some(email),
        ..Default::default()
      }));
    });

    // Log with user UUID
    log::debug!("[User: {}] {}", uuid, full_msg);
  }
  sentry::capture_message(&full_msg, sentry::Level::Debug);
  log::debug!("{}", full_msg);
  Error::KSError(full_msg)
}

const LOG_FILE_MAX_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB, plus at most one record
const LOG_ARCHIVE_COUNT: u32 = 5;
const LOG_PATTERN: &str = "{d(%Y-%m-%d %H:%M:%S)} [{l}] {t} - {m}{n}";

fn build_rolling_log(
  log_dir: &Path,
  stem: &str,
  max_bytes: u64,
) -> Result<RollingFileAppender, Box<dyn std::error::Error>> {
  if !log_dir.is_absolute() {
    return Err(std::io::Error::new(
      std::io::ErrorKind::InvalidInput,
      "Application log directory must be absolute",
    ).into());
  }

  // log4rs resolves an unqualified archive pattern relative to the process
  // working directory, not relative to the active file. Keep both on the
  // same filesystem in the app's writable log directory.
  let archive_path = log_dir.join(format!("{stem}.{{}}.log"));
  let archive_pattern = archive_path.to_str().ok_or_else(|| {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "Application log path is not UTF-8")
  })?;
  fs::create_dir_all(log_dir)?;
  let roller = FixedWindowRoller::builder().build(archive_pattern, LOG_ARCHIVE_COUNT)?;
  let policy = CompoundPolicy::new(Box::new(SizeTrigger::new(max_bytes)), Box::new(roller));

  // Default append mode is intentional: an oversized preexisting log rolls
  // on the next record; it is not truncated or deleted at startup.
  Ok(RollingFileAppender::builder()
    .encoder(Box::new(PatternEncoder::new(LOG_PATTERN)))
    .build(log_dir.join(format!("{stem}.log")), Box::new(policy))?)
}

pub fn setup_logger(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
  let log_dir = app
    .handle()
    .path_resolver()
    .app_log_dir()
    .ok_or_else(|| std::io::Error::new(
      std::io::ErrorKind::NotFound,
      "Application log directory is unavailable",
    ))?;

  let stdout = ConsoleAppender::builder()
    .encoder(Box::new(PatternEncoder::new(LOG_PATTERN)))
    .build();

  let all_logs = build_rolling_log(&log_dir, "ks", LOG_FILE_MAX_BYTES)?;
  let error_logs = build_rolling_log(&log_dir, "ks_error", LOG_FILE_MAX_BYTES)?;

  let config = Config::builder()
    .appender(Appender::builder().build("stdout", Box::new(stdout)))
    .appender(Appender::builder().build("all_logs", Box::new(all_logs)))
    .appender(
      Appender::builder()
        .filter(Box::new(ThresholdFilter::new(LevelFilter::Error)))
        .build("error_logs", Box::new(error_logs)),
    )
    .appender(Appender::builder().build("crash_ring", Box::new(CrashLogAppender)))
    .build(
      Root::builder()
        .appender("stdout")
        .appender("all_logs")
        .appender("error_logs")
        .appender("crash_ring")
        .build(LevelFilter::Info),
    )?;

  log4rs::init_config(config)?;

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use log::{Level, Record};
  use log4rs::append::Append;

  fn append_record(appender: &RollingFileAppender, level: Level, message: &str) {
    appender
      .append(&Record::builder()
        .args(format_args!("{}", message))
        .level(level)
        .target("rolling_log_test")
        .build())
      .unwrap();
  }

  #[test]
  fn rolling_logs_archive_in_app_dir_and_limit_generations() {
    let temp = tempfile::tempdir().unwrap();
    let log_dir = temp.path().join("app logs");
    assert_ne!(log_dir, std::env::current_dir().unwrap());

    for (stem, level) in [("ks", Level::Info), ("ks_error", Level::Error)] {
      let appender = build_rolling_log(&log_dir, stem, 256).unwrap();
      // Each synthetic record exceeds the small test limit and forces a roll.
      for index in 0..9 {
        let message = format!("entry-{index:02}-{}", "x".repeat(512));
        append_record(&appender, level, &message);
      }
      append_record(&appender, level, "fresh active record");

      let active = log_dir.join(format!("{stem}.log"));
      assert!(fs::read_to_string(&active).unwrap().contains("fresh active record"));
      assert!(fs::metadata(&active).unwrap().len() <= 256);

      for index in 0..LOG_ARCHIVE_COUNT {
        let archive = log_dir.join(format!("{stem}.{index}.log"));
        let contents = fs::read_to_string(archive).unwrap();
        assert!(contents.contains(&format!("entry-{:02}-", 8 - index)));
      }
      assert!(!log_dir.join(format!("{stem}.{LOG_ARCHIVE_COUNT}.log")).exists());
    }
    // Two active files plus five generations for each stream.
    assert_eq!(fs::read_dir(&log_dir).unwrap().count(), 2 * (1 + LOG_ARCHIVE_COUNT as usize));
  }

  #[test]
  fn oversized_existing_log_is_preserved_on_first_roll() {
    let temp = tempfile::tempdir().unwrap();
    let log_dir = temp.path().join("app logs");
    fs::create_dir_all(&log_dir).unwrap();
    let active = log_dir.join("ks.log");
    let original = "legacy log line\n".repeat(1000);
    fs::write(&active, &original).unwrap();
    let unrelated = log_dir.join("other.log");
    fs::write(&unrelated, "do not touch").unwrap();

    let appender = build_rolling_log(&log_dir, "ks", 256).unwrap();
    assert_eq!(fs::read_to_string(&active).unwrap(), original);
    append_record(&appender, Level::Info, "first record after upgrade");
    let archived = fs::read_to_string(log_dir.join("ks.0.log")).unwrap();
    assert!(archived.starts_with(&original));
    assert!(archived.contains("first record after upgrade"));
    append_record(&appender, Level::Info, "new active record");
    let new_active = fs::read_to_string(active).unwrap();
    assert!(new_active.contains("new active record"));
    assert!(!new_active.contains("legacy log line"));
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "do not touch");
  }

  #[test]
  fn relative_log_directory_is_rejected() {
    assert!(build_rolling_log(Path::new("relative-log-dir"), "ks", 256).is_err());
  }
}
