use actix_web::{delete, get, post, web, HttpResponse, Responder};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::Manager;

use crate::clawd::gateway_client;
use crate::clawd::sidecar::SharedClawdbotConfig;

pub(crate) const IMESSAGE_OWNER_UNCONFIGURED_SENTINEL: &str =
  "knapsack-owner-not-configured@invalid.localhost";

// ── Windows process management ──────────────────────────────────────────
// On Windows we spawn the gateway as a child process (no launchd/launchctl).
// Track the PID so we can check status and kill it on disable.
#[cfg(target_os = "windows")]
static GATEWAY_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Stores the last successful ServiceSetup so the background restart task can
/// re-spawn the gateway on Windows without needing the full enable flow.
#[cfg(target_os = "windows")]
static LAST_GATEWAY_SETUP: once_cell::sync::Lazy<std::sync::Mutex<Option<ServiceSetup>>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));

/// On macOS the gateway runs as a LaunchAgent whose env vars are baked into the
/// plist at enable-time.  When the user later changes an API key we must
/// regenerate the plist before restarting so the new key reaches the gateway.
/// We store (program_args, env) from the last plist write for exactly this.
#[cfg(target_os = "macos")]
static LAST_MACOS_PLIST_ARGS: once_cell::sync::Lazy<
  std::sync::Mutex<Option<(Vec<String>, Vec<(String, String)>)>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));

static BACKGROUND_STATE_HARDEN_ROOTS: once_cell::sync::Lazy<std::sync::Mutex<HashSet<PathBuf>>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(HashSet::new()));

#[cfg(target_os = "windows")]
fn windows_log_path(stream: &str) -> PathBuf {
  let temp = std::env::temp_dir();
  match stream {
    "stdout" => temp.join("knapsack-clawdbot.out.log"),
    _ => temp.join("knapsack-clawdbot.err.log"),
  }
}

/// Regenerate the macOS LaunchAgent plist with current in-process env var values
/// and write it to `plist_path`.  Returns `true` if the plist was updated.
///
/// Called from `set_api_key` before restarting the gateway so that the new
/// API key (e.g. `GEMINI_API_KEY`) is baked into the plist.  Without this,
/// the gateway would restart with the stale plist that was written at enable-time.
#[cfg(target_os = "macos")]
fn regenerate_macos_plist_with_current_env(plist_path: &std::path::Path) -> bool {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] regenerate_macos_plist: gateway management disabled in local-only QA"
    );
    return false;
  }

  const DYNAMIC_ENV_KEYS: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "OPENROUTER_API_KEY",
    "TRUSTEDROUTER_API_KEY",
    "OLLAMA_API_KEY",
    "OLLAMA_HOST",
    "KNAPSACK_ACTIVE_PROVIDER",
    "KNAPSACK_GEMINI_MODEL",
    "KNAPSACK_OPENAI_MODEL",
    "KNAPSACK_ANTHROPIC_MODEL",
    "KNAPSACK_GROQ_MODEL",
    "KNAPSACK_GROQ_TOOL_FALLBACK_MODEL",
    "KNAPSACK_XAI_MODEL",
    "KNAPSACK_OPENROUTER_MODEL",
    "KNAPSACK_TRUSTEDROUTER_MODEL",
    "KNAPSACK_OLLAMA_MODEL",
    "KNAPSACK_KNAPSACK_MODEL",
    "KNAPSACK_USER_EMAIL",
    "KNAPSACK_ACCESS_TOKEN",
    "KNAPSACK_REFRESH_TOKEN",
    "KNAPSACK_DESKTOP_API_TOKEN",
    "OPENCLAW_BUNDLED_CHANNEL_FALLBACK_IDS",
    "OPENCLAW_PLUGIN_DISCOVERY_ALLOWLIST",
  ];

  let saved = LAST_MACOS_PLIST_ARGS.lock().unwrap().clone();
  let (prog_args, mut plist_env) = match saved {
    Some(v) => v,
    None => {
      eprintln!("[clawd/service] regenerate_macos_plist: no saved plist args, skipping");
      return false;
    }
  };

  for key in DYNAMIC_ENV_KEYS {
    match std::env::var(key) {
      Ok(val) => {
        let val = val.trim().to_string();
        if val.is_empty() {
          plist_env.retain(|(k, _)| k.as_str() != *key);
        } else if let Some(entry) = plist_env.iter_mut().find(|(k, _)| k.as_str() == *key) {
          entry.1 = val;
        } else {
          plist_env.push((key.to_string(), val));
        }
      }
      Err(_) => {
        plist_env.retain(|(k, _)| k.as_str() != *key);
      }
    }
  }

  let new_plist = generate_plist(&prog_args, &plist_env);
  match fs::write(plist_path, &new_plist) {
    Ok(_) => {
      harden_file_permissions(plist_path);
      eprintln!(
        "[clawd/service] Regenerated plist with updated runtime env at {}",
        plist_path.display()
      );
      *LAST_MACOS_PLIST_ARGS.lock().unwrap() = Some((prog_args, plist_env));
      true
    }
    Err(e) => {
      eprintln!("[clawd/service] WARNING: Failed to regenerate plist: {}", e);
      false
    }
  }
}

/// On Windows, kill a process listening on the given TCP port.
/// Enhanced with retry logic to ensure the port is actually freed.
#[cfg(target_os = "windows")]
fn kill_process_on_port(port: u16) {
  if port == 18789 && qa_local_only_mode() {
    eprintln!("[clawd/service] refusing to kill gateway port in local-only QA");
    return;
  }

  use std::os::windows::process::CommandExt;
  const CREATE_NO_WINDOW: u32 = 0x08000000;

  // Try up to 5 times to kill the process and verify port is free
  for attempt in 1..=5 {
    let output = std::process::Command::new("netstat")
      .args(["-ano", "-p", "tcp"])
      .creation_flags(CREATE_NO_WINDOW)
      .output();

    let mut found_process = false;
    if let Ok(out) = output {
      let text = String::from_utf8_lossy(&out.stdout);
      for line in text.lines() {
        if line.contains(&format!(":{} ", port)) && line.to_uppercase().contains("LISTENING") {
          if let Some(pid_str) = line.split_whitespace().last() {
            if let Ok(pid) = pid_str.parse::<u32>() {
              if pid > 0 {
                found_process = true;
                eprintln!(
                  "[clawd/service] Attempt {}: killing process on port {} (pid {})",
                  attempt, port, pid
                );
                let _ = std::process::Command::new("taskkill")
                  .args(["/PID", &pid.to_string(), "/F", "/T"])
                  .creation_flags(CREATE_NO_WINDOW)
                  .status();
                // Wait for process to fully terminate with longer delay
                std::thread::sleep(std::time::Duration::from_millis(800));
              }
            }
          }
        }
      }
    }

    if !found_process {
      eprintln!("[clawd/service] Port {} is now free", port);
      return;
    }

    // Brief pause before retry with exponential backoff
    if attempt < 5 {
      let delay = 300 * attempt as u64;
      std::thread::sleep(std::time::Duration::from_millis(delay));
    }
  }

  eprintln!(
    "[clawd/service] WARNING: Failed to free port {} after 5 attempts",
    port
  );
}

/// On Unix/macOS, kill a process listening on the given TCP port.
/// Enhanced with retry logic to ensure the port is actually freed.
#[cfg(any(not(target_os = "windows"), test))]
fn external_port_holder_pids(output: &str, current_pid: u32) -> Vec<i32> {
  let mut pids = output
    .lines()
    .filter_map(|line| line.trim().parse::<i32>().ok())
    .filter(|pid| *pid > 0 && *pid as u32 != current_pid)
    .collect::<Vec<_>>();
  pids.sort_unstable();
  pids.dedup();
  pids
}

#[cfg(any(not(target_os = "windows"), test))]
fn lsof_listener_args(port: u16) -> Vec<String> {
  vec![
    "-nP".to_string(),
    format!("-iTCP:{}", port),
    "-sTCP:LISTEN".to_string(),
    "-t".to_string(),
  ]
}

#[cfg(not(target_os = "windows"))]
fn kill_process_on_port(port: u16) {
  if port == 18789 && qa_local_only_mode() {
    eprintln!("[clawd/service] refusing to kill gateway port in local-only QA");
    return;
  }

  // Try up to 5 times to kill the process and verify port is free
  for attempt in 1..=5 {
    let output = std::process::Command::new("lsof")
      .args(lsof_listener_args(port))
      .output();

    let mut found_process = false;
    if let Ok(out) = output {
      let pid_output = String::from_utf8_lossy(&out.stdout);
      let current_pid = std::process::id();
      let pids = external_port_holder_pids(&pid_output, current_pid);
      let current_process_holds_port = pid_output
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .any(|pid| pid == current_pid);

      if current_process_holds_port {
        eprintln!(
          "[clawd/service] Refusing to kill current process {} while clearing port {}",
          current_pid, port
        );
      }

      for pid in pids {
        found_process = true;
        eprintln!(
          "[clawd/service] Attempt {}: killing process on port {} (pid {})",
          attempt, port, pid
        );
        let _ = std::process::Command::new("kill")
          .args(["-9", &pid.to_string()])
          .status();
        // Wait for process to fully terminate with longer delay
        std::thread::sleep(std::time::Duration::from_millis(800));
      }
    }

    if !found_process {
      eprintln!("[clawd/service] Port {} is now free", port);
      return;
    }

    // Brief pause before retry with exponential backoff
    if attempt < 5 {
      let delay = 300 * attempt as u64;
      std::thread::sleep(std::time::Duration::from_millis(delay));
    }
  }

  eprintln!(
    "[clawd/service] WARNING: Failed to free port {} after 5 attempts",
    port
  );
}

#[cfg(any(not(target_os = "windows"), test))]
fn managed_browser_pids_from_ps(output: &str, user_data_dir: &Path, current_pid: u32) -> Vec<i32> {
  let marker = format!("--user-data-dir={}", user_data_dir.to_string_lossy());
  let mut pids = output
    .lines()
    .filter_map(|line| {
      let trimmed = line.trim();
      let split_at = trimmed.find(char::is_whitespace)?;
      let pid = trimmed[..split_at].parse::<i32>().ok()?;
      let command = trimmed[split_at..].trim_start();
      let exact_profile_arg = command.match_indices(&marker).any(|(start, _)| {
        let before_is_boundary = start == 0
          || command[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
        let end = start + marker.len();
        let after_is_boundary = end == command.len()
          || command[end..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);
        before_is_boundary && after_is_boundary
      });
      (pid > 0 && pid as u32 != current_pid && exact_profile_arg).then_some(pid)
    })
    .collect::<Vec<_>>();
  pids.sort_unstable();
  pids.dedup();
  pids
}

/// Force-stop the managed browser process when an operation needs exclusive
/// access to its isolated profile. Process matching covers the short startup
/// window before Chrome begins listening on the reserved CDP port.
pub(crate) fn force_stop_managed_browser(user_data_dir: &Path) {
  #[cfg(not(target_os = "windows"))]
  {
    if let Ok(output) = std::process::Command::new("ps")
      .args(["-axo", "pid=,command="])
      .output()
    {
      let process_list = String::from_utf8_lossy(&output.stdout);
      let pids = managed_browser_pids_from_ps(&process_list, user_data_dir, std::process::id());
      for pid in &pids {
        eprintln!(
          "[clawd/service] stopping managed browser profile process (pid {})",
          pid
        );
        unsafe {
          libc::kill(*pid, libc::SIGTERM);
        }
      }
      if !pids.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(600));
        for pid in pids {
          let still_running = unsafe { libc::kill(pid, 0) == 0 };
          if still_running {
            unsafe {
              libc::kill(pid, libc::SIGKILL);
            }
          }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
      }
    }
  }
}

/// Check if a process with the given PID is still running (Windows).
#[cfg(target_os = "windows")]
fn is_pid_alive(pid: u32) -> bool {
  if pid == 0 {
    return false;
  }
  use std::os::windows::process::CommandExt;
  const CREATE_NO_WINDOW: u32 = 0x08000000;
  std::process::Command::new("tasklist")
    .args(["/FI", &format!("PID eq {}", pid), "/NH"])
    .creation_flags(CREATE_NO_WINDOW)
    .output()
    .map(|o| {
      let out = String::from_utf8_lossy(&o.stdout);
      out.contains(&pid.to_string()) && !out.contains("No tasks")
    })
    .unwrap_or(false)
}

/// Whether we've already sent a one-shot `/start` nudge to the gateway's
/// browser control.  Reset when the gateway transitions from down to up,
/// or when the browser transitions from healthy to down, so the nudge
/// fires again after a gateway restart or a browser crash.
static BROWSER_START_NUDGED: AtomicBool = AtomicBool::new(false);
static GATEWAY_LAST_LAUNCH_MS: AtomicU64 = AtomicU64::new(0);
static QA_DIRECT_GATEWAY_FIRST_SEEN_MS: AtomicU64 = AtomicU64::new(0);
static GATEWAY_LAST_SELF_HEAL_MS: AtomicU64 = AtomicU64::new(0);
/// Dev-mode (`cfg!(debug_assertions)`) only: `prepare_gateway_config` reinstalls
/// bundled plugin runtime deps directly into the **source** `resources/clawdbot`
/// tree (there is no copy step in dev — see `resolve_clawdbot_entry`). Every
/// self-heal cycle calls `prepare_gateway_config`, and every such reinstall
/// writes/touches thousands of files under a path `tauri dev`'s file watcher
/// scans, which triggers a full app rebuild+relaunch. If the gateway is not yet
/// reachable when the new process boots, self-heal fires again immediately —
/// producing a restart loop that never lets the gateway finish starting.
/// This flag makes the dev reinstall run at most once per process lifetime;
/// subsequent self-heal cycles skip it, exactly like the release path already
/// does unconditionally (see the `!cfg!(debug_assertions)` guard around the
/// direct call in `run_gateway_self_heal_cycle`).
static DEBUG_PLUGIN_RUNTIME_DEPS_INSTALLED_ONCE: AtomicBool = AtomicBool::new(false);
const GATEWAY_PRE_BIND_STARTUP_GRACE_MS: u64 = 600_000;
const GATEWAY_SELF_HEAL_COOLDOWN_MS: u64 = 15_000;
const PLUGIN_RUNTIME_DEPS_LOCK_GRACE: std::time::Duration = std::time::Duration::from_secs(600);
const PLUGIN_RUNTIME_DEPS_OWNER_LOCK_GRACE_MS: u64 = 180_000;

/// Browser-control status can temporarily hang while Chrome/CDP is starting.
/// Health polling is frequent and can otherwise pile up concurrent probes,
/// making the UI report "down" while the browser is simply booting.
static BROWSER_STATUS_PROBE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Last time a browser `/start` nudge was attempted.  Failed nudges should be
/// retried, but not on every health poll while browser-control is still busy.
static BROWSER_LAST_NUDGE_MS: AtomicU64 = AtomicU64::new(0);

/// Tracks whether the gateway was healthy on the last health check.
/// Used to detect down→up transitions and reset BROWSER_START_NUDGED.
static GATEWAY_WAS_HEALTHY: AtomicBool = AtomicBool::new(false);
static GATEWAY_LAST_HEALTHY_MS: AtomicU64 = AtomicU64::new(0);

/// Tracks whether the browser was healthy on the last health check.
/// Used to detect healthy→down transitions (browser crashes) and reset
/// BROWSER_START_NUDGED so the recovery nudge can fire again.
static BROWSER_WAS_HEALTHY: AtomicBool = AtomicBool::new(false);
static BROWSER_LAST_HEALTHY_MS: AtomicU64 = AtomicU64::new(0);

/// Tracks whether a gateway restart attempt is already in progress,
/// so the health endpoint doesn't spam `launchctl kickstart` on every poll.
static GATEWAY_RESTART_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// First observed timestamp for the current gateway-unreachable period.
static GATEWAY_UNREACHABLE_SINCE_MS: AtomicU64 = AtomicU64::new(0);

const GATEWAY_HEALTH_SELF_HEAL_GRACE_MS: u64 = 180_000;
const GATEWAY_POST_BIND_STARTUP_GRACE_MS: u64 = 300_000;
const GATEWAY_TRANSIENT_FAILURE_GRACE_MS: u64 = 30_000;
// A production gateway with the browser plus Slack/Telegram enabled can take
// just over 50 seconds to bind while channel plugins initialize.  Keep the
// user-facing startup/provider-switch gates above that measured cold-start
// time so we do not kill a healthy launch a few seconds before it is ready.
const STARTUP_READY_BUDGET_MS: u64 = 90_000;
const GATEWAY_READY_BUDGET_MS: u64 = 87_000;
const PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS: u64 = 90_000;
const PROVIDER_RESTART_CHANNEL_READY_BUDGET_MS: u64 = 120_000;
const BROWSER_START_NUDGE_COOLDOWN_MS: u64 = 45_000;
const BROWSER_TRANSIENT_FAILURE_GRACE_MS: u64 = 15_000;
const BROWSER_STARTUP_GRACE_MS: u64 = 20_000;

fn now_epoch_ms() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
    .unwrap_or(0)
}

fn browser_start_grace_active() -> Option<u64> {
  let started = BROWSER_LAST_NUDGE_MS.load(Ordering::Relaxed);
  if started == 0 {
    return None;
  }
  let elapsed = now_epoch_ms().saturating_sub(started);
  if elapsed < BROWSER_STARTUP_GRACE_MS {
    Some(elapsed)
  } else {
    None
  }
}

static GATEWAY_LIFECYCLE_MUTEX: once_cell::sync::Lazy<tokio::sync::Mutex<()>> =
  once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));

static ROOT_PLUGIN_DEPS_INSTALL_MUTEX: once_cell::sync::Lazy<std::sync::Mutex<()>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(()));

static NODE_MODULES_EXTRACTION_MUTEX: once_cell::sync::Lazy<std::sync::Mutex<()>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(()));

struct GatewayRestartProgressGuard;

impl GatewayRestartProgressGuard {
  fn set() -> Self {
    GATEWAY_RESTART_IN_PROGRESS.store(true, Ordering::Relaxed);
    Self
  }
}

impl Drop for GatewayRestartProgressGuard {
  fn drop(&mut self) {
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
  }
}

/// One-shot guard: fire a Sentry alert only on the first health check that
/// finds the gateway down.  Reset when the gateway comes back up so the next
/// outage can trigger a new alert.
static GATEWAY_DOWN_SENTRY_ALERTED: AtomicBool = AtomicBool::new(false);

/// Counts consecutive self-heal cycles that ended with the gateway still
/// unhealthy.  Reset to 0 on any successful recovery.  When this hits
/// HEAL_FAILURE_CAP we stop restarting for HEAL_SUPPRESS_SECS seconds so the
/// app doesn't burn CPU in an infinite wipe-reinstall-restart loop.
static CONSECUTIVE_HEAL_FAILURES: std::sync::atomic::AtomicU32 =
  std::sync::atomic::AtomicU32::new(0);

/// Unix timestamp (seconds) before which new self-heal cycles are suppressed.
/// Written by the cap logic; read by the health-poll loop.
static HEAL_SUPPRESSED_UNTIL_SECS: std::sync::atomic::AtomicU64 =
  std::sync::atomic::AtomicU64::new(0);

const HEAL_FAILURE_CAP: u32 = 3;
const HEAL_SUPPRESS_SECS: u64 = 300; // 5 minutes

const LAUNCH_AGENT_LABEL: &str = "ai.knap.knapsack.clawdbot";

/// Resolve the directory for gateway service logs.
///
/// On macOS this is `~/Library/Logs/Knapsack/` (the conventional location for
/// application logs; survives reboots, unlike `/tmp`).
/// On other platforms we fall back to `~/.knapsack/logs/`.
/// The directory is created if it doesn't exist yet.
pub fn gateway_log_dir() -> PathBuf {
  let base = if cfg!(target_os = "macos") {
    dirs::home_dir()
      .map(|h| h.join("Library/Logs/Knapsack"))
      .unwrap_or_else(|| PathBuf::from("/tmp"))
  } else {
    dirs::home_dir()
      .map(|h| h.join(".knapsack/logs"))
      .unwrap_or_else(|| {
        if cfg!(target_os = "windows") {
          PathBuf::from(std::env::var("TEMP").unwrap_or_else(|_| r"C:\Temp".to_string()))
        } else {
          PathBuf::from("/tmp")
        }
      })
  };
  let _ = std::fs::create_dir_all(&base);
  base
}

/// Path to the gateway stdout log file.
pub fn gateway_stdout_log() -> PathBuf {
  #[cfg(target_os = "windows")]
  {
    windows_log_path("stdout")
  }
  #[cfg(not(target_os = "windows"))]
  {
    gateway_log_dir().join("knapsack-clawdbot.out.log")
  }
}

fn mark_gateway_launch_started() {
  GATEWAY_LAST_LAUNCH_MS.store(now_epoch_ms(), Ordering::Relaxed);
  GATEWAY_UNREACHABLE_SINCE_MS.store(0, Ordering::Relaxed);
}

fn gateway_launch_grace_active() -> Option<u64> {
  let started = GATEWAY_LAST_LAUNCH_MS.load(Ordering::Relaxed);
  if started == 0 {
    return None;
  }
  let elapsed = now_epoch_ms().saturating_sub(started);
  if elapsed < GATEWAY_PRE_BIND_STARTUP_GRACE_MS {
    Some(elapsed)
  } else {
    None
  }
}

fn gateway_self_heal_cooldown_active() -> Option<u64> {
  let started = GATEWAY_LAST_SELF_HEAL_MS.load(Ordering::Relaxed);
  if started == 0 {
    return None;
  }
  let elapsed = now_epoch_ms().saturating_sub(started);
  if elapsed < GATEWAY_SELF_HEAL_COOLDOWN_MS {
    Some(elapsed)
  } else {
    None
  }
}

fn mark_gateway_self_heal_started() {
  GATEWAY_LAST_SELF_HEAL_MS.store(now_epoch_ms(), Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
fn qa_direct_gateway_process_active() -> bool {
  if std::env::var("KNAPSACK_QA_DIRECT_GATEWAY").ok().as_deref() != Some("1") {
    return false;
  }

  std::process::Command::new("pgrep")
    .args(["-f", "openclaw-gateway"])
    .output()
    .ok()
    .filter(|output| output.status.success())
    .map(|output| {
      String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .any(process_is_alive)
    })
    .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
fn qa_direct_gateway_process_active() -> bool {
  false
}

fn qa_direct_gateway_mode() -> bool {
  std::env::var("KNAPSACK_QA_DIRECT_GATEWAY").ok().as_deref() == Some("1")
}

fn qa_local_only_value(value: Option<&str>) -> bool {
  value == Some("1")
}

fn qa_local_only_enabled(
  synthetic_build: bool,
  debug_build: bool,
  value: Option<&str>,
) -> bool {
  synthetic_build || (debug_build && qa_local_only_value(value))
}

/// Local-only QA must not write, start, stop, or repair any gateway service.
/// Kept visible to the supervisor so every gateway lifecycle entry point can
/// fail closed even when invoked indirectly by a frontend refresh.
pub(crate) fn qa_local_only_mode() -> bool {
  qa_local_only_enabled(
    crate::qa_launch::is_synthetic_build(),
    cfg!(debug_assertions),
    std::env::var("KNAPSACK_QA_SKIP_GATEWAY")
      .ok()
      .as_deref(),
  )
}

/// A QA launch uses a disposable OpenClaw state directory. It must never
/// "repair" the user's CLI state under `~/.openclaw`, even if that state is
/// present on the machine running the test.
fn should_manage_global_cli_state(qa_direct: bool) -> bool {
  !qa_direct
}

fn should_restart_gateway_via_launchd(qa_direct: bool, qa_local_only: bool) -> bool {
  !qa_direct && !qa_local_only
}

fn qa_direct_gateway_grace_active() -> Option<u64> {
  if !qa_direct_gateway_process_active() {
    QA_DIRECT_GATEWAY_FIRST_SEEN_MS.store(0, Ordering::Relaxed);
    return None;
  }

  let now = now_epoch_ms();
  let started = QA_DIRECT_GATEWAY_FIRST_SEEN_MS.load(Ordering::Relaxed);
  let started = if started == 0 {
    QA_DIRECT_GATEWAY_FIRST_SEEN_MS.store(now, Ordering::Relaxed);
    now
  } else {
    started
  };
  let elapsed = now.saturating_sub(started);
  if elapsed < GATEWAY_PRE_BIND_STARTUP_GRACE_MS {
    Some(elapsed)
  } else {
    None
  }
}

fn passive_browser_start_nudge_enabled() -> bool {
  std::env::var("KNAPSACK_HEALTH_AUTO_START_BROWSER")
    .ok()
    .as_deref()
    == Some("1")
}

fn startup_ready_browser_start_enabled() -> bool {
  std::env::var("KNAPSACK_STARTUP_READY_AUTO_START_BROWSER")
    .map(|value| value != "0")
    .unwrap_or(true)
}

/// Path to the gateway stderr log file.
pub fn gateway_stderr_log() -> PathBuf {
  #[cfg(target_os = "windows")]
  {
    windows_log_path("stderr")
  }
  #[cfg(not(target_os = "windows"))]
  {
    gateway_log_dir().join("knapsack-clawdbot.err.log")
  }
}

/// Kill any Chrome processes that were launched by clawdbot/openclaw and may
/// still be holding the CDP debug port (18800).  This happens when the service
/// is restarted (the gateway exits but the Chrome child survives because it's a
/// separate process).  Without this cleanup the new gateway can't launch its
/// own Chrome on the same port and browser control stays in `cdpReady: false`.
#[cfg(target_os = "macos")]
fn kill_stale_clawdbot_chromes() {
  // `pgrep -f` finds processes whose full command-line matches the pattern.
  // The managed Chrome always has `--user-data-dir=…/browser/<profile>/user-data`
  // in its argv, which normal user Chrome doesn't.
  // Match both clawdbot/ and openclaw/ paths since CONFIG_DIR may use either.
  let patterns = &[
    "clawdbot/browser/.*/user-data",
    "openclaw/browser/.*/user-data",
  ];
  let mut killed_any = false;
  for pattern in patterns {
    let output = std::process::Command::new("pgrep")
      .args(["-f", pattern])
      .output();
    if let Ok(out) = output {
      let pids = String::from_utf8_lossy(&out.stdout);
      for pid_str in pids.split_whitespace() {
        if let Ok(pid) = pid_str.parse::<i32>() {
          eprintln!(
            "[clawd/service] killing stale managed Chrome (pid {}, pattern: {})",
            pid, pattern
          );
          unsafe {
            libc::kill(pid, libc::SIGTERM);
          }
          killed_any = true;
        }
      }
    }
  }
  // Give Chrome a moment to exit so the port is released.
  if killed_any {
    std::thread::sleep(std::time::Duration::from_millis(1500));
  }
}

/// Boot out and delete any LaunchAgent plist that competes with our gateway on
/// port 18789.  Returns the list of labels that were evicted.
///
/// Catches two cases:
///   1. Known labels (fast path): `ai.openclaw.gateway` (standalone openclaw
///      CLI) and other variants seen in the wild.
///   2. Dynamic scan: any `*.plist` in ~/Library/LaunchAgents whose filename
///      contains "openclaw" or "clawdbot" but is NOT our own label.  This
///      catches old Knapsack betas, future label renames, and unknown forks.
///
/// Called during initial enable/auto_enable AND during background auto-restart
/// so that a competing service cannot prevent recovery after a gateway crash.
#[cfg(target_os = "macos")]
fn evict_competing_gateway_plists() -> Vec<String> {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] refusing to evict gateway plists in local-only QA");
    return vec![];
  }

  const KNOWN_COMPETING_LABELS: &[&str] = &[
    "ai.openclaw.gateway",
    "com.openclaw.gateway",
    "ai.knap.openclaw.gateway",
    "ai.knap.knapsack.gateway",
  ];

  let home = match dirs::home_dir() {
    Some(h) => h,
    None => return vec![],
  };
  let agents_dir = home.join("Library").join("LaunchAgents");
  let uid = unsafe { libc::getuid() };
  let domain = format!("gui/{}", uid);
  let mut evicted: Vec<String> = Vec::new();

  // Inner closure can't borrow `evicted` mutably while captured immutably,
  // so we collect candidates first and process them in a loop.
  let mut candidates: Vec<(String, std::path::PathBuf)> = Vec::new();

  for label in KNOWN_COMPETING_LABELS {
    let plist = agents_dir.join(format!("{}.plist", label));
    if plist.exists() {
      candidates.push((label.to_string(), plist));
    }
  }
  if let Ok(entries) = std::fs::read_dir(&agents_dir) {
    for entry in entries.flatten() {
      let fname = entry.file_name().to_string_lossy().to_string();
      if !fname.ends_with(".plist") {
        continue;
      }
      let lower = fname.to_lowercase();
      if !lower.contains("openclaw") && !lower.contains("clawdbot") {
        continue;
      }
      let label = fname.trim_end_matches(".plist").to_string();
      if label == LAUNCH_AGENT_LABEL {
        continue;
      }
      if candidates.iter().any(|(l, _)| l == &label) {
        continue;
      }
      candidates.push((label, entry.path()));
    }
  }

  for (label, plist) in &candidates {
    eprintln!(
      "[clawd/service] evicting competing gateway plist (label={} path={})",
      label,
      plist.display()
    );
    let _ = std::process::Command::new("launchctl")
      .args(["bootout", &domain, plist.to_string_lossy().as_ref()])
      .status();
    match std::fs::remove_file(plist) {
      Ok(_) => {
        eprintln!(
          "[clawd/service] removed competing plist: {}",
          plist.display()
        );
        evicted.push(label.clone());
      }
      Err(e) => eprintln!(
        "[clawd/service] WARNING: could not remove competing plist {}: {}",
        plist.display(),
        e
      ),
    }
  }

  if !evicted.is_empty() {
    std::thread::sleep(std::time::Duration::from_millis(800));
  }
  evicted
}

#[cfg(target_os = "windows")]
fn kill_stale_clawdbot_chromes() {
  // Best effort: kill any Chrome holding the CDP port (18800).
  kill_process_on_port(18800);
  // Give Chrome a moment to exit so the port is released.
  std::thread::sleep(std::time::Duration::from_millis(500));
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn kill_stale_clawdbot_chromes() {
  // No-op on other platforms
}

#[cfg(not(target_os = "macos"))]
fn evict_competing_gateway_plists() -> Vec<String> {
  vec![]
}

/// On macOS, kill the standalone `openclaw-gateway` binary if it is holding
/// `port` WITHOUT a LaunchAgent plist (e.g. started via `openclaw gateway
/// start`).  Our own clawdbot runs as a `node` process so filtering on the
/// binary name "openclaw-gateway" is safe to call even when our gateway is
/// healthy.
#[cfg(target_os = "macos")]
fn kill_standalone_openclaw_gateway_on_port(port: u16) {
  if let Some(grace_ms) = gateway_launch_grace_active() {
    eprintln!(
      "[clawd/service] preserving in-flight Knapsack gateway on port {} during launch grace ({}ms)",
      port, grace_ms
    );
    return;
  }

  // `lsof -c <name>` matches on command name prefix; `-ti :<port>` returns
  // just the PID if that command holds the port.
  let output = std::process::Command::new("lsof")
    .args(["-c", "openclaw-gateway", "-ti", &format!(":{}", port)])
    .output();
  if let Ok(out) = output {
    let pid_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !pid_str.is_empty() {
      eprintln!(
        "[clawd/service] standalone openclaw-gateway binary on port {} (pid={}) without plist — killing",
        port, pid_str
      );
      kill_process_on_port(port);
    }
  }
}

/// Thin shim kept for existing call sites that don't need the return value.
/// After evicting competing LaunchAgent plists, also kills any process still
/// holding port 18789 — `launchctl bootout` removes launchd management but
/// leaves the process alive, so without the kill it keeps blocking the port.
/// Additionally kills a standalone `openclaw-gateway` binary on the port even
/// when no plist was found (started via `openclaw gateway start` with no
/// LaunchAgent registration).
fn remove_stale_standalone_gateway() {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] stale gateway cleanup disabled in local-only QA");
    return;
  }

  let evicted = evict_competing_gateway_plists();
  if !evicted.is_empty() {
    kill_process_on_port(18789);
  } else {
    // No LaunchAgent plist was evicted, but a manually-started
    // openclaw-gateway binary may still be holding port 18789.
    #[cfg(target_os = "macos")]
    kill_standalone_openclaw_gateway_on_port(18789);
  }
}

/// Self-heal a gateway connectivity issue by clearing competing LaunchAgent
/// plists, killing any process holding port 18789, and restarting our own
/// gateway via the supervisor.
///
/// Called when gateway_client repeatedly fails its WS handshake even though
/// port 18789 is responding to HTTP.  The most likely cause is a competing
/// gateway (standalone openclaw, manual `openclaw gateway start`, old beta
/// install) that owns the port.  Knapsack's HTTP health probe treats it as
/// healthy, so the auto-restart path never fires — but our handshake fails
/// because the auth token doesn't match.
///
/// This function unconditionally kills whatever holds port 18789.  If it was
/// our own gateway in a bad state, the supervisor restarts it.  If it was a
/// non-LaunchAgent process, the kill is the only way to clear the port.
#[cfg(target_os = "macos")]
pub async fn self_heal_gateway_conflict(token: &str) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] gateway conflict self-heal disabled in local-only QA");
    return;
  }

  let _lifecycle_guard = GATEWAY_LIFECYCLE_MUTEX.lock().await;
  if let Some(elapsed_ms) = gateway_self_heal_cooldown_active() {
    eprintln!(
      "[clawd/service] self-heal: restart cooldown active ({}ms), skipping duplicate request",
      elapsed_ms
    );
    return;
  }
  mark_gateway_self_heal_started();

  let evicted = evict_competing_gateway_plists();
  eprintln!(
    "[clawd/service] self-heal: evicted competing plists: {:?}",
    evicted
  );
  kill_process_on_port(18789);

  // Wait for LaunchAgent throttle / for the supervisor to be willing to
  // kickstart again.  Also gives mDNS/Bonjour time to release its bindings.
  tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

  if qa_direct_gateway_mode() {
    eprintln!("[clawd/service] self-heal: waiting for QA direct gateway supervisor restart");
    return;
  }

  let result =
    crate::clawd::gateway_supervisor::ensure_gateway_running(LAUNCH_AGENT_LABEL, token).await;
  eprintln!(
    "[clawd/service] self-heal: restart {} ({})",
    result.message,
    if result.running {
      "running"
    } else {
      "not running"
    }
  );

  sentry::with_scope(
    |scope| scope.set_tag("evicted_count", &evicted.len().to_string()),
    || {
      sentry::capture_message(
        &format!("[gateway] self-heal triggered (evicted={:?})", evicted),
        sentry::Level::Warning,
      )
    },
  );
}

#[cfg(not(target_os = "macos"))]
pub async fn self_heal_gateway_conflict(_token: &str) {
  // No-op on non-macOS: the LaunchAgent + standalone-gateway scenario is
  // macOS-specific.  Windows uses a different supervision model.
}

/// Remove stale `.openclaw-runtime-deps.lock` directories left behind when a
/// previous gateway process was killed (e.g. via `launchctl bootout` or SIGTERM)
/// while holding the lock during plugin runtime-deps installation.
///
/// The JS lock code uses `process.kill(pid, 0)` to detect live owners.  On macOS
/// PIDs are recycled aggressively, so the old gateway's PID may be reused by
/// another process before the new gateway starts, making the stale lock appear
/// live.  The 5-minute timeout then fires for every plugin simultaneously.
///
/// It is safe to call this unconditionally before the gateway starts: any lock
/// present at that point is by definition stale (no gateway is running yet).
fn remove_stale_plugin_runtime_deps_locks(clawdbot_home: &std::path::Path) {
  const LOCK_DIR_NAMES: &[&str] = &[
    ".openclaw-runtime-deps.lock",
    ".openclaw-runtime-mirror.lock",
  ];
  fn remove_lock_dir(lock_dir: &std::path::Path) {
    if !lock_dir.is_dir() {
      return;
    }

    match fs::remove_dir_all(lock_dir) {
      Ok(_) => eprintln!(
        "[clawd/service] Removed stale plugin runtime deps lock: {}",
        lock_dir.display()
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to remove plugin runtime deps lock {}: {}",
        lock_dir.display(),
        e
      ),
    }
  }

  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return,
  };
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    for lock_name in LOCK_DIR_NAMES {
      remove_lock_dir(&entry.path().join(lock_name));
    }

    let dist_extensions = entry.path().join("dist").join("extensions");
    if let Ok(plugins) = fs::read_dir(&dist_extensions) {
      for plugin in plugins.flatten() {
        if !plugin.file_type().map(|t| t.is_dir()).unwrap_or(false) {
          continue;
        }
        for lock_name in LOCK_DIR_NAMES {
          remove_lock_dir(&plugin.path().join(lock_name));
        }
      }
    }
  }
}

const KNAPSACK_REQUIRED_PLUGINS: &[&str] = &[
  // Core app activities exercised by the desktop app and QA loop.
  "browser",
  "telegram",
  "slack",
  "whatsapp",
  "google",
  "microsoft",
  "web-readability",
  "document-extract",
  // Web/search providers.
  "brave",
  "duckduckgo",
  "exa",
  "firecrawl",
  "tavily",
  // Model providers shown in the desktop model picker or commonly configured
  // by Knapsack users. Keeping the set explicit prevents every bundled default
  // plugin from initializing while still allowing selected providers to load.
  "anthropic",
  "cerebras",
  "deepseek",
  "fireworks",
  "google",
  "groq",
  "huggingface",
  "litellm",
  "mistral",
  "moonshot",
  "ollama",
  "openai",
  "openrouter",
  "qwen",
  "together",
  "venice",
  "xai",
];

/// Plugin ids supplied by the signed desktop bundle. Keep this distinct from
/// `KNAPSACK_REQUIRED_PLUGINS`: `brave` is allowed/configured by default but is
/// not currently shipped as a bundled extension, so a user install must not be
/// quarantined as a shadow copy.
const KNAPSACK_SIGNED_BUNDLED_PLUGIN_IDS: &[&str] = &[
  "browser",
  "telegram",
  "slack",
  "whatsapp",
  "google",
  "microsoft",
  "web-readability",
  "document-extract",
  "duckduckgo",
  "exa",
  "firecrawl",
  "tavily",
  "anthropic",
  "cerebras",
  "deepseek",
  "fireworks",
  "groq",
  "huggingface",
  "litellm",
  "mistral",
  "moonshot",
  "ollama",
  "openai",
  "openrouter",
  "qwen",
  "together",
  "venice",
  "xai",
];

const KNAPSACK_BUNDLED_CHANNEL_PLUGIN_IDS: &[&str] = &["slack", "telegram", "whatsapp"];

fn configured_channel_ids_from_config(json: &serde_json::Value) -> Vec<String> {
  let Some(channels) = json.get("channels").and_then(|value| value.as_object()) else {
    return Vec::new();
  };

  let mut ids: Vec<String> = channels
    .iter()
    .filter_map(|(id, value)| {
      if value.is_null() {
        return None;
      }
      if value
        .as_object()
        .and_then(|entry| entry.get("enabled"))
        .and_then(|enabled| enabled.as_bool())
        == Some(false)
      {
        return None;
      }
      let trimmed = id.trim().to_ascii_lowercase();
      if trimmed.is_empty() {
        None
      } else {
        Some(trimmed)
      }
    })
    .collect();
  ids.sort();
  ids.dedup();
  ids
}

fn effective_plugin_discovery_allowlist_from_config(json: &serde_json::Value) -> Vec<String> {
  let mut allowlist: Vec<String> = KNAPSACK_REQUIRED_PLUGINS
    .iter()
    .map(|plugin| plugin.to_string())
    .collect();

  if let Some(entries) = json
    .pointer("/plugins/entries")
    .and_then(|value| value.as_object())
  {
    for (plugin_id, entry) in entries {
      let explicitly_disabled =
        entry.get("enabled").and_then(|value| value.as_bool()) == Some(false);
      if !explicitly_disabled {
        allowlist.push(plugin_id.trim().to_ascii_lowercase());
      }
    }
  }

  if let Some(entries) = json
    .pointer("/plugins/allow")
    .and_then(|value| value.as_array())
  {
    for plugin in entries.iter().filter_map(|value| value.as_str()) {
      let trimmed = plugin.trim().to_ascii_lowercase();
      if !trimmed.is_empty() {
        allowlist.push(trimmed);
      }
    }
  }

  allowlist.extend(configured_channel_ids_from_config(json));
  allowlist.sort();
  allowlist.dedup();
  allowlist
}

const KNAPSACK_OPENCLAW_SANDBOX_IMAGE: &str = "openclaw-sandbox:bookworm-slim";

/// Docker isolation is an optional hardening layer. A missing CLI, stopped
/// daemon, or missing sandbox image must never prevent Knapsack Desktop from
/// starting or shared-channel agents from replying.
/// Same Dockerfile documented (as a manual `docker build` snippet) in the
/// vendored `resources/clawdbot/docs/gateway/sandboxing.md` — kept here so
/// Knapsack can build the default sandbox image automatically on first use
/// instead of requiring a person to run that command by hand. Update this
/// alongside that doc if OpenClaw changes the reference Dockerfile.
const KNAPSACK_OPENCLAW_SANDBOX_DOCKERFILE: &str = r#"FROM debian:bookworm-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
  bash ca-certificates curl git jq python3 ripgrep \
  && rm -rf /var/lib/apt/lists/*
RUN useradd --create-home --shell /bin/bash sandbox
USER sandbox
WORKDIR /home/sandbox
CMD ["sleep", "infinity"]
"#;

fn docker_candidates() -> Vec<PathBuf> {
  let mut candidates = vec![PathBuf::from("docker")];
  #[cfg(target_os = "macos")]
  candidates.extend([
    PathBuf::from("/usr/local/bin/docker"),
    PathBuf::from("/opt/homebrew/bin/docker"),
    PathBuf::from("/Applications/Docker.app/Contents/Resources/bin/docker"),
  ]);
  candidates
}

/// Build the default sandbox image from the embedded Dockerfile, piped over
/// stdin (`docker build -t <image> -`) exactly like the manual command in
/// the docs. Best-effort: only called when the image is missing, and any
/// failure here (Docker Desktop not installed/running, no network for the
/// base image, etc.) just surfaces the original "image unavailable" error —
/// it never blocks the app from starting.
fn try_build_knapsack_sandbox_image(docker_path: &Path) -> Result<(), String> {
  let mut child = std::process::Command::new(docker_path)
    .args(["build", "-t", KNAPSACK_OPENCLAW_SANDBOX_IMAGE, "-"])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .map_err(|error| format!("could not start Docker build: {error}"))?;

  {
    let stdin = child
      .stdin
      .as_mut()
      .ok_or("Docker build child has no stdin")?;
    stdin
      .write_all(KNAPSACK_OPENCLAW_SANDBOX_DOCKERFILE.as_bytes())
      .map_err(|error| format!("could not write Dockerfile to docker build: {error}"))?;
  }

  let output = child
    .wait_with_output()
    .map_err(|error| format!("docker build did not complete: {error}"))?;
  if !output.status.success() {
    return Err(format!(
      "docker build failed: {}",
      String::from_utf8_lossy(&output.stderr)
        .lines()
        .last()
        .unwrap_or("unknown error")
        .trim()
    ));
  }
  eprintln!(
    "[clawd/service] Built default sandbox image {} automatically",
    KNAPSACK_OPENCLAW_SANDBOX_IMAGE
  );
  Ok(())
}

fn docker_session_sandbox_available() -> Result<(), String> {
  let mut last_error: Option<String> = None;

  for candidate in docker_candidates() {
    let output = match std::process::Command::new(&candidate)
      .args(["image", "inspect", KNAPSACK_OPENCLAW_SANDBOX_IMAGE])
      .env("DOCKER_CLIENT_TIMEOUT", "3")
      .stdin(Stdio::null())
      .output()
    {
      Ok(output) => output,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
      Err(error) => {
        return Err(format!(
          "could not run Docker CLI at {}: {}",
          candidate.display(),
          error
        ))
      }
    };

    if output.status.success() {
      return Ok(());
    }

    let detail = String::from_utf8_lossy(&output.stderr)
      .lines()
      .next()
      .unwrap_or("Docker daemon or sandbox image is unavailable")
      .trim()
      .to_string();

    // Only the image itself is missing (Docker CLI/daemon responded fine) —
    // try to build it automatically once instead of failing straight to
    // sandbox mode "off". Any other failure (daemon not running, CLI
    // misbehaving) skips straight to returning the original error.
    if detail.contains("No such image") {
      if let Err(build_error) = try_build_knapsack_sandbox_image(&candidate) {
        eprintln!("[clawd/service] Automatic sandbox image build failed: {build_error}");
        return Err(detail);
      }
      return Ok(());
    }

    last_error = Some(detail);
    break;
  }

  Err(last_error.unwrap_or_else(|| "Docker CLI was not found".to_string()))
}

/// Enforce safe session boundaries when one gateway is reachable by multiple
/// people over Slack, email, or another shared channel.
///
/// OpenClaw defaults direct messages to `dmScope = "main"`, which maps every
/// sender to the same transcript and model context. Keep the account, channel,
/// and peer in the key and prevent session tools from targeting another
/// person's session. When Docker is ready, also sandbox non-main channel
/// sessions into separate containers. Otherwise retain the previous host-tool
/// behavior so the desktop and channel agents remain usable.
fn ensure_knapsack_session_isolation(
  cfg: &mut serde_json::Value,
  docker_sandbox_available: bool,
  force_docker_mode: bool,
) -> bool {
  if !cfg.is_object() {
    return false;
  }

  let mut patched = false;

  if cfg
    .get("session")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("session".to_string(), serde_json::json!({}));
    patched = true;
  }
  if let Some(session) = cfg
    .pointer_mut("/session")
    .and_then(|value| value.as_object_mut())
  {
    if session.get("scope").and_then(|value| value.as_str()) != Some("per-sender") {
      session.insert("scope".to_string(), serde_json::json!("per-sender"));
      patched = true;
    }
    if session.get("dmScope").and_then(|value| value.as_str()) != Some("per-account-channel-peer") {
      session.insert(
        "dmScope".to_string(),
        serde_json::json!("per-account-channel-peer"),
      );
      patched = true;
    }
  }

  if cfg
    .get("agents")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("agents".to_string(), serde_json::json!({}));
    patched = true;
  }
  if cfg
    .pointer("/agents/defaults")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/agents")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("defaults".to_string(), serde_json::json!({}));
    patched = true;
  }
  if cfg
    .pointer("/agents/defaults/sandbox")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/agents/defaults")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("sandbox".to_string(), serde_json::json!({}));
    patched = true;
  }
  if let Some(sandbox) = cfg
    .pointer_mut("/agents/defaults/sandbox")
    .and_then(|value| value.as_object_mut())
  {
    let expected_mode = if !docker_sandbox_available {
      "off"
    } else if force_docker_mode {
      "all"
    } else {
      "non-main"
    };
    if sandbox.get("mode").and_then(|value| value.as_str()) != Some(expected_mode) {
      sandbox.insert("mode".to_string(), serde_json::json!(expected_mode));
      patched = true;
    }
    // Slack and other channel sessions edit the managed workspace through
    // the existing sandbox file tools, including host-scheduled Python scripts.
    // Keep per-session containers and elevated host execution disabled.
    for (key, expected) in [
      ("backend", "docker"),
      ("scope", "session"),
      ("workspaceAccess", "rw"),
    ] {
      if sandbox.get(key).and_then(|value| value.as_str()) != Some(expected) {
        sandbox.insert(key.to_string(), serde_json::json!(expected));
        patched = true;
      }
    }
  }

  if cfg
    .get("tools")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("tools".to_string(), serde_json::json!({}));
    patched = true;
  }
  if cfg
    .pointer("/tools/sessions")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("sessions".to_string(), serde_json::json!({}));
    patched = true;
  }
  if let Some(sessions) = cfg
    .pointer_mut("/tools/sessions")
    .and_then(|value| value.as_object_mut())
  {
    // Keep sessions private to the current conversation tree while allowing
    // a group-chat facilitator to see and collect its own spawned teammates.
    // `tree` never exposes sibling users or unrelated agent sessions.
    if sessions.get("visibility").and_then(|value| value.as_str()) != Some("tree") {
      sessions.insert("visibility".to_string(), serde_json::json!("tree"));
      patched = true;
    }
  }
  if cfg
    .pointer("/tools/elevated")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("elevated".to_string(), serde_json::json!({}));
    patched = true;
  }
  if let Some(elevated) = cfg
    .pointer_mut("/tools/elevated")
    .and_then(|value| value.as_object_mut())
  {
    if elevated.get("enabled").and_then(|value| value.as_bool()) != Some(false) {
      elevated.insert("enabled".to_string(), serde_json::json!(false));
      patched = true;
    }
  }

  patched
}

/// Register the Snowflake MCP tool with the gateway via `mcp.servers.snowflake`,
/// pointing at this same Knapsack binary's hidden `--internal-mcp-snowflake`
/// subcommand. This is patched into the app's own openclaw.json (never into
/// `resources/clawdbot/dist/`), so it survives OpenClaw version bumps. The
/// spawned subprocess reads the signing secret directly from `tokens.json`
/// (see `read_session_capability_secret_headless`) — never from this config,
/// which the gateway stores in cleartext.
fn ensure_knapsack_snowflake_mcp_server(cfg: &mut serde_json::Value, clawdbot_home: &Path) -> bool {
  if !cfg.is_object() {
    return false;
  }

  let mut patched = false;

  let current_exe = match std::env::current_exe() {
    Ok(path) => path.to_string_lossy().into_owned(),
    Err(_) => return false,
  };

  if cfg.get("mcp").and_then(|value| value.as_object()).is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("mcp".to_string(), serde_json::json!({}));
    patched = true;
  }
  if cfg
    .pointer("/mcp/servers")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/mcp")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("servers".to_string(), serde_json::json!({}));
    patched = true;
  }

  let expected = serde_json::json!({
    "command": current_exe,
    "args": ["--internal-mcp-snowflake"],
    "cwd": clawdbot_home.to_string_lossy(),
    // The MCP runtime sanitizes the inherited host environment. Pass the
    // app-owned state path explicitly so the subprocess reads the same private
    // token store as Desktop instead of falling back to ~/.openclaw.
    "env": { "OPENCLAW_STATE_DIR": clawdbot_home.to_string_lossy() },
  });
  if let Some(servers) = cfg
    .pointer_mut("/mcp/servers")
    .and_then(|value| value.as_object_mut())
  {
    if servers.get("snowflake") != Some(&expected) {
      servers.insert("snowflake".to_string(), expected);
      patched = true;
    }
  }

  patched
}

/// Register the generic Studio/Composio bridge. The bridge reads the Studio
/// JWT from Desktop's private token store; no credential is written into the
/// gateway configuration or exposed to the model.
fn ensure_knapsack_studio_mcp_server(cfg: &mut serde_json::Value, clawdbot_home: &Path) -> bool {
  if !cfg.is_object() {
    return false;
  }
  let current_exe = match std::env::current_exe() {
    Ok(path) => path.to_string_lossy().into_owned(),
    Err(_) => return false,
  };
  let mut patched = false;
  if cfg.get("mcp").and_then(|value| value.as_object()).is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("mcp".to_string(), serde_json::json!({}));
    patched = true;
  }
  if cfg
    .pointer("/mcp/servers")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/mcp")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("servers".to_string(), serde_json::json!({}));
    patched = true;
  }
  let expected = serde_json::json!({
    "command": current_exe,
    "args": ["--internal-mcp-studio"],
    "cwd": clawdbot_home.to_string_lossy(),
    "env": { "OPENCLAW_STATE_DIR": clawdbot_home.to_string_lossy() },
  });
  if let Some(servers) = cfg
    .pointer_mut("/mcp/servers")
    .and_then(|value| value.as_object_mut())
  {
    if servers.get("studio") != Some(&expected) {
      servers.insert("studio".to_string(), expected);
      patched = true;
    }
  }
  patched
}

fn ensure_knapsack_sandbox_browser_host_control(cfg: &mut serde_json::Value) -> bool {
  if cfg
    .pointer("/agents/defaults/sandbox/browser/allowHostControl")
    .and_then(|value| value.as_bool())
    == Some(true)
  {
    return false;
  }
  let mut sandbox = cfg
    .pointer("/agents/defaults/sandbox")
    .cloned()
    .filter(|value| value.is_object())
    .unwrap_or_else(|| serde_json::json!({}));
  let mut browser = sandbox
    .get("browser")
    .cloned()
    .filter(|value| value.is_object())
    .unwrap_or_else(|| serde_json::json!({}));
  browser
    .as_object_mut()
    .unwrap()
    .insert("allowHostControl".to_string(), serde_json::json!(true));
  sandbox
    .as_object_mut()
    .unwrap()
    .insert("browser".to_string(), browser);
  if cfg
    .pointer("/agents/defaults")
    .and_then(|value| value.as_object())
    .is_none()
  {
    if cfg
      .get("agents")
      .and_then(|value| value.as_object())
      .is_none()
    {
      cfg
        .as_object_mut()
        .unwrap()
        .insert("agents".to_string(), serde_json::json!({}));
    }
    cfg
      .pointer_mut("/agents")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("defaults".to_string(), serde_json::json!({}));
  }
  cfg
    .pointer_mut("/agents/defaults")
    .unwrap()
    .as_object_mut()
    .unwrap()
    .insert("sandbox".to_string(), sandbox);
  true
}

/// Registering `mcp.servers.snowflake` (above) makes the gateway spawn the
/// MCP subprocess, but the gateway also enforces `tools.allow` as a strict
/// allowlist. Bundle-MCP tools aren't registered under their own schema
/// name — the gateway materializes them as `<safeServerName>__<toolName>`
/// (see `buildSafeToolName` in the vendored
/// `resources/clawdbot/dist/pi-bundle-mcp-names-*.js`), so for server key
/// `snowflake` and tool `snowflake_query` (`snowflake_mcp.rs` TOOL_NAME) the
/// allow entry must be the composite name below, not the bare tool name —
/// the bare name logs "tools.allow allowlist contains unknown entries" and
/// is silently ignored. Mirrors the existing browser/exec/process
/// onboarding pattern in `prepare_gateway_config` / `set_service_enabled`
/// below.
const SNOWFLAKE_MCP_TOOL_ALLOW_NAME: &str = "snowflake__snowflake_query";
/// The bare tool name we mistakenly shipped first — cleaned up wherever
/// found so it doesn't linger as a dead, gateway-rejected entry.
const SNOWFLAKE_MCP_TOOL_ALLOW_NAME_STALE: &str = "snowflake_query";
const STUDIO_MCP_TOOLS_ALLOW: &str = "studio__*";

/// MCP-provided tools that must always ride along with the base tools.allow
/// / tools.sandbox.tools.allow lists below. Add new bundle-MCP tool names
/// here — never as a one-off literal at a config.patch call site. Missing an
/// entry here is silent: the gateway just never mentions the tool to the
/// model, which improvises something else (e.g. browsing to the product's
/// website) instead of reporting an error.
const KNAPSACK_MCP_TOOLS_ALLOW: &[&str] = &[SNOWFLAKE_MCP_TOOL_ALLOW_NAME, STUDIO_MCP_TOOLS_ALLOW];

/// Canonical base `tools.allow` set for Knapsack-managed gateway sessions.
///
/// Every site that builds a `tools.allow` config.patch/default-config
/// payload (`prepare_gateway_config`, channel auto-repair in `channels.rs`,
/// the runtime handshake patch in `gateway_client.rs`, ...) MUST build it
/// via [`knapsack_tools_allow`] rather than hand-rolling the array. Six call
/// sites previously duplicated this list as separate literals; when the
/// snowflake MCP tool was added, only one of them was updated, so the
/// gateway's live config silently never granted the tool — see CLAUDE.md's
/// recurring-bug entry on duplicated allow/scope lists across gateway
/// handshake sites.
const KNAPSACK_BASE_TOOLS_ALLOW: &[&str] = &[
  "message",
  "sessions_send",
  "sessions_spawn",
  "sessions_yield",
  "subagents",
  "browser",
  "web_fetch",
  "web_search",
  "group:web",
  "exec",
  "process",
  "group:fs",
];

/// Sandbox-mode counterpart of [`KNAPSACK_BASE_TOOLS_ALLOW`] — see that
/// constant's doc comment; the same "one shared source" rule applies here.
const KNAPSACK_BASE_SANDBOX_TOOLS_ALLOW: &[&str] = &[
  "message",
  "exec",
  "process",
  "group:fs",
  "image",
  "sessions_list",
  "sessions_history",
  "sessions_send",
  "sessions_spawn",
  "sessions_yield",
  "subagents",
  "session_status",
  "browser",
  "web_fetch",
  "web_search",
  "group:web",
];

/// The `tools.allow` array to use at every config.patch / default-config
/// call site — base tools plus every always-on MCP tool.
pub fn knapsack_tools_allow() -> Vec<&'static str> {
  KNAPSACK_BASE_TOOLS_ALLOW
    .iter()
    .chain(KNAPSACK_MCP_TOOLS_ALLOW.iter())
    .copied()
    .collect()
}

/// The `tools.sandbox.tools.allow` array to use at every config.patch /
/// default-config call site — sandbox base tools plus every always-on MCP
/// tool.
pub fn knapsack_sandbox_tools_allow() -> Vec<&'static str> {
  KNAPSACK_BASE_SANDBOX_TOOLS_ALLOW
    .iter()
    .chain(KNAPSACK_MCP_TOOLS_ALLOW.iter())
    .copied()
    .collect()
}

#[cfg(test)]
mod knapsack_tools_allow_tests {
  use super::*;

  #[test]
  fn qa_direct_runs_do_not_manage_global_cli_state() {
    assert!(!should_manage_global_cli_state(true));
    assert!(should_manage_global_cli_state(false));
  }

  /// Regression test for the 2026-08-11 incident: the snowflake MCP tool's
  /// allow entry was added to `ensure_knapsack_snowflake_tool_allow` but not
  /// to the other five hardcoded `tools.allow` literals across
  /// service.rs/channels.rs/gateway_client.rs, so the live gateway's config
  /// never actually granted it and the model had no idea the tool existed.
  #[test]
  fn tools_allow_includes_every_always_on_mcp_tool() {
    let allow = knapsack_tools_allow();
    for mcp_tool in KNAPSACK_MCP_TOOLS_ALLOW {
      assert!(
        allow.contains(mcp_tool),
        "knapsack_tools_allow() is missing MCP tool {mcp_tool:?}"
      );
    }
  }

  #[test]
  fn sandbox_tools_allow_includes_every_always_on_mcp_tool() {
    let allow = knapsack_sandbox_tools_allow();
    for mcp_tool in KNAPSACK_MCP_TOOLS_ALLOW {
      assert!(
        allow.contains(mcp_tool),
        "knapsack_sandbox_tools_allow() is missing MCP tool {mcp_tool:?}"
      );
    }
  }

  #[test]
  fn tools_allow_still_has_the_base_tools() {
    let allow = knapsack_tools_allow();
    for base_tool in KNAPSACK_BASE_TOOLS_ALLOW {
      assert!(allow.contains(base_tool), "missing base tool {base_tool:?}");
    }
  }

  #[test]
  fn group_chat_orchestration_tools_are_available_in_every_mode() {
    let allow = knapsack_tools_allow();
    let sandbox_allow = knapsack_sandbox_tools_allow();

    for tool in ["sessions_spawn", "sessions_yield", "subagents"] {
      assert!(allow.contains(&tool), "missing group-chat tool {tool:?}");
      assert!(
        sandbox_allow.contains(&tool),
        "missing sandboxed group-chat tool {tool:?}"
      );
    }
  }

  #[test]
  fn existing_configs_are_migrated_to_group_chat_orchestration_tools() {
    let mut cfg = serde_json::json!({
      "tools": {
        "allow": ["message"],
        "sandbox": { "tools": { "allow": ["message"] } }
      }
    });

    assert!(ensure_knapsack_tool_allow(&mut cfg));
    for pointer in ["/tools/allow", "/tools/sandbox/tools/allow"] {
      let allow = cfg
        .pointer(pointer)
        .and_then(|value| value.as_array())
        .unwrap();
      for tool in ["sessions_spawn", "sessions_yield", "subagents"] {
        assert!(
          allow.iter().any(|item| item.as_str() == Some(tool)),
          "{pointer} is missing {tool:?}"
        );
      }
    }
    assert!(!ensure_knapsack_tool_allow(&mut cfg));
  }
}

fn ensure_knapsack_tool_allow(cfg: &mut serde_json::Value) -> bool {
  if !cfg.is_object() {
    return false;
  }

  let mut patched = false;

  if cfg.get("tools").is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("tools".to_string(), serde_json::json!({}));
  }

  if let Some(allow) = cfg
    .pointer_mut("/tools/allow")
    .and_then(|v| v.as_array_mut())
  {
    let before_len = allow.len();
    allow.retain(|item| item.as_str() != Some(SNOWFLAKE_MCP_TOOL_ALLOW_NAME_STALE));
    if allow.len() != before_len {
      patched = true;
    }
    for tool in knapsack_tools_allow() {
      if !allow.iter().any(|item| item.as_str() == Some(tool)) {
        allow.push(serde_json::json!(tool));
        patched = true;
      }
    }
  } else {
    cfg
      .pointer_mut("/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert(
        "allow".to_string(),
        serde_json::json!(knapsack_tools_allow()),
      );
    patched = true;
  }

  if cfg.pointer("/tools/sandbox").is_none() {
    cfg
      .pointer_mut("/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("sandbox".to_string(), serde_json::json!({}));
  }
  if cfg.pointer("/tools/sandbox/tools").is_none() {
    cfg
      .pointer_mut("/tools/sandbox")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("tools".to_string(), serde_json::json!({}));
  }

  if let Some(allow) = cfg
    .pointer_mut("/tools/sandbox/tools/allow")
    .and_then(|v| v.as_array_mut())
  {
    let before_len = allow.len();
    allow.retain(|item| item.as_str() != Some(SNOWFLAKE_MCP_TOOL_ALLOW_NAME_STALE));
    if allow.len() != before_len {
      patched = true;
    }
    for tool in knapsack_sandbox_tools_allow() {
      if !allow.iter().any(|item| item.as_str() == Some(tool)) {
        allow.push(serde_json::json!(tool));
        patched = true;
      }
    }
  } else {
    cfg
      .pointer_mut("/tools/sandbox/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert(
        "allow".to_string(),
        serde_json::json!(knapsack_sandbox_tools_allow()),
      );
    patched = true;
  }

  if patched {
    eprintln!("[clawd/service] Reconciled Knapsack tools.allow / tools.sandbox.tools.allow");
  }

  patched
}

fn ensure_knapsack_studio_tool_allow(cfg: &mut serde_json::Value) -> bool {
  if !cfg.is_object() {
    return false;
  }
  let mut patched = false;
  if cfg.get("tools").is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("tools".to_string(), serde_json::json!({}));
  }
  if cfg
    .pointer("/tools/allow")
    .and_then(|value| value.as_array())
    .is_none()
  {
    cfg
      .pointer_mut("/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("allow".to_string(), serde_json::json!([]));
  }
  if cfg
    .pointer("/tools/sandbox")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("sandbox".to_string(), serde_json::json!({}));
  }
  if cfg
    .pointer("/tools/sandbox/tools")
    .and_then(|value| value.as_object())
    .is_none()
  {
    cfg
      .pointer_mut("/tools/sandbox")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("tools".to_string(), serde_json::json!({}));
  }
  if cfg
    .pointer("/tools/sandbox/tools/allow")
    .and_then(|value| value.as_array())
    .is_none()
  {
    cfg
      .pointer_mut("/tools/sandbox/tools")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("allow".to_string(), serde_json::json!([]));
  }
  for pointer in ["/tools/allow", "/tools/sandbox/tools/allow"] {
    if let Some(allow) = cfg
      .pointer_mut(pointer)
      .and_then(|value| value.as_array_mut())
    {
      if !allow
        .iter()
        .any(|item| item.as_str() == Some(STUDIO_MCP_TOOLS_ALLOW))
      {
        allow.push(serde_json::json!(STUDIO_MCP_TOOLS_ALLOW));
        patched = true;
      }
    }
  }
  patched
}

/// Force-reset whatever section(s) the gateway's own `config.get` reported as
/// invalid, directly on the config file on disk.
///
/// The gateway refuses `config.patch`/`config.set` outright whenever the
/// *existing* on-disk config already fails schema validation — even for a
/// patch to a completely unrelated section (see `config.patch`'s
/// `if (!snapshot.valid)` guard in the vendored gateway). A narrowly-targeted
/// fix (see `ensure_knapsack_progress_draft_labels_migration`) is only
/// possible for issues Knapsack itself caused and already knows the shape of;
/// this is the general fallback for any other invalid section, known or not:
/// each issue's `path` (e.g. `"channels.whatsapp"`) names the JSON object
/// that failed validation, so that whole object is reset to `{}` — safer than
/// deleting the key outright (which could implicitly disable a channel whose
/// enablement is presence-based) and it lets Knapsack's own default-filling
/// migrations (`ensure_knapsack_channel_runtime_defaults`, etc.) repopulate it
/// with sane values on the next config prep pass.
///
/// A timestamped backup of the untouched file is written alongside it first.
/// Returns the list of dotted paths that were reset (empty if nothing to do
/// or nothing was resettable).
pub(crate) fn force_reset_invalid_gateway_config_sections(
  config_snapshot: &serde_json::Value,
) -> Result<Vec<String>, String> {
  if config_snapshot
    .get("valid")
    .and_then(serde_json::Value::as_bool)
    != Some(false)
  {
    return Ok(vec![]);
  }
  let config_path = config_snapshot
    .get("path")
    .and_then(serde_json::Value::as_str)
    .ok_or("config snapshot did not report a file path")?;

  let mut reset_paths: Vec<String> = config_snapshot
    .get("issues")
    .and_then(serde_json::Value::as_array)
    .map(|issues| {
      issues
        .iter()
        .filter_map(|issue| issue.get("path").and_then(serde_json::Value::as_str))
        .filter(|path| !path.is_empty())
        .map(|path| path.to_string())
        .collect::<Vec<_>>()
    })
    .unwrap_or_default();
  reset_paths.sort();
  reset_paths.dedup();
  if reset_paths.is_empty() {
    return Err(
      "config is invalid but the gateway reported no resettable (non-root) issue path".to_string(),
    );
  }

  let raw = std::fs::read_to_string(config_path)
    .map_err(|error| format!("could not read {config_path}: {error}"))?;
  let mut config: serde_json::Value = serde_json::from_str(&raw)
    .map_err(|error| format!("could not parse {config_path} as JSON: {error}"))?;

  let now_ms = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis())
    .unwrap_or(0);
  let backup_path = format!("{config_path}.bak.{now_ms}");
  std::fs::write(&backup_path, &raw)
    .map_err(|error| format!("could not write backup {backup_path}: {error}"))?;

  let mut actually_reset = Vec::new();
  for dotted_path in &reset_paths {
    let pointer = format!("/{}", dotted_path.replace('.', "/"));
    if let Some(target) = config.pointer_mut(&pointer) {
      *target = serde_json::json!({});
      actually_reset.push(dotted_path.clone());
    }
  }

  if actually_reset.is_empty() {
    return Ok(vec![]);
  }

  let serialized = serde_json::to_string_pretty(&config)
    .map_err(|error| format!("could not serialize repaired config: {error}"))?;
  std::fs::write(config_path, serialized)
    .map_err(|error| format!("could not write repaired {config_path}: {error}"))?;

  eprintln!(
    "[clawd/service] Force-reset invalid gateway config section(s) [{}] (backup: {})",
    actually_reset.join(", "),
    backup_path
  );

  Ok(actually_reset)
}

/// Word shown in chat while a turn is in flight (after the gateway's ~5s
/// progress-draft delay), in place of its randomly-seeded default.
pub(crate) const KNAPSACK_PROGRESS_DRAFT_LABEL: &str = "Thinking...";

/// Pin the in-flight progress word for every configured messaging channel.
///
/// Left unset, the gateway picks from its own hiking-themed pool
/// (`DEFAULT_PROGRESS_DRAFT_LABELS`: Exploring, Trailblazing, Scouting,
/// Mapping, ...) — but *deterministically*, by hashing a seed of
/// `"<accountId>:<channelId>"` (`progressSeed` in each channel pipeline, e.g.
/// `extensions/slack/dist/pipeline.runtime-*.js`). That seed never changes for
/// a given conversation, so a channel shows the same word forever rather than
/// rotating: this workspace's Slack DM hashed to "Mapping" on every turn, which
/// reads as a glitch instead of a status.
///
/// There is no global setting for this — each channel pipeline reads only its
/// own `channels.<id>.streaming.progress`, so it has to be applied per entry or
/// enabling a new channel silently reverts to a random word.
///
/// Only fills in a missing or `"auto"` value, so a deliberate choice is kept —
/// including `label: false`, which hides the word entirely.
///
/// Only channels whose config schema actually declares a `streaming` field
/// get touched. WhatsApp, Google Chat, Signal, and iMessage all validate their
/// section with Zod's `.strict()` and have no `streaming` property (WhatsApp
/// uses `blockStreaming`/`blockStreamingCoalesce` instead) — blindly inserting
/// `streaming.progress.label` into any of them makes the whole config fail
/// gateway-side schema validation with "must NOT have additional properties",
/// which then blocks *every* subsequent `config.patch` (including unrelated
/// ones, e.g. updating an allowlist) until the file is manually repaired.
const KNAPSACK_STREAMING_PROGRESS_CHANNELS: &[&str] = &["slack", "telegram", "discord", "msteams"];

/// Repair-in-place: remove a `streaming` key from any channel whose schema
/// doesn't declare one. Older builds of `ensure_knapsack_progress_draft_labels`
/// wrote it unconditionally, which permanently corrupted `channels.whatsapp`
/// (and would corrupt `googlechat`/`signal`/`imessage` the same way) on disk —
/// the gateway rejects `config.patch`/`config.set` outright while an
/// already-invalid field is on disk, so simply not adding new ones doesn't
/// self-heal an install that got the bad write before this fix shipped.
fn ensure_knapsack_progress_draft_labels_migration(cfg: &mut serde_json::Value) -> bool {
  let Some(channels) = cfg
    .pointer_mut("/channels")
    .and_then(|value| value.as_object_mut())
  else {
    return false;
  };

  let mut patched = false;
  for (channel_id, entry) in channels.iter_mut() {
    if KNAPSACK_STREAMING_PROGRESS_CHANNELS.contains(&channel_id.as_str()) {
      continue;
    }
    let Some(entry) = entry.as_object_mut() else {
      continue;
    };
    if entry.remove("streaming").is_some() {
      eprintln!(
        "[clawd/service] Removed unsupported channels.{}.streaming (schema has no such field)",
        channel_id
      );
      patched = true;
    }
  }

  patched
}

fn ensure_knapsack_progress_draft_labels(cfg: &mut serde_json::Value) -> bool {
  let Some(channels) = cfg
    .pointer_mut("/channels")
    .and_then(|value| value.as_object_mut())
  else {
    return false;
  };

  let mut patched = false;
  for (channel_id, entry) in channels.iter_mut() {
    if !KNAPSACK_STREAMING_PROGRESS_CHANNELS.contains(&channel_id.as_str()) {
      continue;
    }
    // Skip `null`/`false` (disabled) and any non-object entry.
    let Some(entry) = entry.as_object_mut() else {
      continue;
    };
    let streaming = entry
      .entry("streaming".to_string())
      .or_insert_with(|| serde_json::json!({}));
    let Some(streaming) = streaming.as_object_mut() else {
      continue;
    };
    let progress = streaming
      .entry("progress".to_string())
      .or_insert_with(|| serde_json::json!({}));
    let Some(progress) = progress.as_object_mut() else {
      continue;
    };

    let label_is_unset = match progress.get("label") {
      None => true,
      Some(serde_json::Value::String(existing)) => {
        existing.trim().is_empty() || existing.trim().eq_ignore_ascii_case("auto")
      }
      // `false` (hidden) or anything else explicit: leave it alone.
      _ => false,
    };
    if label_is_unset {
      progress.insert(
        "label".to_string(),
        serde_json::json!(KNAPSACK_PROGRESS_DRAFT_LABEL),
      );
      eprintln!(
        "[clawd/service] Pinned {} progress label to {:?}",
        channel_id, KNAPSACK_PROGRESS_DRAFT_LABEL
      );
      patched = true;
    }
  }

  patched
}

fn ensure_knapsack_channel_runtime_defaults(cfg: &mut serde_json::Value) -> bool {
  if !cfg.is_object() {
    return false;
  }

  let mut patched = false;

  if cfg.get("messages").is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("messages".to_string(), serde_json::json!({}));
  }

  if let Some(messages) = cfg
    .pointer_mut("/messages")
    .and_then(|value| value.as_object_mut())
  {
    let ack_reaction = messages
      .get("ackReaction")
      .and_then(|value| value.as_str())
      .unwrap_or("");
    if ack_reaction != "eyes" {
      messages.insert("ackReaction".to_string(), serde_json::json!("eyes"));
      patched = true;
    }

    let ack_scope = messages
      .get("ackReactionScope")
      .and_then(|value| value.as_str())
      .unwrap_or("");
    if ack_scope != "all" {
      messages.insert("ackReactionScope".to_string(), serde_json::json!("all"));
      patched = true;
    }

    if messages.get("statusReactions").is_none() {
      messages.insert(
        "statusReactions".to_string(),
        serde_json::json!({ "enabled": true }),
      );
      patched = true;
    } else if let Some(status_reactions) = messages
      .get_mut("statusReactions")
      .and_then(|value| value.as_object_mut())
    {
      if status_reactions
        .get("enabled")
        .and_then(|value| value.as_bool())
        != Some(true)
      {
        status_reactions.insert("enabled".to_string(), serde_json::json!(true));
        patched = true;
      }
    }

    if messages.get("groupChat").is_none() {
      messages.insert(
        "groupChat".to_string(),
        serde_json::json!({ "visibleReplies": "automatic" }),
      );
      patched = true;
    } else if let Some(group_chat) = messages
      .get_mut("groupChat")
      .and_then(|value| value.as_object_mut())
    {
      let visible_replies = group_chat
        .get("visibleReplies")
        .and_then(|value| value.as_str())
        .unwrap_or("");
      if visible_replies != "automatic" {
        group_chat.insert("visibleReplies".to_string(), serde_json::json!("automatic"));
        patched = true;
      }
    }
  }

  if cfg.pointer("/channels/slack").is_none() {
    return patched;
  }

  if let Some(slack) = cfg
    .pointer_mut("/channels/slack")
    .and_then(|value| value.as_object_mut())
  {
    // The bundled Slack integration reads these canonical top-level fields.
    // Older Knapsack builds wrote a nested `dm` object instead, leaving a
    // configured allowlist invisible to the running gateway. Preserve the
    // legacy object but migrate its policy fields once at startup.
    if slack.get("dmPolicy").is_none() {
      if let Some(policy) = slack.get("dm").and_then(|dm| dm.get("policy")).cloned() {
        slack.insert("dmPolicy".to_string(), policy);
        patched = true;
      }
    }
    if slack.get("allowFrom").is_none() {
      if let Some(allow_from) = slack.get("dm").and_then(|dm| dm.get("allowFrom")).cloned() {
        slack.insert("allowFrom".to_string(), allow_from);
        patched = true;
      }
    }

    let desired_reply_modes = serde_json::json!({
      "group": "all",
      "channel": "all"
    });
    if slack.get("replyToModeByChatType") != Some(&desired_reply_modes) {
      slack.insert("replyToModeByChatType".to_string(), desired_reply_modes);
      patched = true;
    }

    if slack.get("groupPolicy").and_then(|value| value.as_str()) != Some("open") {
      slack.insert("groupPolicy".to_string(), serde_json::json!("open"));
      patched = true;
    }

    if slack.get("typingReaction").and_then(|value| value.as_str())
      != Some("hourglass_flowing_sand")
    {
      slack.insert(
        "typingReaction".to_string(),
        serde_json::json!("hourglass_flowing_sand"),
      );
      patched = true;
    }

    // Only apply Knapsack's recommended Slack streaming defaults when the key
    // is absent. Preserving an existing user value avoids re-enabling verbose
    // progress output on restart or app update.
    if slack.get("streaming").is_none() {
      slack.insert(
        "streaming".to_string(),
        serde_json::json!({
          "mode": "progress",
          "nativeTransport": true,
          "preview": {
            "toolProgress": false,
            "commandText": "status"
          },
          "progress": {
            "toolProgress": false,
            "commandText": "status",
            "label": KNAPSACK_PROGRESS_DRAFT_LABEL
          }
        }),
      );
      patched = true;
    }
  }

  if ensure_knapsack_progress_draft_labels_migration(cfg) {
    patched = true;
  }

  if ensure_knapsack_progress_draft_labels(cfg) {
    patched = true;
  }

  if patched {
    eprintln!("[clawd/service] Applied Knapsack messaging channel defaults");
  }

  patched
}

fn ensure_knapsack_plugin_allowlist(cfg: &mut serde_json::Value) -> bool {
  if !cfg.is_object() {
    return false;
  }

  if cfg.get("plugins").is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("plugins".to_string(), serde_json::json!({}));
  }

  let mut required: Vec<String> = KNAPSACK_REQUIRED_PLUGINS
    .iter()
    .map(|plugin| plugin.to_string())
    .collect();

  if let Some(entries) = cfg
    .pointer("/plugins/entries")
    .and_then(|value| value.as_object())
  {
    for (plugin_id, entry) in entries {
      let explicitly_disabled =
        entry.get("enabled").and_then(|value| value.as_bool()) == Some(false);
      if !explicitly_disabled && !required.iter().any(|existing| existing == plugin_id) {
        required.push(plugin_id.clone());
      }
    }
  }

  required.sort();
  required.dedup();

  let existing_allow = cfg
    .pointer("/plugins/allow")
    .and_then(|value| value.as_array())
    .cloned()
    .unwrap_or_default();
  let mut merged = existing_allow
    .iter()
    .filter_map(|value| value.as_str().map(|plugin| plugin.to_string()))
    .collect::<Vec<_>>();
  for plugin in required {
    if !merged.iter().any(|existing| existing == &plugin) {
      merged.push(plugin);
    }
  }
  merged.sort();
  merged.dedup();

  let next_allow = serde_json::json!(merged);
  if cfg.pointer("/plugins/allow") == Some(&next_allow) {
    return false;
  }

  cfg
    .pointer_mut("/plugins")
    .unwrap()
    .as_object_mut()
    .unwrap()
    .insert("allow".to_string(), next_allow);
  eprintln!("[clawd/service] Patched plugins.allow to Knapsack startup allowlist");
  true
}

fn remove_object_keys(obj: &mut serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
  let mut patched = false;
  for key in keys {
    if obj.remove(*key).is_some() {
      patched = true;
    }
  }
  patched
}

fn sanitize_bundled_plugin_install_index(clawdbot_home: &Path) -> bool {
  let installs_path = clawdbot_home.join("plugins").join("installs.json");
  let contents = match fs::read_to_string(&installs_path) {
    Ok(contents) => contents,
    Err(_) => return false,
  };
  let mut cfg: serde_json::Value = match serde_json::from_str(&contents) {
    Ok(value) => value,
    Err(e) => {
      eprintln!(
        "[clawd/service] WARNING: Could not parse OpenClaw plugin install index at {}: {}",
        installs_path.display(),
        e
      );
      return false;
    }
  };

  let mut patched = false;
  if let Some(records) = cfg
    .pointer_mut("/installRecords")
    .and_then(|value| value.as_object_mut())
  {
    patched |= remove_object_keys(records, KNAPSACK_SIGNED_BUNDLED_PLUGIN_IDS);
  }

  if let Some(plugins) = cfg
    .pointer_mut("/plugins")
    .and_then(|value| value.as_array_mut())
  {
    let before = plugins.len();
    plugins.retain(|entry| {
      let plugin_id = entry
        .get("pluginId")
        .and_then(|value| value.as_str())
        .unwrap_or("");
      !KNAPSACK_SIGNED_BUNDLED_PLUGIN_IDS.contains(&plugin_id)
    });
    patched |= plugins.len() != before;
  }

  if !patched {
    return false;
  }

  match fs::write(
    &installs_path,
    serde_json::to_string_pretty(&cfg).unwrap_or_default(),
  ) {
    Ok(_) => {
      eprintln!(
        "[clawd/service] Removed stale installed plugin records for Knapsack-bundled plugins: {}",
        KNAPSACK_SIGNED_BUNDLED_PLUGIN_IDS.join(", ")
      );
      harden_file_permissions(&installs_path);
      if let Some(parent) = installs_path.parent() {
        harden_dir_permissions(parent);
      }
      true
    }
    Err(e) => {
      eprintln!(
        "[clawd/service] WARNING: Could not persist OpenClaw plugin install index repair at {}: {}",
        installs_path.display(),
        e
      );
      false
    }
  }
}

fn sanitize_bundled_plugin_npm_manifest(clawdbot_home: &Path) -> bool {
  let package_path = clawdbot_home.join("npm").join("package.json");
  let contents = match fs::read_to_string(&package_path) {
    Ok(contents) => contents,
    Err(_) => return false,
  };
  let mut pkg: serde_json::Value = match serde_json::from_str(&contents) {
    Ok(value) => value,
    Err(e) => {
      eprintln!(
        "[clawd/service] WARNING: Could not parse OpenClaw managed npm manifest at {}: {}",
        package_path.display(),
        e
      );
      return false;
    }
  };

  let npm_names: Vec<String> = KNAPSACK_SIGNED_BUNDLED_PLUGIN_IDS
    .iter()
    .map(|plugin_id| format!("@openclaw/{}", plugin_id))
    .collect();

  let mut patched = false;
  for section in [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
  ] {
    if let Some(deps) = pkg
      .pointer_mut(&format!("/{}", section))
      .and_then(|value| value.as_object_mut())
    {
      for npm_name in &npm_names {
        if deps.remove(npm_name).is_some() {
          patched = true;
        }
      }
    }
  }

  if !patched {
    return false;
  }

  match fs::write(
    &package_path,
    serde_json::to_string_pretty(&pkg).unwrap_or_default(),
  ) {
    Ok(_) => {
      eprintln!(
        "[clawd/service] Removed stale managed npm dependencies for Knapsack-bundled plugins: {}",
        npm_names.join(", ")
      );
      harden_file_permissions(&package_path);
      true
    }
    Err(e) => {
      eprintln!(
        "[clawd/service] WARNING: Could not persist OpenClaw managed npm manifest repair at {}: {}",
        package_path.display(),
        e
      );
      false
    }
  }
}

/// Move per-user copies of Knapsack-bundled plugins out of OpenClaw's discovery
/// root. Older builds copied compiled plugins from `dist/extensions/<id>` into
/// `<state>/extensions/<id>`. That changes the directory depth, so imports such
/// as `../../string-coerce-*.js` resolve outside `dist` and fail at runtime.
///
/// Keep the old copy in a quarantine directory for diagnostics instead of
/// deleting user state. Custom plugins with non-bundled ids stay untouched.
fn quarantine_bundled_plugin_shadow_dirs(clawdbot_home: &Path) -> bool {
  let extensions_dir = clawdbot_home.join("extensions");
  let quarantine_dir = clawdbot_home.join("plugin-quarantine");
  let mut repaired = false;

  for plugin_id in KNAPSACK_SIGNED_BUNDLED_PLUGIN_IDS {
    let source = extensions_dir.join(plugin_id);
    if source.symlink_metadata().is_err() {
      continue;
    }

    if let Err(error) = fs::create_dir_all(&quarantine_dir) {
      eprintln!(
        "[clawd/service] WARNING: Could not create plugin quarantine directory {}: {}",
        quarantine_dir.display(),
        error
      );
      break;
    }

    let timestamp = std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|duration| duration.as_millis())
      .unwrap_or(0);
    let mut destination = quarantine_dir.join(format!("{}-shadow-{}", plugin_id, timestamp));
    let mut suffix = 0usize;
    while destination.symlink_metadata().is_ok() {
      suffix += 1;
      destination = quarantine_dir.join(format!("{}-shadow-{}-{}", plugin_id, timestamp, suffix));
    }

    match fs::rename(&source, &destination) {
      Ok(()) => {
        eprintln!(
          "[clawd/service] Quarantined stale per-user copy of bundled plugin {}: {} -> {}",
          plugin_id,
          source.display(),
          destination.display()
        );
        repaired = true;
      }
      Err(error) => eprintln!(
        "[clawd/service] WARNING: Could not quarantine stale per-user bundled plugin {} at {}: {}",
        plugin_id,
        source.display(),
        error
      ),
    }
  }

  repaired
}

/// Prefer Knapsack's signed plugin bundle over stale per-user installs left by
/// older OpenClaw versions. Provider plugins need the same repair as channel
/// plugins: a stale Google or Anthropic copy can shadow the signed bundle and
/// make a valid selected model appear unknown.
fn sanitize_bundled_plugin_install_state(clawdbot_home: &Path) -> bool {
  sanitize_bundled_plugin_install_index(clawdbot_home)
    | sanitize_bundled_plugin_npm_manifest(clawdbot_home)
    | quarantine_bundled_plugin_shadow_dirs(clawdbot_home)
}

/// Remove plugin-runtime-deps directories whose version prefix doesn't match
/// `current_version`. This prevents WhatsApp (and other plugins) from crashing
/// the gateway with ENOENT when they try to migrate their auth-store from an
/// old `openclaw-{old}-{hash}` dir that no longer exists.
fn remove_stale_plugin_runtime_deps_versions(
  clawdbot_home: &std::path::Path,
  current_version: &str,
) {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return,
  };
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let dir_name = entry.file_name().to_string_lossy().to_string();
    if !dir_name.starts_with("openclaw-") {
      continue;
    }
    // Keep the directory if it matches the current version.
    // Format: openclaw-{version}-{hash}
    // Match on `openclaw-{current_version}-` prefix so we preserve the right hash.
    let expected_prefix = format!("openclaw-{}-", current_version);
    if !current_version.is_empty() && dir_name.starts_with(&expected_prefix) {
      continue;
    }
    if plugin_runtime_deps_dir_operation_in_progress(&entry.path()) {
      eprintln!(
        "[clawd/service] Preserving plugin runtime deps dir with active staging lock: {}",
        entry.path().display()
      );
      continue;
    }
    match fs::remove_dir_all(entry.path()) {
      Ok(_) => eprintln!(
        "[clawd/service] Removed stale plugin runtime deps dir: {} (current version: {})",
        entry.path().display(),
        current_version
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to remove stale plugin runtime deps dir {}: {}",
        entry.path().display(),
        e
      ),
    }
  }
}

/// Compute a stable key from the sorted list of .js filenames inside
/// `dist/extensions/*/`. Bundler assigns content-based names, so any dist
/// change produces a new filename and therefore a new key.
fn compute_bundle_extensions_key(clawdbot_dist_dir: &std::path::Path) -> String {
  let ext_dir = clawdbot_dist_dir.join("extensions");
  let mut names: Vec<String> = Vec::new();
  if let Ok(plugins) = fs::read_dir(&ext_dir) {
    for plugin in plugins.flatten() {
      if !plugin.file_type().map(|t| t.is_dir()).unwrap_or(false) {
        continue;
      }
      let plugin_name = plugin.file_name().to_string_lossy().to_string();
      if let Ok(files) = fs::read_dir(plugin.path()) {
        for file in files.flatten() {
          let fname = file.file_name().to_string_lossy().to_string();
          if fname.ends_with(".js") {
            names.push(format!("{}/{}", plugin_name, fname));
          }
        }
      }
    }
  }
  names.sort();
  names.join("\n")
}

/// Compare the stored bundle-content key against the current dist layout.
/// Returns true and wipes all staged dirs if the key changed (meaning the
/// app bundle was updated but the staged dirs weren't re-created).
fn check_and_refresh_bundle_content_key(
  clawdbot_home: &std::path::Path,
  clawdbot_dist_dir: &std::path::Path,
) -> bool {
  if cfg!(debug_assertions) && !cfg!(test) {
    return false;
  }

  let sentinel = clawdbot_home
    .join("plugin-runtime-deps")
    .join(".bundle-content-key");
  let current_key = compute_bundle_extensions_key(clawdbot_dist_dir);
  if current_key.is_empty() {
    return false;
  }
  let stored = fs::read_to_string(&sentinel).unwrap_or_default();
  if stored == current_key {
    return false;
  }
  eprintln!(
    "[clawd/service] bundle dist content changed — wiping all plugin-runtime-deps for re-stage"
  );
  remove_stale_plugin_runtime_deps_versions(clawdbot_home, "");
  let base = clawdbot_home.join("plugin-runtime-deps");
  let _ = fs::create_dir_all(&base);
  let _ = fs::write(&sentinel, &current_key);
  true
}

/// Count plugin-runtime-deps directories whose version prefix doesn't match
/// `current_version` — i.e. stale dirs from a prior gateway version that
/// `remove_stale_plugin_runtime_deps_versions` would remove.
///
/// Used by `auto_enable_if_needed` to decide whether to force a gateway
/// restart on startup: if stale dirs exist, the gateway will load mismatched
/// staged plugin code (e.g. `openclaw-unknown-{hash}/dist/extensions/slack/`
/// imports `openclaw` against a different package layout) and silently fail
/// every channel setup.  HTTP /health still responds, so the auto-restart
/// path never fires — we have to detect-and-restart at startup instead.
fn count_stale_plugin_runtime_deps_versions(
  clawdbot_home: &std::path::Path,
  current_version: &str,
) -> usize {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return 0,
  };
  let expected_prefix = format!("openclaw-{}-", current_version);
  let mut stale = 0usize;
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let dir_name = entry.file_name().to_string_lossy().to_string();
    if !dir_name.starts_with("openclaw-") {
      continue;
    }
    if !current_version.is_empty() && dir_name.starts_with(&expected_prefix) {
      continue;
    }
    stale += 1;
  }
  stale
}

fn plugin_runtime_deps_dir_operation_in_progress(path: &std::path::Path) -> bool {
  const LOCK_DIR_NAMES: &[&str] = &[
    ".openclaw-runtime-deps.lock",
    ".openclaw-runtime-mirror.lock",
  ];

  if LOCK_DIR_NAMES
    .iter()
    .any(|name| plugin_runtime_deps_lock_active(&path.join(name)))
  {
    return true;
  }

  let dist_extensions = path.join("dist").join("extensions");
  if let Ok(plugins) = fs::read_dir(&dist_extensions) {
    for plugin in plugins.flatten() {
      if plugin.file_type().map(|t| t.is_dir()).unwrap_or(false)
        && LOCK_DIR_NAMES
          .iter()
          .any(|name| plugin_runtime_deps_lock_active(&plugin.path().join(name)))
      {
        return true;
      }
    }
  }

  false
}

fn is_incomplete_plugin_runtime_deps_dir(path: &std::path::Path) -> bool {
  if plugin_runtime_deps_dir_operation_in_progress(path) {
    return false;
  }

  if !path.join("package.json").is_file()
    || !path.join("node_modules").is_dir()
    || !path.join("dist").join("extensions").is_dir()
  {
    return true;
  }

  // node_modules/openclaw -> .. must exist so channel files can
  // `import 'openclaw'`, but the link is repairable without discarding the
  // expensive staged npm install.
  let node_modules = path.join("node_modules");
  let openclaw_link = node_modules.join("openclaw");
  if !openclaw_link.exists() && openclaw_link.symlink_metadata().is_err() {
    ensure_openclaw_self_link(&node_modules);
  }
  !openclaw_link.exists() && openclaw_link.symlink_metadata().is_err()
}

fn count_incomplete_plugin_runtime_deps_dirs(
  clawdbot_home: &std::path::Path,
  current_version: &str,
) -> usize {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return 0,
  };
  let expected_prefix = format!("openclaw-{}-", current_version);
  let mut incomplete = 0usize;
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let dir_name = entry.file_name().to_string_lossy().to_string();
    if !dir_name.starts_with("openclaw-") {
      continue;
    }
    if !current_version.is_empty() && !dir_name.starts_with(&expected_prefix) {
      continue;
    }
    if is_incomplete_plugin_runtime_deps_dir(&entry.path()) {
      incomplete += 1;
    }
  }
  incomplete
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
  if pid == 0 {
    return false;
  }
  let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
  if rc == 0 {
    return true;
  }
  std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
  false
}

fn plugin_runtime_deps_install_in_progress(clawdbot_home: &std::path::Path) -> bool {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return false,
  };

  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }

    if plugin_runtime_deps_dir_operation_in_progress(&entry.path()) {
      return true;
    }
  }

  false
}

fn plugin_runtime_deps_lock_active(lock_dir: &std::path::Path) -> bool {
  if !lock_dir.is_dir() {
    return false;
  }

  let owner_path = lock_dir.join("owner.json");
  if let Ok(raw) = fs::read_to_string(&owner_path) {
    if let Ok(owner) = serde_json::from_str::<serde_json::Value>(&raw) {
      if let Some(pid) = owner.get("pid").and_then(|v| v.as_u64()) {
        if pid <= u32::MAX as u64 {
          let owner_age_ms = owner
            .get("createdAtMs")
            .and_then(|v| v.as_u64())
            .map(|created| now_epoch_ms().saturating_sub(created))
            .unwrap_or(0);
          if owner_age_ms > PLUGIN_RUNTIME_DEPS_OWNER_LOCK_GRACE_MS {
            eprintln!(
              "[clawd/service] ignoring stale plugin runtime deps lock {} owned by pid {} (age={}ms)",
              lock_dir.display(),
              pid,
              owner_age_ms
            );
            return false;
          }
          return process_is_alive(pid as u32);
        }
        return false;
      }
    }
  }

  // If the owner file has not been written yet, or it is transiently
  // unreadable, treat a fresh lock as active. This avoids killing the gateway
  // in the tiny window between mkdir(lock) and owner.json write.
  fs::metadata(lock_dir)
    .ok()
    .and_then(|meta| meta.modified().ok())
    .and_then(|mtime| mtime.elapsed().ok())
    .map(|age| age < PLUGIN_RUNTIME_DEPS_LOCK_GRACE)
    .unwrap_or(false)
}

fn default_clawdbot_home_from_env() -> Option<PathBuf> {
  if let Some(raw) =
    std::env::var_os("OPENCLAW_STATE_DIR").or_else(|| std::env::var_os("OPENCLAW_HOME"))
  {
    let path = PathBuf::from(raw);
    if !path.as_os_str().is_empty() {
      return Some(path);
    }
  }

  #[cfg(target_os = "macos")]
  {
    return dirs::home_dir().map(|home| {
      home
        .join("Library")
        .join("Application Support")
        .join("ai.knap.knapsack")
        .join("clawdbot")
    });
  }

  #[cfg(not(target_os = "macos"))]
  {
    None
  }
}

/// Remove current-version plugin-runtime-deps dirs left half-created by an
/// interrupted npm install. A SIGTERM during staging can leave only
/// `.openclaw-npm-cache`; the version prefix is correct, so stale-version
/// cleanup preserves it, but every restart keeps staging from a broken base.
fn remove_incomplete_plugin_runtime_deps_dirs(
  clawdbot_home: &std::path::Path,
  current_version: &str,
) -> usize {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return 0,
  };
  let expected_prefix = format!("openclaw-{}-", current_version);
  let mut removed = 0usize;
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let dir_name = entry.file_name().to_string_lossy().to_string();
    if !dir_name.starts_with("openclaw-") {
      continue;
    }
    if !current_version.is_empty() && !dir_name.starts_with(&expected_prefix) {
      continue;
    }
    let path = entry.path();
    if !is_incomplete_plugin_runtime_deps_dir(&path) {
      continue;
    }
    match fs::remove_dir_all(&path) {
      Ok(_) => {
        removed += 1;
        eprintln!(
          "[clawd/service] Removed incomplete plugin runtime deps dir: {}",
          path.display()
        );
      }
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to remove incomplete plugin runtime deps dir {}: {}",
        path.display(),
        e
      ),
    }
  }
  removed
}

/// Wipe corrupt `.openclaw-npm-cache` directories inside plugin-runtime-deps
/// subdirs. These caches are disposable; npm will rebuild them on the next
/// install attempt.
fn remove_corrupt_openclaw_npm_caches(clawdbot_home: &std::path::Path) {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return,
  };
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let cache_dir = entry.path().join(".openclaw-npm-cache");
    if cache_dir.is_dir() {
      match fs::remove_dir_all(&cache_dir) {
        Ok(_) => eprintln!(
          "[clawd/service] Removed corrupt npm cache: {}",
          cache_dir.display()
        ),
        Err(e) => eprintln!(
          "[clawd/service] WARNING: Failed to remove npm cache {}: {}",
          cache_dir.display(),
          e
        ),
      }
    }
  }
}

/// Read the bundled clawdbot version string from its package.json.
/// Returns an empty string if the file can't be read or has no version field.
fn read_clawdbot_bundle_version(clawdbot_dir: &std::path::Path) -> String {
  let pkg_path = clawdbot_dir.join("package.json");
  let content = match fs::read_to_string(&pkg_path) {
    Ok(s) => s,
    Err(_) => return String::new(),
  };
  let json: serde_json::Value = match serde_json::from_str(&content) {
    Ok(v) => v,
    Err(_) => return String::new(),
  };
  json
    .get("version")
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
    .unwrap_or_default()
}

fn clawdbot_bundle_dir(app_handle: &tauri::AppHandle) -> PathBuf {
  resource_path(app_handle, "resources/clawdbot")
}

fn bundled_plugins_dir(app_handle: &tauri::AppHandle) -> PathBuf {
  if cfg!(debug_assertions) {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
      .join("resources")
      .join("clawdbot")
      .join("dist")
      .join("extensions")
  } else {
    resource_path(app_handle, "resources/clawdbot/dist/extensions")
  }
}

fn configured_channel_plugin_ids(config_path: &Path) -> Vec<String> {
  let content = match fs::read_to_string(config_path) {
    Ok(content) => content,
    Err(_) => return Vec::new(),
  };
  let json: serde_json::Value = match serde_json::from_str(&content) {
    Ok(value) => value,
    Err(_) => return Vec::new(),
  };
  let mut ids = configured_channel_ids_from_config(&json)
    .into_iter()
    .filter(|id| {
      KNAPSACK_BUNDLED_CHANNEL_PLUGIN_IDS
        .iter()
        .any(|plugin| plugin == id)
    })
    .collect::<Vec<_>>();
  ids.sort();
  ids.dedup();
  ids
}

fn configured_channel_fallback_ids(config_path: &Path) -> String {
  configured_channel_plugin_ids(config_path).join(",")
}

fn configured_desktop_plugin_discovery_allowlist(config_path: &Path) -> String {
  let mut ids: Vec<String> = KNAPSACK_REQUIRED_PLUGINS
    .iter()
    .map(|plugin| plugin.to_string())
    .collect();
  ids.extend(configured_channel_plugin_ids(config_path));
  ids.sort();
  ids.dedup();
  ids.join(",")
}

fn configured_channel_plugin_filter(config_path: &Path) -> Option<HashSet<String>> {
  let ids = configured_channel_plugin_ids(config_path);
  if ids.is_empty() {
    None
  } else {
    Some(ids.into_iter().collect())
  }
}

fn plugin_runtime_deps_staging_dir(plugin_name: &str) -> PathBuf {
  let safe_plugin_name = plugin_name
    .chars()
    .map(|ch| {
      if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
        ch
      } else {
        '-'
      }
    })
    .collect::<String>();
  let unique = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_nanos())
    .unwrap_or_default();
  std::env::temp_dir().join(format!(
    "knapsack-plugin-deps-{}-{}-{}",
    safe_plugin_name,
    std::process::id(),
    unique
  ))
}

fn copy_plugin_node_modules_entries(source_nm: &Path, target_nm: &Path) -> std::io::Result<()> {
  fs::create_dir_all(target_nm)?;
  for entry in fs::read_dir(source_nm)? {
    let entry = entry?;
    let source_path = entry.path();
    let target_path = target_nm.join(entry.file_name());
    let file_type = entry.file_type()?;
    if file_type.is_dir() {
      if target_path.exists() {
        fs::remove_dir_all(&target_path)?;
      }
      copy_plugin_node_modules_entries(&source_path, &target_path)?;
    } else if file_type.is_symlink() {
      if target_path.exists() {
        let _ = fs::remove_file(&target_path).or_else(|_| fs::remove_dir_all(&target_path));
      }
      let target = fs::read_link(&source_path)?;
      #[cfg(unix)]
      std::os::unix::fs::symlink(target, &target_path)?;
      #[cfg(windows)]
      {
        if source_path.is_dir() {
          std::os::windows::fs::symlink_dir(target, &target_path)?;
        } else {
          std::os::windows::fs::symlink_file(target, &target_path)?;
        }
      }
    } else {
      if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
      }
      fs::copy(&source_path, &target_path)?;
    }
  }
  Ok(())
}

fn configured_plugin_discovery_allowlist(config_path: &Path) -> String {
  let content = match fs::read_to_string(config_path) {
    Ok(content) => content,
    Err(_) => return KNAPSACK_REQUIRED_PLUGINS.join(","),
  };
  let json: serde_json::Value = match serde_json::from_str(&content) {
    Ok(value) => value,
    Err(_) => return KNAPSACK_REQUIRED_PLUGINS.join(","),
  };
  effective_plugin_discovery_allowlist_from_config(&json).join(",")
}

/// Install runtime dependencies for bundled plugins that declare
/// `openclaw.bundle.stageRuntimeDependencies: true` (e.g. telegram needs grammy).
///
/// This mirrors `ensure-clawdbot-deps.cjs` but runs inside the Tauri process,
/// AFTER Tauri has already copied resources to their runtime location.  That
/// eliminates the race condition where `beforeDevCommand` runs the script before
/// Tauri's own resource copy, leaving the target dir without node_modules.
fn install_bundled_plugin_runtime_deps(
  node_path: &std::path::Path,
  extensions_dir: &std::path::Path,
  plugin_filter: Option<&HashSet<String>>,
) {
  let _install_guard = ROOT_PLUGIN_DEPS_INSTALL_MUTEX
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());

  if !extensions_dir.is_dir() {
    return;
  }
  if !should_mutate_bundled_clawdbot_runtime(extensions_dir) {
    eprintln!(
      "[clawd/service] Skipping bundled plugin runtime dependency mutation in signed app bundle: {}",
      extensions_dir.display()
    );
    return;
  }

  // Locate npm.  Resolution order:
  //   1. node_modules/npm/bin/npm-cli.js next to the node binary — this is
  //      the form bundled by prepare-node.cjs (Windows & future cross-platform).
  //      Invoked as: node.exe <npm-cli.js> install ...
  //   2. npm / npm.cmd sibling of the node binary (classic layout).
  //   3. System npm on PATH (last resort; may not exist on Windows).
  enum NpmRunner {
    NpmCli(PathBuf), // node.exe + npm-cli.js
    NpmBin(PathBuf), // npm / npm.cmd directly
  }
  let npm_runner: NpmRunner = if let Some(node_dir) = node_path.parent() {
    let npm_cli = node_dir
      .join("node_modules")
      .join("npm")
      .join("bin")
      .join("npm-cli.js");
    if npm_cli.exists() {
      NpmRunner::NpmCli(npm_cli)
    } else {
      let bin = if cfg!(target_os = "windows") {
        node_dir.join("npm.cmd")
      } else {
        node_dir.join("npm")
      };
      if bin.exists() {
        NpmRunner::NpmBin(bin)
      } else {
        // LaunchAgent environments have a stripped PATH that excludes Homebrew and nvm.
        // Search well-known npm locations before falling back to bare "npm".
        let fallback_npm = [
          "/opt/homebrew/bin/npm",
          "/usr/local/bin/npm",
          "/usr/bin/npm",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("npm"));
        NpmRunner::NpmBin(fallback_npm)
      }
    }
  } else {
    NpmRunner::NpmBin(PathBuf::from("npm"))
  };

  let entries = match fs::read_dir(extensions_dir) {
    Ok(e) => e,
    Err(_) => return,
  };

  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let plugin_name = entry.file_name().to_string_lossy().to_string();
    if plugin_filter
      .map(|filter| !filter.contains(&plugin_name))
      .unwrap_or(false)
    {
      continue;
    }
    let plugin_dir = entry.path();
    let pkg_path = plugin_dir.join("package.json");
    if !pkg_path.exists() {
      continue;
    }

    let pkg: serde_json::Value = match fs::read_to_string(&pkg_path)
      .ok()
      .and_then(|s| serde_json::from_str(&s).ok())
    {
      Some(v) => v,
      None => continue,
    };

    let needs_stage = pkg
      .pointer("/openclaw/bundle/stageRuntimeDependencies")
      .and_then(|v| v.as_bool())
      .unwrap_or(false);
    if !needs_stage {
      continue;
    }

    let deps: Vec<(String, String)> = pkg
      .get("dependencies")
      .and_then(|v| v.as_object())
      .map(|m| {
        m.iter()
          .filter_map(|(dep, version)| {
            let version = version.as_str()?;
            if version.starts_with("file:")
              || version.starts_with("link:")
              || version.starts_with("workspace:")
              || version.starts_with("portal:")
            {
              return None;
            }
            Some((dep.clone(), version.to_string()))
          })
          .collect()
      })
      .unwrap_or_default();

    // On Windows CI builds the extension node_modules is packed into
    // node_modules.tar to keep WiX under its 65535-file CAB limit.
    // Extract it now so the dep-presence check below finds the packages.
    ensure_node_modules_extracted(&plugin_dir);

    let nm_dir = plugin_dir.join("node_modules");
    let all_present = !deps.is_empty() && deps.iter().all(|(dep, _)| nm_dir.join(dep).exists());
    if all_present {
      eprintln!(
        "[clawd/service] Plugin {} runtime deps already present",
        entry.file_name().to_string_lossy()
      );
      continue;
    }

    eprintln!(
      "[clawd/service] Installing runtime deps for plugin {}...",
      plugin_name
    );

    if deps.is_empty() {
      eprintln!(
        "[clawd/service] Plugin {} has no registry runtime deps to install",
        plugin_name
      );
      continue;
    }

    let dep_specs = deps
      .iter()
      .map(|(dep, version)| format!("{}@{}", dep, version))
      .collect::<Vec<_>>();
    let mut npm_args: Vec<&str> = vec!["install"];
    let dep_refs = dep_specs
      .iter()
      .map(|spec| spec.as_str())
      .collect::<Vec<_>>();
    npm_args.extend(dep_refs.iter().copied());
    npm_args.extend([
      "--no-save",
      "--omit=dev",
      "--ignore-scripts",
      "--no-audit",
      "--no-fund",
    ]);
    let staging_dir = plugin_runtime_deps_staging_dir(&plugin_name);
    if let Err(err) = fs::create_dir_all(&staging_dir) {
      eprintln!(
        "[clawd/service] WARNING: could not create plugin runtime deps staging dir for {}: {}",
        plugin_name, err
      );
      continue;
    }
    #[cfg(target_os = "windows")]
    let result = {
      use std::os::windows::process::CommandExt;
      const CREATE_NO_WINDOW: u32 = 0x08000000;
      match &npm_runner {
        NpmRunner::NpmCli(npm_cli) => std::process::Command::new(node_path)
          .arg(npm_cli)
          .args(&npm_args)
          .current_dir(&staging_dir)
          .creation_flags(CREATE_NO_WINDOW)
          .status(),
        NpmRunner::NpmBin(npm_bin) => std::process::Command::new(npm_bin)
          .args(&npm_args)
          .current_dir(&staging_dir)
          .creation_flags(CREATE_NO_WINDOW)
          .status(),
      }
    };
    #[cfg(not(target_os = "windows"))]
    let result = match &npm_runner {
      NpmRunner::NpmCli(npm_cli) => std::process::Command::new(node_path)
        .arg(npm_cli)
        .args(&npm_args)
        .current_dir(&staging_dir)
        .status(),
      NpmRunner::NpmBin(npm_bin) => std::process::Command::new(npm_bin)
        .args(&npm_args)
        .current_dir(&staging_dir)
        .status(),
    };

    match result {
      Ok(s) if s.success() => {
        match copy_plugin_node_modules_entries(&staging_dir.join("node_modules"), &nm_dir) {
          Ok(()) => eprintln!(
            "[clawd/service] Plugin {} runtime deps installed",
            plugin_name
          ),
          Err(e) => eprintln!(
            "[clawd/service] WARNING: copying runtime deps for plugin {} failed: {}",
            plugin_name, e
          ),
        }
      }
      Ok(s) => eprintln!(
        "[clawd/service] WARNING: npm install for plugin {} exited {}",
        plugin_name, s
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: npm install for plugin {} failed: {}",
        plugin_name, e
      ),
    }
    let _ = fs::remove_dir_all(&staging_dir);
  }

  // Pass 2: Shared bundler chunks (e.g. sticker-cache.js) sit in the root dist/ and
  // resolve require() from the ROOT clawdbot node_modules — not from the per-plugin
  // node_modules installed above.  Collect all plugin runtime deps that are missing
  // from root node_modules and install them there with a targeted npm install.
  let clawdbot_root = match extensions_dir.parent().and_then(|p| p.parent()) {
    Some(r) => r.to_path_buf(),
    None => return,
  };
  let root_nm = clawdbot_root.join("node_modules");

  if !root_nm.is_dir() && clawdbot_root.join("package.json").exists() {
    eprintln!(
      "[clawd/service] Root node_modules missing in {} — attempting npm install",
      clawdbot_root.display()
    );
    let root_install_args = [
      "install",
      "--omit=dev",
      "--ignore-scripts",
      "--no-audit",
      "--no-fund",
    ];
    #[cfg(target_os = "windows")]
    let root_bootstrap = {
      use std::os::windows::process::CommandExt;
      const CREATE_NO_WINDOW: u32 = 0x08000000;
      match &npm_runner {
        NpmRunner::NpmCli(npm_cli) => std::process::Command::new(node_path)
          .arg(npm_cli)
          .args(root_install_args)
          .current_dir(&clawdbot_root)
          .creation_flags(CREATE_NO_WINDOW)
          .status(),
        NpmRunner::NpmBin(npm_bin) => std::process::Command::new(npm_bin)
          .args(root_install_args)
          .current_dir(&clawdbot_root)
          .creation_flags(CREATE_NO_WINDOW)
          .status(),
      }
    };
    #[cfg(not(target_os = "windows"))]
    let root_bootstrap = match &npm_runner {
      NpmRunner::NpmCli(npm_cli) => std::process::Command::new(node_path)
        .arg(npm_cli)
        .args(root_install_args)
        .current_dir(&clawdbot_root)
        .status(),
      NpmRunner::NpmBin(npm_bin) => std::process::Command::new(npm_bin)
        .args(root_install_args)
        .current_dir(&clawdbot_root)
        .status(),
    };
    match root_bootstrap {
      Ok(s) if s.success() => eprintln!("[clawd/service] Root node_modules installed"),
      Ok(s) => eprintln!("[clawd/service] WARNING: root npm install exited {}", s),
      Err(e) => eprintln!("[clawd/service] WARNING: root npm install failed: {}", e),
    }
  }

  let mut required_root_names: Vec<String> = Vec::new();
  let mut required_root_specs: Vec<String> = Vec::new();
  let mut missing_root: Vec<String> = Vec::new();
  if let Ok(root_entries) = fs::read_dir(extensions_dir) {
    for entry in root_entries.flatten() {
      if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
        continue;
      }
      let plugin_name = entry.file_name().to_string_lossy().to_string();
      if plugin_filter
        .map(|filter| !filter.contains(&plugin_name))
        .unwrap_or(false)
      {
        continue;
      }
      let pkg: serde_json::Value = match fs::read_to_string(entry.path().join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
      {
        Some(v) => v,
        None => continue,
      };
      if !pkg
        .pointer("/openclaw/bundle/stageRuntimeDependencies")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
      {
        continue;
      }
      if let Some(deps) = pkg.get("dependencies").and_then(|v| v.as_object()) {
        for (dep, version) in deps {
          if !required_root_names.contains(dep) {
            required_root_names.push(dep.clone());
            let spec = version
              .as_str()
              .filter(|v| {
                !v.starts_with("file:")
                  && !v.starts_with("link:")
                  && !v.starts_with("workspace:")
                  && !v.starts_with("portal:")
              })
              .map(|v| format!("{}@{}", dep, v))
              .unwrap_or_else(|| dep.clone());
            required_root_specs.push(spec);
          }
          if !root_nm.join(dep).exists() && !missing_root.contains(dep) {
            missing_root.push(dep.clone());
          }
        }
      }
    }
  }

  // Ensure jiti v2 is present — it is externalized from the dist bundle and
  // required at runtime for dynamic TypeScript plugin loading.  Unlike chalk
  // (committed to git as a shim), jiti is installed by npm.  A missing install
  // or a stale v1 copy causes "createJiti is not a named export" on gateway
  // startup, preventing all plugin loading.
  {
    let jiti_dir = root_nm.join("jiti");
    let installed_jiti_major: u64 = fs::read_to_string(jiti_dir.join("package.json"))
      .ok()
      .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
      .and_then(|v| {
        v.get("version")
          .and_then(|vv| vv.as_str())
          .map(|s| s.to_string())
      })
      .and_then(|ver| ver.split('.').next().and_then(|m| m.parse::<u64>().ok()))
      .unwrap_or(0);
    if installed_jiti_major < 2 && !missing_root.iter().any(|s| s.starts_with("jiti")) {
      eprintln!(
        "[clawd/service] jiti v{} installed (need v2+) — queuing jiti@^2.0.0 for install",
        installed_jiti_major
      );
      required_root_specs.push("jiti@^2.0.0".to_string());
      missing_root.push("jiti".to_string());
    }
  }

  // Ensure `ignore` is present — used by the openclaw CLI for .gitignore-style
  // file filtering.  Like jiti, it is not committed to the repo and must be
  // npm-installed at runtime.
  if !root_nm.join("ignore").exists() && !missing_root.iter().any(|s| s.starts_with("ignore")) {
    eprintln!("[clawd/service] `ignore` package missing — queuing ignore@^7.0.0 for install");
    required_root_specs.push("ignore@^7.0.0".to_string());
    missing_root.push("ignore".to_string());
  }

  // Always recreate the openclaw self-symlink regardless of whether any deps
  // need installing — it must survive app updates where the bundle is replaced.
  ensure_openclaw_self_link(&root_nm);

  if missing_root.is_empty() {
    return;
  }

  eprintln!(
    "[clawd/service] Installing {} root plugin runtime dep spec(s) because {} package(s) are missing: {}",
    required_root_specs.len(),
    missing_root.len(),
    missing_root.join(", ")
  );

  let mut root_args: Vec<&str> = vec!["install"];
  let required_refs: Vec<&str> = required_root_specs.iter().map(|s| s.as_str()).collect();
  root_args.extend(required_refs.iter().copied());
  root_args.extend([
    "--no-save",
    "--omit=dev",
    "--ignore-scripts",
    "--no-audit",
    "--no-fund",
  ]);

  #[cfg(target_os = "windows")]
  let root_result = {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    match &npm_runner {
      NpmRunner::NpmCli(npm_cli) => std::process::Command::new(node_path)
        .arg(npm_cli)
        .args(&root_args)
        .current_dir(&clawdbot_root)
        .creation_flags(CREATE_NO_WINDOW)
        .status(),
      NpmRunner::NpmBin(npm_bin) => std::process::Command::new(npm_bin)
        .args(&root_args)
        .current_dir(&clawdbot_root)
        .creation_flags(CREATE_NO_WINDOW)
        .status(),
    }
  };
  #[cfg(not(target_os = "windows"))]
  let root_result = match &npm_runner {
    NpmRunner::NpmCli(npm_cli) => std::process::Command::new(node_path)
      .arg(npm_cli)
      .args(&root_args)
      .current_dir(&clawdbot_root)
      .status(),
    NpmRunner::NpmBin(npm_bin) => std::process::Command::new(npm_bin)
      .args(&root_args)
      .current_dir(&clawdbot_root)
      .status(),
  };

  match root_result {
    Ok(s) if s.success() => eprintln!("[clawd/service] Root plugin runtime deps installed"),
    Ok(s) => eprintln!(
      "[clawd/service] WARNING: root npm install for plugin runtime deps exited {}",
      s
    ),
    Err(e) => eprintln!(
      "[clawd/service] WARNING: root npm install for plugin runtime deps failed: {}",
      e
    ),
  }

  // npm may prune the self-link as an extraneous package while installing the
  // targeted runtime deps, so repair it after every root node_modules mutation.
  ensure_openclaw_self_link(&root_nm);
}

fn bundled_node_modules_has_declared_dependencies(
  dir: &std::path::Path,
  nm_path: &std::path::Path,
) -> bool {
  let pkg_path = dir.join("package.json");
  let Ok(raw) = fs::read_to_string(&pkg_path) else {
    return false;
  };
  let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw) else {
    return false;
  };
  let deps = pkg.get("dependencies").and_then(|v| v.as_object());
  if deps.map(|deps| deps.is_empty()).unwrap_or(true) {
    return nm_path
      .read_dir()
      .map(|mut entries| entries.any(|entry| entry.is_ok()))
      .unwrap_or(false);
  }

  deps
    .unwrap()
    .keys()
    .all(|dep| nm_path.join(dep).join("package.json").exists())
}

fn bundled_node_modules_has_required_runtime_files(nm_path: &std::path::Path) -> bool {
  [
    "@earendil-works/pi-agent-core/package.json",
    "@earendil-works/pi-agent-core/dist/index.js",
    "@earendil-works/pi-agent-core/dist/agent.js",
  ]
  .iter()
  .all(|rel| {
    rel
      .split('/')
      .fold(nm_path.to_path_buf(), |path, part| path.join(part))
      .exists()
  })
}

fn bundled_node_modules_has_startup_runtime_files(nm_path: &std::path::Path) -> bool {
  [
    "openclaw/package.json",
    "openclaw/plugin-sdk/index.js",
    "chalk/package.json",
    "commander/package.json",
    "chokidar/package.json",
    "ws/package.json",
    "yaml/package.json",
    "zod/package.json",
    "dotenv/package.json",
    "undici/package.json",
    "ajv/package.json",
    "croner/package.json",
    "json5/package.json",
    "tar/package.json",
    "jszip/package.json",
    "markdown-it/package.json",
    "@earendil-works/pi-coding-agent/package.json",
    "@earendil-works/pi-ai/package.json",
    "@earendil-works/pi-agent-core/package.json",
    "@earendil-works/pi-agent-core/dist/index.js",
    "@earendil-works/pi-agent-core/dist/agent.js",
    "typebox/package.json",
    "@clack/core/package.json",
    "@clack/prompts/package.json",
    "@agentclientprotocol/sdk/package.json",
    "@modelcontextprotocol/sdk/package.json",
    "@openclaw/fs-safe/package.json",
    "@openclaw/proxyline/package.json",
    "file-type/package.json",
    "jiti/package.json",
    "web-push/package.json",
    "express/package.json",
    "kysely/package.json",
    "grammy/package.json",
    "@google/genai/package.json",
    "playwright-core/package.json",
    "qrcode/package.json",
    "tokenjuice/package.json",
    "tslog/package.json",
  ]
  .iter()
  .all(|rel| {
    rel
      .split('/')
      .fold(nm_path.to_path_buf(), |path, part| path.join(part))
      .exists()
  })
}

fn bundled_node_modules_is_complete(dir: &std::path::Path, nm_path: &std::path::Path) -> bool {
  bundled_node_modules_has_declared_dependencies(dir, nm_path)
    && bundled_node_modules_has_required_runtime_files(nm_path)
}

/// On Windows CI builds, prune-clawdbot.cjs packs the full `node_modules/` into
/// `node_modules.tar` and the launch-critical subset into
/// `startup_node_modules.tar` so WiX stays under its 65535-file CAB limit
/// (LGHT0306) without forcing the gateway to unpack the full dependency tree
/// before process spawn.
///
/// Extraction is attempted in-place (same `dir` that contains the tar).  This
/// works for per-user Tauri MSI installs (LOCALAPPDATA — writable).  For
/// per-machine installs (C:\Program Files\ — read-only), tar.exe will fail;
/// the error is logged and we fall through — the gateway will then fail to
/// resolve any package externalized from the dist bundle (e.g. chalk, jiti).
///
/// On non-Windows platforms there is no tar (macOS/Linux use the real
/// node_modules directory); the early-exit `!tar_path.exists()` guard handles
/// that transparently.
fn ensure_node_modules_extracted(dir: &std::path::Path) {
  let tar_path = dir.join("node_modules.tar");
  if !tar_path.exists() {
    return; // No tar — dev build or macOS/Linux (uses real node_modules dir).
  }

  let _extract_guard = NODE_MODULES_EXTRACTION_MUTEX
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());

  let nm_path = dir.join("node_modules");
  let marker_path = nm_path.join(".knapsack-extracted-from-tar.json");
  let tar_meta = fs::metadata(&tar_path).ok();
  let tar_len = tar_meta.as_ref().map(|m| m.len()).unwrap_or(0);
  let tar_mtime_secs = tar_meta
    .as_ref()
    .and_then(|m| m.modified().ok())
    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|d| d.as_secs())
    .unwrap_or(0);

  if nm_path.is_dir() {
    let marker_current = fs::read_to_string(&marker_path)
      .ok()
      .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
      .map(|v| {
        v.get("tar_len").and_then(|n| n.as_u64()) == Some(tar_len)
          && v.get("tar_mtime_secs").and_then(|n| n.as_u64()) == Some(tar_mtime_secs)
      })
      .unwrap_or(false);
    if marker_current && bundled_node_modules_is_complete(dir, &nm_path) {
      return;
    }
    if bundled_node_modules_is_complete(dir, &nm_path) {
      let marker = serde_json::json!({
        "tar_len": tar_len,
        "tar_mtime_secs": tar_mtime_secs,
      });
      let _ = fs::write(&marker_path, marker.to_string());
      eprintln!(
        "[clawd/service] node_modules present and complete in {} - skipping tar extraction",
        dir.display()
      );
      return;
    }
    eprintln!(
      "[clawd/service] node_modules.tar extraction marker missing/stale in {} - re-extracting",
      dir.display()
    );
    if bundled_node_modules_has_startup_runtime_files(&nm_path) {
      eprintln!(
        "[clawd/service] startup node_modules subset present in {} - merging node_modules.tar",
        dir.display()
      );
    } else {
      let _ = fs::remove_dir_all(&nm_path);
    }
  }

  if nm_path.is_dir()
    && !(bundled_node_modules_has_startup_runtime_files(&nm_path)
      && !bundled_node_modules_is_complete(dir, &nm_path))
  {
    // Already extracted — check if the tar is newer (app was updated in-place).
    let tar_mtime = fs::metadata(&tar_path).and_then(|m| m.modified()).ok();
    let nm_mtime = fs::metadata(&nm_path).and_then(|m| m.modified()).ok();
    match (tar_mtime, nm_mtime) {
      (Some(t), Some(n)) if t <= n => return, // tar is not newer — skip
      (Some(_), Some(_)) => {
        eprintln!("[clawd/service] node_modules.tar is newer than extracted node_modules — re-extracting in {}", dir.display());
        let _ = fs::remove_dir_all(&nm_path);
      }
      _ => return, // Can't stat both — assume OK.
    }
  }

  eprintln!(
    "[clawd/service] Extracting node_modules.tar in {}...",
    dir.display()
  );

  #[cfg(target_os = "windows")]
  {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let result = std::process::Command::new("tar")
      .args(["-xf", "node_modules.tar"])
      .current_dir(dir)
      .creation_flags(CREATE_NO_WINDOW)
      .status();
    match result {
      Ok(s) if s.success() => eprintln!(
        "[clawd/service] node_modules.tar extracted in {}",
        dir.display()
      ),
      Ok(s) => eprintln!(
        "[clawd/service] WARNING: node_modules.tar extraction exited {} in {}",
        s,
        dir.display()
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to run tar for node_modules.tar in {}: {}",
        dir.display(),
        e
      ),
    }
  }
}

fn ensure_startup_node_modules_extracted(dir: &std::path::Path) {
  let startup_tar_path = dir.join("startup_node_modules.tar");
  if !startup_tar_path.exists() {
    return;
  }

  let _extract_guard = NODE_MODULES_EXTRACTION_MUTEX
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());

  let nm_path = dir.join("node_modules");
  if bundled_node_modules_has_startup_runtime_files(&nm_path) {
    return;
  }

  eprintln!(
    "[clawd/service] Extracting startup_node_modules.tar in {}...",
    dir.display()
  );

  #[cfg(target_os = "windows")]
  {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let result = std::process::Command::new("tar")
      .args(["-xf", "startup_node_modules.tar"])
      .current_dir(dir)
      .creation_flags(CREATE_NO_WINDOW)
      .status();
    match result {
      Ok(s) if s.success() => eprintln!(
        "[clawd/service] startup_node_modules.tar extracted in {}",
        dir.display()
      ),
      Ok(s) => eprintln!(
        "[clawd/service] WARNING: startup_node_modules.tar extraction exited {} in {}",
        s,
        dir.display()
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to run tar for startup_node_modules.tar in {}: {}",
        dir.display(),
        e
      ),
    }
  }
}

fn ensure_gateway_node_modules_ready(clawdbot_root: &std::path::Path) -> Result<(), String> {
  let nm_path = clawdbot_root.join("node_modules");
  if !bundled_node_modules_has_startup_runtime_files(&nm_path) {
    ensure_startup_node_modules_extracted(clawdbot_root);
  }

  if bundled_node_modules_has_startup_runtime_files(&nm_path) {
    if !bundled_node_modules_is_complete(clawdbot_root, &nm_path) {
      let root = clawdbot_root.to_path_buf();
      std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(180));
        ensure_node_modules_extracted(&root);
      });
    }
    return Ok(());
  }

  ensure_node_modules_extracted(clawdbot_root);
  if bundled_node_modules_is_complete(clawdbot_root, &nm_path) {
    return Ok(());
  }
  if bundled_node_modules_has_startup_runtime_files(&nm_path) {
    return Ok(());
  }

  Err(format!(
    "Bundled gateway startup dependencies are not ready at {} after node_modules.tar extraction",
    nm_path.display()
  ))
}

/// Create `node_modules/openclaw -> ..` (or a junction on Windows) so that
/// bundled extensions can resolve `openclaw/plugin-sdk/*` imports at runtime.
/// This symlink is removed by prune-clawdbot.cjs before the Tauri build (to
/// avoid an infinite glob cycle), so it must be recreated here at startup.
fn ensure_openclaw_self_link(root_nm: &std::path::Path) {
  let link_path = root_nm.join("openclaw");
  if link_path.exists() || link_path.symlink_metadata().is_ok() {
    return; // already present
  }

  #[cfg(target_os = "windows")]
  {
    // Use mklink /J to create a directory junction — no elevation required.
    // Symlinks (mklink /D) require SeCreateSymbolicLinkPrivilege; junctions don't.
    let parent = root_nm.parent().unwrap_or(root_nm);
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let status = std::process::Command::new("cmd")
      .args(["/c", "mklink", "/J"])
      .arg(&link_path)
      .arg(parent)
      .creation_flags(CREATE_NO_WINDOW)
      .status();
    match status {
      Ok(s) if s.success() => {
        eprintln!("[clawd/service] Created openclaw junction in node_modules")
      }
      Ok(s) => eprintln!(
        "[clawd/service] WARNING: mklink /J for openclaw exited {}",
        s
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: mklink /J for openclaw failed: {}",
        e
      ),
    }
  }

  #[cfg(not(target_os = "windows"))]
  {
    match std::os::unix::fs::symlink("..", &link_path) {
      Ok(()) => eprintln!("[clawd/service] Created openclaw self-link in node_modules"),
      Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
      Err(e) => eprintln!(
        "[clawd/service] WARNING: could not create openclaw self-link: {}",
        e
      ),
    }
  }
}

/// Resolve the clawdbot runtime entry the gateway actually loads.
///
/// In dev this is the **source** `resources/clawdbot` tree (there is no copy
/// step), which is why the self-link has to be repaired there at runtime — see
/// `ensure_clawdbot_runtime_self_link_for_app`.
fn resolve_clawdbot_entry(app_handle: &tauri::AppHandle) -> PathBuf {
  if cfg!(debug_assertions) {
    let workspace_entry = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
      .join("resources")
      .join("clawdbot")
      .join("dist")
      .join("entry.js");
    if cfg!(target_os = "windows") {
      return workspace_entry;
    }
    let system_entry = PathBuf::from("/opt/homebrew/lib/node_modules/clawdbot/dist/entry.js");
    if system_entry.exists() {
      return system_entry;
    }
    return workspace_entry;
  }
  resource_path(app_handle, "resources/clawdbot/dist/entry.js")
}

/// Repair the `node_modules/openclaw -> ..` self-link if it has gone missing.
///
/// Cheap (one `symlink_metadata` when present) and safe to call on a timer.
///
/// This is deliberately not a one-shot startup task. `scripts/ensure-clawdbot-deps.cjs`
/// *intentionally* deletes this link from the source tree — Tauri's
/// `resources/clawdbot/**/*` glob would otherwise follow the `..` cycle forever
/// and emit enormous `cargo:rerun-if-changed` path sets — and relies on the
/// runtime to put it back. Any npm install after `prepare_gateway_config` has
/// run therefore leaves a live gateway with no link, and nothing recreated it
/// until the next full restart.
///
/// The failure is silent and total: the Slack inbound pipeline lazily
/// `import`s the bare specifier `'openclaw'`, so every incoming message dies
/// with `inbound debounce flush failed: Cannot find package 'openclaw'` and the
/// user simply never gets a reply (observed 2026-08-11 13:42, 13:43, 17:46,
/// 17:47). Because that import is per-message, restoring the link fixes the
/// next message without needing a gateway restart — which is exactly why this
/// belongs on a recurring check.
pub(crate) fn ensure_clawdbot_runtime_self_link_for_app(app_handle: &tauri::AppHandle) {
  let entry = resolve_clawdbot_entry(app_handle);
  if !entry.exists() {
    return;
  }
  ensure_clawdbot_runtime_self_link(&entry);
}

fn ensure_clawdbot_runtime_self_link(clawdbot_entry: &std::path::Path) {
  let Some(clawdbot_root) = clawdbot_entry.parent().and_then(|p| p.parent()) else {
    return;
  };
  if !should_mutate_bundled_clawdbot_runtime(clawdbot_root) {
    eprintln!(
      "[clawd/service] Skipping bundled node_modules self-link mutation in signed app bundle: {}",
      clawdbot_root.display()
    );
    return;
  }
  ensure_openclaw_self_link(&clawdbot_root.join("node_modules"));
}

fn should_mutate_bundled_clawdbot_runtime(path: &std::path::Path) -> bool {
  if cfg!(debug_assertions) || cfg!(target_os = "windows") {
    return true;
  }

  #[cfg(target_os = "macos")]
  {
    // Production macOS apps are code-signed after resources are assembled.
    // Any startup-time npm install, tar extraction, or symlink repair inside
    // Knapsack.app invalidates the bundle seal and can make launchd/Gatekeeper
    // kill the gateway before it writes useful logs. Mutable plugin state must
    // live under Application Support via OPENCLAW_PLUGIN_STAGE_DIR instead.
    if path
      .ancestors()
      .any(|ancestor| ancestor.extension().is_some_and(|ext| ext == "app"))
    {
      return false;
    }
  }

  true
}

/// Ensure every `plugin-runtime-deps/openclaw-*` staging directory has a
/// `node_modules/openclaw -> ..` self-link.  Channel extension files inside
/// staging dirs import `'openclaw'` (the plugin SDK) via Node.js module
/// resolution; without the self-link Node cannot find the package and every
/// channel fails with "Cannot find package 'openclaw'".
///
/// The gateway creates these dirs and should create the link, but it may be
/// absent when the dir was created by an older gateway or the link was lost
/// during an interrupted update.  This function repairs them non-destructively
/// so the gateway can resume without a full re-stage.
fn ensure_plugin_runtime_deps_openclaw_links(clawdbot_home: &std::path::Path) {
  let base = clawdbot_home.join("plugin-runtime-deps");
  let entries = match fs::read_dir(&base) {
    Ok(d) => d,
    Err(_) => return,
  };
  for entry in entries.flatten() {
    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      continue;
    }
    let dir_name = entry.file_name().to_string_lossy().to_string();
    if !dir_name.starts_with("openclaw-") {
      continue;
    }
    let nm = entry.path().join("node_modules");
    if !nm.is_dir() {
      continue;
    }
    ensure_openclaw_self_link(&nm);
  }
}

/// Check if the gateway Node.js binary or the bundled clawdbot directory is
/// quarantined by macOS Gatekeeper.  When a DMG-installed app is not properly
/// code-signed and notarized, macOS adds a `com.apple.quarantine` xattr to the
/// files.  The gateway process can then be silently killed by Gatekeeper
/// (SIGKILL with no visible error) immediately after launch.
///
/// This diagnostic runs only when the gateway is down and the LaunchAgent is
/// loaded, to help surface the root cause in the health check response.
#[cfg(target_os = "macos")]
fn check_gatekeeper_quarantine(app_handle: &tauri::AppHandle, message: &mut String) {
  let clawdbot_home = app_clawdbot_home(app_handle);

  // Check quarantine xattr on the clawdbot home directory itself
  let check_targets = vec![
    clawdbot_home.clone(),
    clawdbot_home.join("dist").join("entry.js"),
  ];

  for target in &check_targets {
    if !target.exists() {
      continue;
    }
    let output = std::process::Command::new("xattr")
      .args(["-p", "com.apple.quarantine"])
      .arg(target)
      .output();
    match output {
      Ok(out) if out.status.success() => {
        let xattr_val = String::from_utf8_lossy(&out.stdout);
        eprintln!(
          "[clawd/service] Gatekeeper quarantine detected on {}: {}",
          target.display(),
          xattr_val.trim()
        );
        message.push_str(&format!(
          "\n[diagnostic] macOS Gatekeeper quarantine detected on {}. \
           The gateway binary may be blocked from running. \
           Try: xattr -cr \"{}\" or re-download from the latest signed release.",
          target.display(),
          clawdbot_home.display()
        ));
        return; // One diagnostic is enough
      }
      _ => {} // No quarantine xattr — good
    }
  }

  // Also check the node binary used by the gateway
  let resource_dir = app_handle.path_resolver().resource_dir();
  if let Some(res_dir) = resource_dir {
    let node_binary = res_dir.join("resources").join("node").join("node");
    if node_binary.exists() {
      // Verify code signature
      let codesign_check = std::process::Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&node_binary)
        .output();
      match codesign_check {
        Ok(out) if !out.status.success() => {
          let stderr = String::from_utf8_lossy(&out.stderr);
          eprintln!(
            "[clawd/service] Node binary code-sign verification failed: {}",
            stderr.trim()
          );
          message.push_str(&format!(
            "\n[diagnostic] Gateway node binary has an invalid code signature: {}. \
             macOS Gatekeeper may be killing the process. \
             Re-install from the latest notarized DMG release.",
            stderr.trim()
          ));
        }
        _ => {}
      }
    }
  }

  // Check for recent crash reports from the gateway
  if let Some(home) = dirs::home_dir() {
    let crash_dir = home.join("Library").join("Logs").join("DiagnosticReports");
    if crash_dir.is_dir() {
      let check_output = std::process::Command::new("ls")
        .args(["-t"])
        .arg(&crash_dir)
        .output();
      if let Ok(out) = check_output {
        let listing = String::from_utf8_lossy(&out.stdout);
        let recent_crashes: Vec<&str> = listing
          .lines()
          .filter(|l| {
            let lower = l.to_lowercase();
            lower.contains("node") || lower.contains("knapsack") || lower.contains("claw")
          })
          .take(3)
          .collect();
        if !recent_crashes.is_empty() {
          let crash_names = recent_crashes.join(", ");
          eprintln!(
            "[clawd/service] Found potentially related crash reports: {}",
            crash_names
          );
          message.push_str(&format!(
            "\n[diagnostic] Crash reports found in ~/Library/Logs/DiagnosticReports/: {}. \
             This may indicate the gateway process is crashing on startup.",
            crash_names
          ));
        }
      }
    }
  }
}

fn launch_agent_plist_path() -> Result<PathBuf, String> {
  let home = dirs::home_dir().ok_or("Couldn't resolve home dir")?;
  Ok(
    home
      .join("Library")
      .join("LaunchAgents")
      .join(format!("{}.plist", LAUNCH_AGENT_LABEL)),
  )
}

#[cfg(target_os = "macos")]
fn launchctl_service_loaded(domain: &str, timeout: std::time::Duration) -> bool {
  let mut child = match std::process::Command::new("launchctl")
    .args(["print", domain])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
  {
    Ok(child) => child,
    Err(_) => return false,
  };

  let started = std::time::Instant::now();
  loop {
    match child.try_wait() {
      Ok(Some(status)) => return status.success(),
      Ok(None) if started.elapsed() < timeout => {
        std::thread::sleep(std::time::Duration::from_millis(25));
      }
      Ok(None) => {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!(
          "[clawd/service] launchctl print timed out for {}; treating service as not loaded",
          domain
        );
        return false;
      }
      Err(_) => return false,
    }
  }
}

#[cfg(target_os = "macos")]
fn launchctl_status_with_timeout(
  args: &[&str],
  timeout: std::time::Duration,
  context: &str,
) -> Option<std::process::ExitStatus> {
  let mut child = match std::process::Command::new("launchctl")
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
  {
    Ok(child) => child,
    Err(e) => {
      eprintln!("[clawd/service] {}: launchctl spawn failed: {}", context, e);
      return None;
    }
  };

  let started = std::time::Instant::now();
  loop {
    match child.try_wait() {
      Ok(Some(status)) => return Some(status),
      Ok(None) if started.elapsed() < timeout => {
        std::thread::sleep(std::time::Duration::from_millis(50));
      }
      Ok(None) => {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!(
          "[clawd/service] {}: launchctl timed out after {:?}",
          context, timeout
        );
        return None;
      }
      Err(e) => {
        eprintln!("[clawd/service] {}: launchctl wait failed: {}", context, e);
        return None;
      }
    }
  }
}

#[cfg(target_os = "macos")]
fn launchctl_kickstart_with_timeout(service: &str, context: &str) {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] {}: launchctl kickstart disabled in local-only QA",
      context
    );
    return;
  }
  if qa_direct_gateway_mode() {
    eprintln!(
      "[clawd/service] {}: skipping launchctl kickstart in QA direct gateway mode",
      context
    );
    mark_gateway_launch_started();
    return;
  }

  let _ = launchctl_status_with_timeout(
    &["kickstart", "-k", service],
    std::time::Duration::from_millis(1000),
    context,
  );
  mark_gateway_launch_started();
}

#[cfg(target_os = "macos")]
fn launchctl_kickstart_detached(service: &str, context: &str) {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] {}: launchctl kickstart disabled in local-only QA",
      context
    );
    return;
  }
  if qa_direct_gateway_mode() {
    eprintln!(
      "[clawd/service] {}: skipping launchctl kickstart in QA direct gateway mode",
      context
    );
    mark_gateway_launch_started();
    return;
  }

  match std::process::Command::new("launchctl")
    .args(["kickstart", "-k", service])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
  {
    Ok(_) => {
      eprintln!("[clawd/service] {}: launchctl kickstart spawned", context);
    }
    Err(e) => {
      eprintln!("[clawd/service] {}: launchctl spawn failed: {}", context, e);
    }
  }
  mark_gateway_launch_started();
}

#[cfg(target_os = "macos")]
fn spawn_gateway_process_detached(setup: &ServiceSetup, context: &str) -> bool {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] {}: direct gateway spawn disabled in local-only QA",
      context
    );
    return false;
  }

  let log_dir = gateway_log_dir();
  if let Err(e) = fs::create_dir_all(&log_dir) {
    eprintln!(
      "[clawd/service] {}: failed to create service log dir: {}",
      context, e
    );
    return false;
  }

  let stdout_file = match fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(gateway_stdout_log())
  {
    Ok(file) => file,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: failed to open stdout log: {}",
        context, e
      );
      return false;
    }
  };
  let stderr_file = match fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(gateway_stderr_log())
  {
    Ok(file) => file,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: failed to open stderr log: {}",
        context, e
      );
      return false;
    }
  };

  match std::process::Command::new(&setup.program_args[0])
    .args(&setup.program_args[1..])
    .envs(setup.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
    .current_dir(&setup.working_dir)
    .stdin(Stdio::null())
    .stdout(stdout_file)
    .stderr(stderr_file)
    .spawn()
  {
    Ok(child) => {
      mark_gateway_launch_started();
      eprintln!(
        "[clawd/service] {}: spawned direct gateway process pid {}",
        context,
        child.id()
      );
      true
    }
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: direct gateway spawn failed: {}",
        context, e
      );
      false
    }
  }
}

#[cfg(target_os = "macos")]
fn bootstrap_current_launch_agent_detached(context: &str) {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] {}: LaunchAgent bootstrap disabled in local-only QA",
      context
    );
    return;
  }

  let plist_path = match launch_agent_plist_path() {
    Ok(path) => path,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: cannot resolve plist path: {}",
        context, e
      );
      return;
    }
  };
  let uid = unsafe { libc::getuid() };
  let domain = format!("gui/{}", uid);
  let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);

  let _ = std::process::Command::new("launchctl")
    .args(["bootout", &service])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status();
  let _ = std::process::Command::new("launchctl")
    .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status();
  let _ = std::process::Command::new("launchctl")
    .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status();
  launchctl_kickstart_detached(&service, context);
}

#[cfg(target_os = "macos")]
fn bootstrap_current_launch_agent_without_bootout_detached(context: &str) {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] {}: LaunchAgent bootstrap disabled in local-only QA",
      context
    );
    return;
  }

  let plist_path = match launch_agent_plist_path() {
    Ok(path) => path,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: cannot resolve plist path: {}",
        context, e
      );
      return;
    }
  };
  let uid = unsafe { libc::getuid() };
  let domain = format!("gui/{}", uid);
  let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);

  let _ = std::process::Command::new("launchctl")
    .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status();
  launchctl_kickstart_detached(&service, context);
}

#[cfg(target_os = "macos")]
fn expected_clawdbot_entry_for_plist(app_handle: &tauri::AppHandle) -> PathBuf {
  if cfg!(debug_assertions) {
    if cfg!(target_os = "windows") {
      PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join("clawdbot")
        .join("dist")
        .join("entry.js")
    } else {
      let sys_entry = PathBuf::from("/opt/homebrew/lib/node_modules/clawdbot/dist/entry.js");
      let ws_entry = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join("clawdbot")
        .join("dist")
        .join("entry.js");
      if sys_entry.exists() {
        sys_entry
      } else {
        ws_entry
      }
    }
  } else {
    resource_path(app_handle, "resources/clawdbot/dist/entry.js")
  }
}

#[cfg(target_os = "macos")]
fn launch_agent_plist_looks_current(app_handle: &tauri::AppHandle) -> bool {
  let plist_path = match launch_agent_plist_path() {
    Ok(path) => path,
    Err(_) => return false,
  };
  let plist = match fs::read_to_string(&plist_path) {
    Ok(plist) => plist,
    Err(_) => return false,
  };
  let expected_entry = expected_clawdbot_entry_for_plist(app_handle);
  plist.contains(&expected_entry.to_string_lossy().to_string())
}

#[cfg(target_os = "macos")]
async fn write_current_launch_agent_plist(app_handle: &tauri::AppHandle, context: &str) -> bool {
  if qa_local_only_mode() {
    eprintln!(
      "[clawd/service] {}: LaunchAgent plist write disabled in local-only QA",
      context
    );
    return false;
  }

  let plist_path = match launch_agent_plist_path() {
    Ok(path) => path,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: cannot resolve plist path: {}",
        context, e
      );
      return false;
    }
  };

  let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
    tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
  );
  let setup = match prepare_gateway_config(app_handle, &cfg).await {
    Ok(setup) => setup,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: prepare_gateway_config failed: {}",
        context, e
      );
      return false;
    }
  };

  if let Some(parent) = plist_path.parent() {
    if let Err(e) = fs::create_dir_all(parent) {
      eprintln!(
        "[clawd/service] {}: failed to create LaunchAgents dir: {}",
        context, e
      );
      return false;
    }
  }

  let plist = generate_plist(&setup.program_args, &setup.env);
  if let Err(e) = fs::write(&plist_path, plist) {
    eprintln!(
      "[clawd/service] {}: failed to write plist {}: {}",
      context,
      plist_path.display(),
      e
    );
    return false;
  }
  harden_file_permissions(&plist_path);
  *LAST_MACOS_PLIST_ARGS.lock().unwrap() = Some((setup.program_args, setup.env));
  eprintln!(
    "[clawd/service] {}: wrote current LaunchAgent plist to {}",
    context,
    plist_path.display()
  );
  true
}

const GATEWAY_LOCAL_HEALTH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
const GATEWAY_HEALTH_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(750);

struct GatewayHealthProbeCache {
  checked_at: Option<std::time::Instant>,
  result: bool,
}

static GATEWAY_HEALTH_PROBE_CACHE: once_cell::sync::Lazy<
  tokio::sync::Mutex<GatewayHealthProbeCache>,
> = once_cell::sync::Lazy::new(|| {
  tokio::sync::Mutex::new(GatewayHealthProbeCache {
    checked_at: None,
    result: false,
  })
});

async fn gateway_health_port_ok(timeout: std::time::Duration) -> bool {
  let now = std::time::Instant::now();
  let mut cache = GATEWAY_HEALTH_PROBE_CACHE.lock().await;
  if let Some(checked_at) = cache.checked_at {
    if now.duration_since(checked_at) < GATEWAY_HEALTH_CACHE_TTL {
      return cache.result;
    }
  }

  let client = match reqwest::Client::builder().timeout(timeout).build() {
    Ok(c) => c,
    Err(_) => return false,
  };
  let result = match tokio::time::timeout(
    timeout,
    client.get("http://127.0.0.1:18789/healthz").send(),
  )
  .await
  {
    Ok(Ok(resp)) => {
      resp.status().is_success() || resp.status().as_u16() == 401 || resp.status().as_u16() == 404
    }
    _ => false,
  };
  cache.checked_at = Some(std::time::Instant::now());
  cache.result = result;
  result
}

async fn browser_cdp_port_open(timeout: std::time::Duration) -> bool {
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 18800u16));
  matches!(
    tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await,
    Ok(Ok(_))
  )
}

fn browser_cdp_port_open_sync(timeout: std::time::Duration) -> bool {
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 18800u16));
  std::net::TcpStream::connect_timeout(&addr, timeout).is_ok()
}

async fn gateway_tcp_port_open(timeout: std::time::Duration) -> bool {
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 18789u16));
  matches!(
    tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await,
    Ok(Ok(_))
  )
}

pub async fn gateway_reachable_or_ready(timeout: std::time::Duration) -> bool {
  gateway_health_port_ok(timeout).await
}

fn read_log_tail_lines_bounded(
  paths: &[PathBuf],
  max_bytes: u64,
  max_lines: usize,
) -> std::io::Result<String> {
  let mut last_err: Option<std::io::Error> = None;

  for path in paths {
    let mut file = match fs::File::open(path) {
      Ok(file) => file,
      Err(e) => {
        last_err = Some(e);
        continue;
      }
    };

    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;

    let mut content = String::new();
    file.read_to_string(&mut content)?;

    if start > 0 {
      if let Some(idx) = content.find('\n') {
        content = content[idx + 1..].to_string();
      }
    }

    let mut lines = content.lines().rev().take(max_lines).collect::<Vec<_>>();
    lines.reverse();
    return Ok(lines.join("\n"));
  }

  Err(
    last_err.unwrap_or_else(|| {
      std::io::Error::new(std::io::ErrorKind::NotFound, "no log paths provided")
    }),
  )
}

pub(crate) fn app_clawdbot_home(app_handle: &tauri::AppHandle) -> PathBuf {
  if let Some(home) = default_clawdbot_home_from_env() {
    return home;
  }
  app_handle
    .path_resolver()
    .app_data_dir()
    .unwrap_or_else(|| PathBuf::from("."))
    .join("clawdbot")
}

fn read_embedded_browser_preference_at(app_handle: &tauri::AppHandle) -> bool {
  let home = app_clawdbot_home(app_handle);
  let current = home.join("openclaw.json");
  let legacy = home.join("clawdbot.json");
  let path = if current.exists() || !legacy.exists() {
    current
  } else {
    legacy
  };
  fs::read_to_string(path)
    .ok()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|config| {
      config
        .pointer("/browser/headless")
        .and_then(|value| value.as_bool())
    })
    .unwrap_or(false)
}

fn knapsack_openclaw_workspace_path(clawdbot_home: &Path) -> PathBuf {
  clawdbot_home.join("workspace")
}

fn ensure_knapsack_agent_defaults(cfg: &mut serde_json::Value, clawdbot_home: &Path) -> bool {
  let mut patched = false;

  if cfg.get("agents").is_none() {
    cfg
      .as_object_mut()
      .unwrap()
      .insert("agents".to_string(), serde_json::json!({}));
    patched = true;
  }

  if cfg.pointer("/agents/defaults").is_none() {
    cfg
      .pointer_mut("/agents")
      .unwrap()
      .as_object_mut()
      .unwrap()
      .insert("defaults".to_string(), serde_json::json!({}));
    patched = true;
  }

  let defaults = cfg
    .pointer_mut("/agents/defaults")
    .unwrap()
    .as_object_mut()
    .unwrap();

  let workspace = knapsack_openclaw_workspace_path(clawdbot_home)
    .to_string_lossy()
    .to_string();
  if defaults.get("workspace").and_then(|v| v.as_str()) != Some(workspace.as_str()) {
    defaults.insert("workspace".to_string(), serde_json::json!(workspace));
    eprintln!("[clawd/service] Patched agents.defaults.workspace to app-local workspace");
    patched = true;
  }

  if defaults.get("skipBootstrap").and_then(|v| v.as_bool()) != Some(true) {
    defaults.insert("skipBootstrap".to_string(), serde_json::json!(true));
    eprintln!("[clawd/service] Patched agents.defaults.skipBootstrap to true");
    patched = true;
  }

  patched
}

/// Workaround for OpenClaw upstream issue #23006 / #46997: the auto-pairing
/// flow creates paired devices with only `operator.read` scope, causing every
/// `browser.request` call to fail with "missing scope: operator.write".  This
/// function patches `paired.json` to ensure all paired devices have
/// `operator.admin` scope (which normalizes to include read + write).
///
/// Called before starting the gateway and periodically afterwards, since the
/// gateway may rewrite paired.json during auto-pairing.
pub fn patch_paired_json_scopes(app_handle: &tauri::AppHandle) {
  let clawdbot_home = app_clawdbot_home(app_handle);

  // Paths to check: app state and app-nested OpenClaw state. Normal desktop
  // runs also repair the CLI fallback; direct QA must not mutate that real
  // user-owned state.
  let mut candidates: Vec<PathBuf> = Vec::new();
  candidates.push(clawdbot_home.join("devices").join("paired.json"));
  candidates.push(
    clawdbot_home
      .join(".openclaw")
      .join("devices")
      .join("paired.json"),
  );
  if should_manage_global_cli_state(qa_direct_gateway_mode()) {
    if let Some(home) = dirs::home_dir() {
      candidates.push(home.join(".openclaw").join("devices").join("paired.json"));
    }
  }

  for paired_path in &candidates {
    if !paired_path.exists() {
      continue;
    }
    let Ok(content) = fs::read_to_string(paired_path) else {
      continue;
    };
    let Ok(mut state) = serde_json::from_str::<serde_json::Value>(&content) else {
      eprintln!(
        "[clawd/service] paired.json at {} is not valid JSON — skipping scope patch",
        paired_path.display()
      );
      continue;
    };

    let mut changed = false;
    // Supports both observed layouts:
    //   { pairedByDeviceId: { <id>: { ... } } }
    //   { <id>: { scopes, approvedScopes, tokens } }
    if let Some(paired_map) = state
      .get_mut("pairedByDeviceId")
      .and_then(|v| v.as_object_mut())
    {
      changed |= ensure_paired_device_map_operator_scopes(paired_map);
    } else if let Some(paired_map) = state.as_object_mut() {
      changed |= ensure_paired_device_map_operator_scopes(paired_map);
    }

    if changed {
      match serde_json::to_string_pretty(&state) {
        Ok(s) => match fs::write(paired_path, s) {
          Ok(_) => eprintln!(
            "[clawd/service] Patched paired.json at {} to include operator.admin scope (workaround for OpenClaw #23006)",
            paired_path.display()
          ),
          Err(e) => eprintln!(
            "[clawd/service] WARNING: failed to write patched paired.json at {}: {}",
            paired_path.display(),
            e
          ),
        },
        Err(e) => eprintln!(
          "[clawd/service] WARNING: failed to serialize patched paired.json: {}",
          e
        ),
      }
    }
  }
}

fn ensure_paired_device_map_operator_scopes(
  paired_map: &mut serde_json::Map<String, serde_json::Value>,
) -> bool {
  let mut changed = false;

  for (_device_id, device) in paired_map.iter_mut() {
    let Some(device_obj) = device.as_object_mut() else {
      continue;
    };
    for key in ["scopes", "approvedScopes"] {
      if ensure_operator_admin_scope(
        device_obj
          .entry(key.to_string())
          .or_insert_with(|| serde_json::json!([])),
      ) {
        changed = true;
      }
    }
    if let Some(tokens) = device_obj.get_mut("tokens").and_then(|v| v.as_object_mut()) {
      for (_role, token) in tokens.iter_mut() {
        let Some(token_obj) = token.as_object_mut() else {
          continue;
        };
        if ensure_operator_admin_scope(
          token_obj
            .entry("scopes".to_string())
            .or_insert_with(|| serde_json::json!([])),
        ) {
          changed = true;
        }
      }
    }
  }

  changed
}

/// Ensure a JSON scopes array includes "operator.admin".  Returns true if
/// the array was modified.  Also ensures "operator.read" and "operator.write"
/// are present (matching the gateway's normalization).
fn ensure_operator_admin_scope(value: &mut serde_json::Value) -> bool {
  let Some(arr) = value.as_array_mut() else {
    *value = serde_json::json!(["operator.admin", "operator.read", "operator.write"]);
    return true;
  };
  let mut changed = false;
  for scope in ["operator.admin", "operator.read", "operator.write"] {
    let present = arr.iter().any(|v| v.as_str() == Some(scope));
    if !present {
      arr.push(serde_json::Value::String(scope.to_string()));
      changed = true;
    }
  }
  changed
}

fn ensure_dir(p: &Path) -> Result<(), String> {
  fs::create_dir_all(p).map_err(|e| format!("Failed to create dir {}: {}", p.display(), e))
}

/// Returns true if an allowFrom JSON value is absent or effectively empty.
/// An array is "empty" if it has no elements or all elements are blank strings.
fn is_empty_allow_from(value: Option<&serde_json::Value>) -> bool {
  match value {
    None => true,
    Some(v) => match v.as_array() {
      None => true,
      Some(arr) => arr
        .iter()
        .all(|item| item.as_str().map(|s| s.trim().is_empty()).unwrap_or(false)),
    },
  }
}

fn normalize_imessage_owner_identifier(raw: &str) -> Option<String> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return None;
  }
  if trimmed == IMESSAGE_OWNER_UNCONFIGURED_SENTINEL {
    return Some(trimmed.to_string());
  }
  if trimmed.contains('@') {
    return Some(trimmed.to_lowercase());
  }
  Some(trimmed.replace(char::is_whitespace, ""))
}

fn push_imessage_owner_identifier(entries: &mut Vec<String>, raw: &str) {
  let Some(normalized) = normalize_imessage_owner_identifier(raw) else {
    return;
  };
  if !entries.iter().any(|entry| entry == &normalized) {
    entries.push(normalized);
  }
}

fn knapsack_profile_email_from_disk() -> Option<String> {
  let home_dir = dirs::home_dir()?;
  let profile_path = home_dir.join(".knapsack").join("profile.dat");
  let raw = fs::read_to_string(profile_path).ok()?;
  let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
  json
    .get("KN_PROFILE")
    .and_then(|profile| profile.get("email"))
    .and_then(|email| email.as_str())
    .and_then(normalize_imessage_owner_identifier)
}

pub(super) fn knapsack_email_from_tokens() -> Option<String> {
  let home = default_clawdbot_home_from_env()?;
  let raw = fs::read_to_string(home.join("tokens.json")).ok()?;
  let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
  json
    .get("knapsack_email")
    .and_then(|email| email.as_str())
    .and_then(normalize_imessage_owner_identifier)
}

#[cfg(test)]
mod clawdbot_home_env_tests {
  use super::default_clawdbot_home_from_env;
  use std::ffi::OsString;
  use std::path::PathBuf;
  use std::sync::{Mutex, OnceLock};

  fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
  }

  #[test]
  fn default_clawdbot_home_prefers_explicit_state_dir() {
    let _guard = env_lock().lock().unwrap();
    let previous_state = std::env::var_os("OPENCLAW_STATE_DIR");
    let previous_home = std::env::var_os("OPENCLAW_HOME");

    std::env::set_var("OPENCLAW_STATE_DIR", "/tmp/knapsack-qa-state");
    std::env::set_var("OPENCLAW_HOME", "/tmp/knapsack-qa-home");

    assert_eq!(
      default_clawdbot_home_from_env(),
      Some(PathBuf::from("/tmp/knapsack-qa-state"))
    );

    match previous_state {
      Some(value) => std::env::set_var("OPENCLAW_STATE_DIR", value),
      None => std::env::remove_var("OPENCLAW_STATE_DIR"),
    }
    match previous_home {
      Some(value) => std::env::set_var("OPENCLAW_HOME", value),
      None => std::env::remove_var("OPENCLAW_HOME"),
    }
  }

  #[test]
  fn default_clawdbot_home_falls_back_to_openclaw_home() {
    let _guard = env_lock().lock().unwrap();
    let previous_state = std::env::var_os("OPENCLAW_STATE_DIR");
    let previous_home = std::env::var_os("OPENCLAW_HOME");

    std::env::remove_var("OPENCLAW_STATE_DIR");
    std::env::set_var("OPENCLAW_HOME", "/tmp/knapsack-qa-home");

    assert_eq!(
      default_clawdbot_home_from_env(),
      Some(PathBuf::from("/tmp/knapsack-qa-home"))
    );

    match previous_state {
      Some(value) => std::env::set_var("OPENCLAW_STATE_DIR", value),
      None => std::env::remove_var("OPENCLAW_STATE_DIR"),
    }
    match previous_home {
      Some(value) => std::env::set_var("OPENCLAW_HOME", value),
      None => std::env::remove_var("OPENCLAW_HOME"),
    }
  }
}

/// Configuration alone cannot prove the signed-in account owns an Apple handle.
/// Preserve explicit administrator allowlists, but never infer one from account email.
pub(crate) fn safe_default_imessage_allow_from() -> Vec<String> {
  let mut entries = Vec::new();
  if let Ok(raw) = std::env::var("KNAPSACK_IMESSAGE_ALLOW_FROM") {
    for part in raw.split(',') { push_imessage_owner_identifier(&mut entries, part); }
  }
  if entries.is_empty() {
    entries.push(IMESSAGE_OWNER_UNCONFIGURED_SENTINEL.to_string());
  }

  entries
}

pub(crate) fn visible_imessage_allow_from(entries: Vec<String>) -> Vec<String> {
  entries
    .into_iter()
    .filter(|entry| entry != IMESSAGE_OWNER_UNCONFIGURED_SENTINEL)
    .collect()
}

fn ensure_imessage_allowlist_config(cfg: &mut serde_json::Value) -> bool {
  let Some(ch) = cfg
    .pointer_mut("/channels/imessage")
    .and_then(|value| value.as_object_mut())
  else {
    return false;
  };

  let mut patched = false;
  let current_policy = ch
    .get("dmPolicy")
    .and_then(|value| value.as_str())
    .unwrap_or("allowlist")
    .to_string();

  if current_policy != "disabled" && current_policy != "allowlist" {
    ch.insert("dmPolicy".to_string(), serde_json::json!("allowlist"));
    eprintln!(
      "[clawd/service] Migrated iMessage dmPolicy from {:?} to allowlist to avoid pairing-code exposure",
      current_policy
    );
    patched = true;
  }

  if current_policy == "disabled"
    && ch.get("enabled").and_then(|value| value.as_bool()) != Some(false)
  {
    ch.insert("enabled".to_string(), serde_json::json!(false));
    eprintln!("[clawd/service] Migrated iMessage dmPolicy=disabled to enabled=false");
    patched = true;
  }

  let needs_allow_from = ch
    .get("allowFrom")
    .map(|value| is_empty_allow_from(Some(value)))
    .unwrap_or(true);

  if current_policy != "disabled" && needs_allow_from {
    ch.insert(
      "allowFrom".to_string(),
      serde_json::json!(safe_default_imessage_allow_from()),
    );
    eprintln!("[clawd/service] Seeded iMessage allowFrom with the owner identity default");
    patched = true;
  }

  patched
}

/// Auto-heal OpenClaw channel configs where `dmPolicy="allowlist"` but
/// `allowFrom` is missing or empty. Such configs fail Zod validation and
/// cause fatal CLI errors ("openclaw logs", "status", etc.).
///
/// Strategy: downgrade `dmPolicy` from "allowlist" to "pairing" so the
/// gateway can start. The user retains their other channel settings intact.
///
/// The bundled gateway now validates channel `streaming` as an object. Older
/// app builds wrote scalar values like `"off"` / `"partial"`; normalize those
/// before launch so one stale account cannot wedge the whole gateway.
fn normalize_channel_streaming_config(val: &serde_json::Value) -> Option<serde_json::Value> {
  match val {
    serde_json::Value::String(s)
      if matches!(s.as_str(), "off" | "partial" | "block" | "progress") =>
    {
      Some(serde_json::json!({ "mode": s }))
    }
    serde_json::Value::Bool(enabled) => Some(serde_json::json!({
      "mode": if *enabled { "partial" } else { "off" }
    })),
    serde_json::Value::Object(obj) => {
      let mode = obj.get("mode")?.as_str()?;
      if matches!(mode, "off" | "partial" | "block" | "progress") {
        None
      } else {
        Some(serde_json::json!({ "mode": "partial" }))
      }
    }
    _ => None,
  }
}

/// Handles:
///   - Non-object channel entries (must be object per gateway schema) — removed
///   - Top-level per-channel `dmPolicy` / `allowFrom`
///   - Per-account `dmPolicy` / `allowFrom` inside `channels.*.accounts.*`
///   - Google Chat's `dm.policy` / `dm.allowFrom` sub-object
///   - `streaming` scalar → object upgrade (OpenClaw schema migration)
///
/// Returns `true` if any fields were modified (caller should persist config).
fn sanitize_channel_allowlist_configs(cfg: &mut serde_json::Value) -> bool {
  let mut patched = ensure_imessage_allowlist_config(cfg);

  let channel_names: Vec<String> = cfg
    .get("channels")
    .and_then(|v| v.as_object())
    .map(|obj| obj.keys().cloned().collect())
    .unwrap_or_default();

  // Remove any channel entries that are not objects — the gateway rejects them
  // with "invalid config: must be object" and refuses to reload the config.
  let non_object_channels: Vec<String> = channel_names
    .iter()
    .filter(|name| {
      cfg
        .pointer(&format!("/channels/{}", name))
        .map(|v| !v.is_object())
        .unwrap_or(false)
    })
    .cloned()
    .collect();
  if !non_object_channels.is_empty() {
    if let Some(channels_obj) = cfg.get_mut("channels").and_then(|v| v.as_object_mut()) {
      for name in &non_object_channels {
        channels_obj.remove(name);
        eprintln!(
          "[clawd/service] Removed invalid channels.{} (not an object — gateway requires object)",
          name
        );
      }
    }
    patched = true;
  }

  // Re-collect names after removal (non-object ones are gone now)
  let channel_names: Vec<String> = cfg
    .get("channels")
    .and_then(|v| v.as_object())
    .map(|obj| obj.keys().cloned().collect())
    .unwrap_or_default();

  for channel_name in &channel_names {
    // ── Top-level dmPolicy / allowFrom ───────────────────────────────
    let channel_ptr = format!("/channels/{}", channel_name);

    let dm_policy = cfg
      .pointer(&format!("{}/dmPolicy", channel_ptr))
      .and_then(|v| v.as_str())
      .map(|s| s.to_string());

    if dm_policy.as_deref() == Some("allowlist") {
      let allow_from = cfg.pointer(&format!("{}/allowFrom", channel_ptr));
      if is_empty_allow_from(allow_from) {
        if let Some(ch) = cfg
          .pointer_mut(&channel_ptr)
          .and_then(|v| v.as_object_mut())
        {
          ch.insert("dmPolicy".to_string(), serde_json::json!("pairing"));
          eprintln!(
            "[clawd/service] Auto-fixed invalid OpenClaw config: \
             channels.{}.dmPolicy=\"allowlist\" but allowFrom is missing/empty \
             — downgraded to \"pairing\"",
            channel_name
          );
          patched = true;
        }
      }
    }

    // ── Google Chat: dm.policy / dm.allowFrom ────────────────────────
    // Google Chat uses a nested `dm` object for its DM policy.
    let gc_dm_policy = cfg
      .pointer(&format!("{}/dm/policy", channel_ptr))
      .and_then(|v| v.as_str())
      .map(|s| s.to_string());

    if gc_dm_policy.as_deref() == Some("allowlist") {
      let gc_allow_from = cfg.pointer(&format!("{}/dm/allowFrom", channel_ptr));
      if is_empty_allow_from(gc_allow_from) {
        if let Some(dm_obj) = cfg
          .pointer_mut(&format!("{}/dm", channel_ptr))
          .and_then(|v| v.as_object_mut())
        {
          dm_obj.insert("policy".to_string(), serde_json::json!("pairing"));
          eprintln!(
            "[clawd/service] Auto-fixed invalid OpenClaw config: \
             channels.{}.dm.policy=\"allowlist\" but dm.allowFrom is missing/empty \
             — downgraded to \"pairing\"",
            channel_name
          );
          patched = true;
        }
      }
    }

    // ── Streaming scalar → object upgrade (channel-level) ──────────────
    let normalized_streaming = cfg
      .pointer(&format!("{}/streaming", channel_ptr))
      .and_then(normalize_channel_streaming_config);
    if let Some(streaming) = normalized_streaming {
      if let Some(ch) = cfg
        .pointer_mut(&channel_ptr)
        .and_then(|v| v.as_object_mut())
      {
        ch.insert("streaming".to_string(), streaming);
        eprintln!(
          "[clawd/service] Auto-fixed channels.{}.streaming: scalar → object",
          channel_name
        );
        patched = true;
      }
    }

    if let Some(ch) = cfg
      .pointer(&format!("{}/streaming", channel_ptr))
      .and_then(|v| v.as_object())
    {
      let invalid_mode = ch
        .get("mode")
        .and_then(|v| v.as_str())
        .map(|mode| !matches!(mode, "off" | "partial" | "block" | "progress"))
        .unwrap_or(false);
      if invalid_mode {
        let normalized = cfg
          .pointer(&format!("{}/streaming", channel_ptr))
          .and_then(normalize_channel_streaming_config);
        if let Some(streaming) = normalized {
          if let Some(ch) = cfg
            .pointer_mut(&channel_ptr)
            .and_then(|v| v.as_object_mut())
          {
            ch.insert("streaming".to_string(), streaming);
            patched = true;
          }
        }
      }
    }

    if cfg
      .pointer(&format!("{}/streaming", channel_ptr))
      .map(|v| !(v.is_object() || v.is_null()))
      .unwrap_or(false)
    {
      let streaming_opt = cfg
        .pointer(&format!("{}/streaming", channel_ptr))
        .and_then(normalize_channel_streaming_config);
      if let Some(streaming) = streaming_opt {
        if let Some(ch) = cfg
          .pointer_mut(&channel_ptr)
          .and_then(|v| v.as_object_mut())
        {
          ch.insert("streaming".to_string(), streaming);
          eprintln!(
            "[clawd/service] Auto-fixed channels.{}.streaming: scalar → object",
            channel_name
          );
          patched = true;
        }
      }
    }

    // ── Per-account dmPolicy / allowFrom ────────────────────────────
    // Multi-account channels (telegram, discord, slack, irc, …) can have
    // per-account overrides under `channels.<channel>.accounts.<id>`.
    let account_names: Vec<String> = cfg
      .pointer(&format!("{}/accounts", channel_ptr))
      .and_then(|v| v.as_object())
      .map(|obj| obj.keys().cloned().collect())
      .unwrap_or_default();

    // Parent-level allowFrom serves as fallback per the gateway schema.
    let parent_allow_from_empty =
      is_empty_allow_from(cfg.pointer(&format!("{}/allowFrom", channel_ptr)));

    for account_name in &account_names {
      let acct_ptr = format!("{}/accounts/{}", channel_ptr, account_name);

      let acct_dm_policy = cfg
        .pointer(&format!("{}/dmPolicy", acct_ptr))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

      if acct_dm_policy.as_deref() == Some("allowlist") {
        let acct_allow_from = cfg.pointer(&format!("{}/allowFrom", acct_ptr));
        // Only invalid if BOTH account-level and parent-level allowFrom are empty.
        let effective_empty = is_empty_allow_from(acct_allow_from) && parent_allow_from_empty;
        if effective_empty {
          if let Some(acct) = cfg.pointer_mut(&acct_ptr).and_then(|v| v.as_object_mut()) {
            acct.insert("dmPolicy".to_string(), serde_json::json!("pairing"));
            eprintln!(
              "[clawd/service] Auto-fixed invalid OpenClaw config: \
               channels.{}.accounts.{}.dmPolicy=\"allowlist\" but allowFrom is \
               missing/empty (and no parent allowFrom) — downgraded to \"pairing\"",
              channel_name, account_name
            );
            patched = true;
          }
        }
      }

      // ── Streaming scalar → object upgrade (per-account) ─────────────
      let acct_streaming_opt = cfg
        .pointer(&format!("{}/streaming", acct_ptr))
        .and_then(normalize_channel_streaming_config);
      if let Some(streaming) = acct_streaming_opt {
        if let Some(acct) = cfg.pointer_mut(&acct_ptr).and_then(|v| v.as_object_mut()) {
          acct.insert("streaming".to_string(), streaming);
          eprintln!(
            "[clawd/service] Auto-fixed channels.{}.accounts.{}.streaming: scalar → object",
            channel_name, account_name
          );
          patched = true;
        }
      }

      if cfg
        .pointer(&format!("{}/streaming", acct_ptr))
        .map(|v| !(v.is_object() || v.is_null()))
        .unwrap_or(false)
      {
        let streaming_opt = cfg
          .pointer(&format!("{}/streaming", acct_ptr))
          .and_then(normalize_channel_streaming_config);
        if let Some(streaming) = streaming_opt {
          if let Some(acct) = cfg.pointer_mut(&acct_ptr).and_then(|v| v.as_object_mut()) {
            acct.insert("streaming".to_string(), streaming);
            eprintln!(
              "[clawd/service] Auto-fixed channels.{}.accounts.{}.streaming: scalar → object",
              channel_name, account_name
            );
            patched = true;
          }
        }
      }
    }
  }

  patched
}

/// Remove legacy keys that the bundled gateway schema rejects before startup.
/// The gateway restores invalid configs from backup and then immediately
/// crashes again, so these patches need to run in the Tauri supervisor too.
fn sanitize_rejected_legacy_config_keys(cfg: &mut serde_json::Value) -> bool {
  let mut patched = false;

  if cfg.pointer("/skills/config").is_some() {
    if let Some(skills) = cfg.pointer_mut("/skills").and_then(|v| v.as_object_mut()) {
      skills.remove("config");
      eprintln!("[clawd/service] Removed invalid OpenClaw config key: skills.config");
      patched = true;
    }
  }

  if cfg.pointer("/agents/defaults/llm").is_some() {
    if let Some(defaults) = cfg
      .pointer_mut("/agents/defaults")
      .and_then(|v| v.as_object_mut())
    {
      defaults.remove("llm");
      eprintln!("[clawd/service] Removed legacy OpenClaw config key: agents.defaults.llm");
      patched = true;
    }
  }

  fn scrub_slack_progress(
    progress: &mut serde_json::Map<String, serde_json::Value>,
    path: &str,
  ) -> bool {
    let mut changed = false;
    let unsupported_keys = [
      "nativeTaskCards",
      "label",
      "labels",
      "maxLines",
      "maxLineChars",
      "render",
    ];
    for key in unsupported_keys {
      if progress.remove(key).is_some() {
        eprintln!(
          "[clawd/service] Removed unsupported OpenClaw config key: {}.{}",
          path, key
        );
        changed = true;
      }
    }
    changed
  }

  if let Some(progress) = cfg
    .pointer_mut("/channels/slack/streaming/progress")
    .and_then(|v| v.as_object_mut())
  {
    patched |= scrub_slack_progress(progress, "channels.slack.streaming.progress");
  }

  if let Some(accounts) = cfg
    .pointer_mut("/channels/slack/accounts")
    .and_then(|v| v.as_object_mut())
  {
    for (account_id, account_cfg) in accounts.iter_mut() {
      if let Some(progress) = account_cfg
        .pointer_mut("/streaming/progress")
        .and_then(|v| v.as_object_mut())
      {
        patched |= scrub_slack_progress(
          progress,
          &format!("channels.slack.accounts.{}.streaming.progress", account_id),
        );
      }
    }
  }

  fn remove_redaction_sentinels(value: &mut serde_json::Value, path: &str) -> bool {
    match value {
      serde_json::Value::Object(obj) => {
        let mut patched = false;
        let keys_to_remove: Vec<String> = obj
          .iter()
          .filter_map(|(key, val)| {
            if val.as_str() == Some("__OPENCLAW_REDACTED__") {
              Some(key.clone())
            } else {
              None
            }
          })
          .collect();
        for key in keys_to_remove {
          obj.remove(&key);
          eprintln!(
            "[clawd/service] Removed invalid OpenClaw redaction sentinel at {}/{}",
            path, key
          );
          patched = true;
        }
        for (key, val) in obj.iter_mut() {
          let child_path = if path.is_empty() {
            format!("/{}", key)
          } else {
            format!("{}/{}", path, key)
          };
          patched |= remove_redaction_sentinels(val, &child_path);
        }
        patched
      }
      serde_json::Value::Array(arr) => {
        let mut patched = false;
        for (idx, val) in arr.iter_mut().enumerate() {
          patched |= remove_redaction_sentinels(val, &format!("{}/{}", path, idx));
        }
        patched
      }
      _ => false,
    }
  }

  patched |= remove_redaction_sentinels(cfg, "");

  // Remove stale external plugin entries that the bundled desktop gateway
  // does not ship and that routinely survive upgrades in disabled form.
  // Leaving them in place is harmless to runtime, but it creates scary
  // "plugin not found" warnings that bleed into diagnostics and erode trust.
  const STALE_OPTIONAL_PLUGIN_IDS: &[&str] =
    &["codex", "duckduckgo", "google", "groq", "openrouter"];

  if let Some(allow) = cfg
    .pointer_mut("/plugins/allow")
    .and_then(|value| value.as_array_mut())
  {
    let before_len = allow.len();
    allow.retain(|value| {
      value
        .as_str()
        .map(|id| !STALE_OPTIONAL_PLUGIN_IDS.contains(&id))
        .unwrap_or(true)
    });
    if allow.len() != before_len {
      eprintln!("[clawd/service] Removed stale plugin ids from plugins.allow");
      patched = true;
    }
  }

  if let Some(entries) = cfg
    .pointer_mut("/plugins/entries")
    .and_then(|value| value.as_object_mut())
  {
    let stale_ids: Vec<String> = STALE_OPTIONAL_PLUGIN_IDS
      .iter()
      .filter_map(|id| entries.contains_key(*id).then_some((*id).to_string()))
      .collect();
    for id in stale_ids {
      entries.remove(&id);
      eprintln!(
        "[clawd/service] Removed stale bundled-plugin config entry: plugins.entries.{}",
        id
      );
      patched = true;
    }
  }

  // The desktop bundle already provides browser-backed web search and no
  // longer installs the old DuckDuckGo plugin. Remove the stale provider pin
  // so the gateway can auto-detect the supported search path without warning.
  if cfg
    .pointer("/tools/web/search/provider")
    .and_then(|value| value.as_str())
    == Some("duckduckgo")
  {
    if let Some(search) = cfg
      .pointer_mut("/tools/web/search")
      .and_then(|value| value.as_object_mut())
    {
      search.remove("provider");
      eprintln!("[clawd/service] Removed stale tools.web.search.provider=duckduckgo override");
      patched = true;
    }
  }

  patched
}

/// Apply `sanitize_channel_allowlist_configs` to a config file on disk.
/// Non-destructive: only writes back when a change was actually made.
/// Logs a clear warning but never panics or returns an error — startup
/// must succeed even if the patch cannot be persisted.
fn sanitize_config_file_version(cfg: &mut serde_json::Value, bundle_version: &str) -> bool {
  if bundle_version.trim().is_empty() {
    return false;
  }

  let mut patched = false;
  if let Some(meta) = cfg
    .pointer_mut("/meta")
    .and_then(|meta| meta.as_object_mut())
  {
    match meta.get("lastTouchedVersion").and_then(|v| v.as_str()) {
      Some(version) if version == bundle_version => {}
      _ => {
        meta.insert(
          "lastTouchedVersion".to_string(),
          serde_json::Value::String(bundle_version.to_string()),
        );
        patched = true;
      }
    }
  } else {
    cfg.as_object_mut().map(|obj| {
      obj.insert(
        "meta".to_string(),
        serde_json::json!({
          "lastTouchedVersion": bundle_version,
        }),
      );
      patched = true;
    });
  }

  patched
}

fn sanitize_config_file_allowlist(config_path: &Path, bundle_version: Option<&str>) {
  sanitize_config_file(config_path, bundle_version, false);
}

fn sanitize_config_file(
  config_path: &Path,
  bundle_version: Option<&str>,
  app_owned: bool,
) {
  let contents = match fs::read_to_string(config_path) {
    Ok(s) => s,
    Err(_) => return, // file absent or unreadable — nothing to fix
  };
  let mut cfg: serde_json::Value = match serde_json::from_str(&contents) {
    Ok(v) => v,
    Err(_) => return, // not valid JSON — leave alone, gateway will report the real error
  };
  let mut patched = sanitize_channel_allowlist_configs(&mut cfg)
    | sanitize_rejected_legacy_config_keys(&mut cfg)
    | ensure_knapsack_plugin_allowlist(&mut cfg)
    | sanitize_invalid_default_agent_model_config(&mut cfg);
  if app_owned {
    patched |= cap_saved_local_ollama_context(&mut cfg);
  }
  if let Some(version) = bundle_version {
    patched = sanitize_config_file_version(&mut cfg, version) || patched;
  }
  if patched {
    match fs::write(
      config_path,
      serde_json::to_string_pretty(&cfg).unwrap_or_default(),
    ) {
      Ok(_) => eprintln!(
        "[clawd/service] Persisted auto-fixed OpenClaw config to {}",
        config_path.display()
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Could not persist allowlist fix to {}: {}",
        config_path.display(),
        e
      ),
    }
  }
  // Tighten perms whether or not we wrote — the file may have been
  // created by another tool with a permissive default umask.
  harden_file_permissions(config_path);
  if let Some(parent) = config_path.parent() {
    harden_dir_permissions(parent);
  }
}

fn is_invalid_gateway_model_ref(value: &str) -> bool {
  let trimmed = value.trim();
  if trimmed.is_empty() {
    return true;
  }
  if trimmed.eq_ignore_ascii_case("auto")
    || trimmed.eq_ignore_ascii_case("openai/auto")
    || trimmed.eq_ignore_ascii_case("openrouter/auto")
  {
    return true;
  }
  if trimmed.eq_ignore_ascii_case("openrouter/free") {
    return true;
  }
  trimmed
    .split('/')
    .next()
    .map(|provider| provider.eq_ignore_ascii_case("knapsack"))
    .unwrap_or(false)
}

fn sanitize_invalid_default_agent_model_config(cfg: &mut serde_json::Value) -> bool {
  let Some(current) = cfg.pointer("/agents/defaults/model").cloned() else {
    return false;
  };

  let invalid = match &current {
    serde_json::Value::String(model) => is_invalid_gateway_model_ref(model),
    serde_json::Value::Object(map) => {
      let primary_invalid = map
        .get("primary")
        .and_then(|v| v.as_str())
        .map(is_invalid_gateway_model_ref)
        .unwrap_or(true);
      let fallback_invalid = map
        .get("fallbacks")
        .and_then(|v| v.as_array())
        .map(|arr| {
          arr
            .iter()
            .filter_map(|v| v.as_str())
            .any(is_invalid_gateway_model_ref)
        })
        .unwrap_or(false);
      primary_invalid || fallback_invalid
    }
    _ => true,
  };

  if !invalid {
    return false;
  }

  let repaired = crate::clawd::gateway_client::build_model_config();
  if let Some(defaults) = cfg
    .pointer_mut("/agents/defaults")
    .and_then(|v| v.as_object_mut())
  {
    defaults.insert("model".to_string(), repaired.clone());
    eprintln!(
      "[clawd/service] Auto-fixed invalid agents.defaults.model {:?} -> {:?}",
      current, repaired
    );
    return true;
  }

  false
}

fn reconcile_default_agent_model_config(cfg: &mut serde_json::Value) -> bool {
  // The Settings model picker is the source of truth. Without an explicit
  // picker choice, preserve custom gateway configuration.
  let active_provider = std::env::var("KNAPSACK_ACTIVE_PROVIDER")
    .unwrap_or_default()
    .trim()
    .to_lowercase();
  if active_provider.is_empty() {
    return false;
  }

  let Some(current) = cfg.pointer("/agents/defaults/model").cloned() else {
    return false;
  };

  let expected = crate::clawd::gateway_client::build_model_config();
  if current == expected {
    return false;
  }

  let expected_primary = match &expected {
    serde_json::Value::String(model) => Some(model.as_str()),
    serde_json::Value::Object(map) => map.get("primary").and_then(|value| value.as_str()),
    _ => None,
  };

  let Some(expected_primary) = expected_primary else {
    return false;
  };

  // resolve_default_model() may fall through to another provider when the
  // selected provider is missing credentials. Do not turn that fallback into
  // a persisted selection; wait for the user to repair the selected provider.
  let expected_provider = expected_primary
    .split('/')
    .next()
    .unwrap_or("")
    .to_lowercase();
  let selection_matches = match active_provider.as_str() {
    "gemini" => matches!(expected_provider.as_str(), "google" | "gemini" | "vertex"),
    "google-gemini-cli" => expected_provider == "google-gemini-cli",
    "knapsack" => matches!(
      expected_provider.as_str(),
      "knapsack-local" | "google-gemini-cli"
    ),
    provider => expected_provider == provider,
  };
  if !selection_matches || !crate::clawd::gateway_client::gateway_model_ref_usable(expected_primary)
  {
    return false;
  }

  if let Some(defaults) = cfg
    .pointer_mut("/agents/defaults")
    .and_then(|value| value.as_object_mut())
  {
    defaults.insert("model".to_string(), expected.clone());
    eprintln!(
      "[clawd/service] Synchronized agents.defaults.model with saved model selection {:?} -> {:?}",
      current, expected
    );
    return true;
  }

  false
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct StoredTokens {
  gateway_token: String,
  browser_control_token: String,
  #[serde(default)]
  desktop_api_token: String,
  #[serde(default)]
  mobile_pairing_token: String,

  // Optional: used by the embedded Clawdbot browser server chat agent.
  groq_api_key: Option<String>,
  openai_api_key: Option<String>,
  openai_model: Option<String>,

  // Multi-provider support
  #[serde(default)]
  anthropic_api_key: Option<String>,
  #[serde(default)]
  anthropic_model: Option<String>,
  #[serde(default)]
  gemini_api_key: Option<String>,
  #[serde(default)]
  gemini_model: Option<String>,
  #[serde(default)]
  groq_model: Option<String>,
  #[serde(default)]
  xai_api_key: Option<String>,
  #[serde(default)]
  xai_model: Option<String>,
  // OpenRouter support (access many models via openrouter.ai)
  #[serde(default)]
  openrouter_api_key: Option<String>,
  #[serde(default)]
  openrouter_model: Option<String>,
  // TrustedRouter support (OpenAI-compatible attested router)
  #[serde(default)]
  trustedrouter_api_key: Option<String>,
  #[serde(default)]
  trustedrouter_model: Option<String>,

  /// Which provider is currently selected: "openai", "anthropic", "gemini", "groq", "xai", "openrouter", "trustedrouter", "ollama"
  #[serde(default)]
  active_provider: Option<String>,

  // Ollama support. Local models use a harmless marker key; Ollama Cloud uses
  // the user's real key, stored alongside the other provider keys.
  #[serde(default)]
  ollama_enabled: Option<bool>,
  #[serde(default)]
  ollama_model: Option<String>,
  #[serde(default)]
  ollama_base_url: Option<String>,
  #[serde(default)]
  ollama_cloud_enabled: Option<bool>,
  #[serde(default)]
  ollama_cloud_api_key: Option<String>,

  /// When set, always run the OpenClaw session sandbox in Docker "all" mode
  /// (every session, not just non-main ones) instead of the default
  /// "non-main"/auto behaviour. Docker availability is still probed — this
  /// never blocks startup when Docker isn't actually installed/running (see
  /// `docker_session_sandbox_available`); it only changes the requested mode
  /// once Docker is confirmed available.
  #[serde(default)]
  force_docker_mode: Option<bool>,

  /// Additional provider API keys (env_var_name -> key).
  /// These are passed as environment variables to the OpenClaw subprocess.
  /// e.g. {"MINIMAX_API_KEY": "...", "ZAI_API_KEY": "...", "HF_TOKEN": "..."}
  #[serde(default)]
  extra_provider_keys: Option<std::collections::HashMap<String, String>>,

  /// Preferred coding CLI when multiple keys are available: "claude", "codex", "antigravity" (Google Antigravity CLI), "gemini" (legacy Google Gemini CLI), or "opencode".
  /// When unset, auto-selects based on which API key is present
  /// (Anthropic → claude, OpenAI → codex, Google → antigravity where interactive terminal support is available).
  #[serde(default)]
  preferred_coding_agent: Option<String>,

  // Knapsack cloud inference (no API key — uses the user's Knapsack JWT)
  #[serde(default)]
  knapsack_email: Option<String>,
  #[serde(default)]
  knapsack_model: Option<String>,
  #[serde(default)]
  knapsack_access_token: Option<String>,
  #[serde(default)]
  knapsack_refresh_token: Option<String>,

  /// Shared HMAC secret used to sign short-lived capability JWTs for the Scout
  /// Snowflake identity broker. Read only by the `--internal-mcp-snowflake`
  /// subprocess; never exported as a gateway env var and never written into
  /// openclaw.json (see clawd/snowflake_mcp.rs).
  #[serde(default)]
  session_capability_secret: Option<String>,
}

const OLLAMA_LOCAL_BASE_URL: &str = "http://127.0.0.1:11434";
const OLLAMA_CLOUD_BASE_URL: &str = "https://ollama.com";

fn ollama_cloud_enabled(tokens: &StoredTokens) -> bool {
  tokens.ollama_enabled.unwrap_or(false)
    && tokens.ollama_cloud_enabled.unwrap_or(false)
    && tokens
      .ollama_cloud_api_key
      .as_ref()
      .is_some_and(|key| !key.trim().is_empty())
}

fn ollama_runtime_key(tokens: &StoredTokens) -> Option<String> {
  if !tokens.ollama_enabled.unwrap_or(false) {
    return None;
  }
  if ollama_cloud_enabled(tokens) {
    return tokens
      .ollama_cloud_api_key
      .as_ref()
      .map(|key| key.trim().to_string());
  }
  Some("ollama-local".to_string())
}

fn ollama_runtime_base_url(tokens: &StoredTokens) -> String {
  if ollama_cloud_enabled(tokens) {
    OLLAMA_CLOUD_BASE_URL.to_string()
  } else {
    tokens
      .ollama_base_url
      .as_deref()
      .map(str::trim)
      .filter(|url| !url.is_empty())
      .unwrap_or(OLLAMA_LOCAL_BASE_URL)
      .to_string()
  }
}

fn propagate_ollama_env(tokens: &StoredTokens) {
  let Some(key) = ollama_runtime_key(tokens) else {
    std::env::remove_var("OLLAMA_API_KEY");
    std::env::remove_var("KNAPSACK_OLLAMA_MODEL");
    std::env::remove_var("OLLAMA_HOST");
    return;
  };
  std::env::set_var("OLLAMA_API_KEY", key);
  std::env::set_var("OLLAMA_HOST", ollama_runtime_base_url(tokens));
  if let Some(model) = tokens
    .ollama_model
    .as_deref()
    .map(str::trim)
    .filter(|model| !model.is_empty())
  {
    std::env::set_var("KNAPSACK_OLLAMA_MODEL", model);
  } else {
    std::env::remove_var("KNAPSACK_OLLAMA_MODEL");
  }
}

static TOKENS_FILE_LOCK: once_cell::sync::Lazy<std::sync::Mutex<()>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(()));
static API_AUTH_TOKENS_MIGRATED: AtomicBool = AtomicBool::new(false);

fn tokens_path(app_handle: &tauri::AppHandle) -> PathBuf {
  app_clawdbot_home(app_handle).join("tokens.json")
}

/// Headless variant of `app_clawdbot_home` for processes with no Tauri
/// `AppHandle` (the `--internal-mcp-snowflake` subprocess and the session
/// watcher). Only resolves on macOS or when `OPENCLAW_STATE_DIR`/
/// `OPENCLAW_HOME` is set — matches the same resolution `app_clawdbot_home`
/// falls back to internally.
pub(crate) fn clawdbot_home_headless() -> Result<PathBuf, String> {
  default_clawdbot_home_from_env()
    .ok_or_else(|| "Unable to resolve the Knapsack clawdbot home directory headlessly".to_string())
}

/// Headless variant of `tokens_path` — see `clawdbot_home_headless`.
pub(crate) fn read_session_capability_secret_headless() -> Result<String, String> {
  let clawdbot_home = clawdbot_home_headless()?;
  let tokens_path = clawdbot_home.join("tokens.json");
  let raw = fs::read_to_string(&tokens_path)
    .map_err(|error| format!("Unable to read {}: {error}", tokens_path.display()))?;
  let tokens: StoredTokens = serde_json::from_str(&raw)
    .map_err(|error| format!("Unable to parse {}: {error}", tokens_path.display()))?;
  tokens
    .session_capability_secret
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "SESSION_CAPABILITY_SECRET is not configured".to_string())
}

fn ensure_api_auth_tokens(tokens: &mut StoredTokens) -> bool {
  let mut changed = false;
  if tokens.desktop_api_token.trim().is_empty() {
    tokens.desktop_api_token =
      uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
    changed = true;
  }
  if tokens.mobile_pairing_token.trim().is_empty() {
    tokens.mobile_pairing_token = uuid::Uuid::new_v4().simple().to_string();
    changed = true;
  }
  changed
}

/// Set restrictive file permissions (owner read/write only) on sensitive files.
/// On Unix this sets mode 0600; on other platforms this is a no-op.
fn harden_file_permissions(path: &Path) {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o600);
    let _ = std::fs::set_permissions(path, perms);
  }
  let _ = path; // suppress unused warning on non-unix
}

/// Set restrictive directory permissions (owner rwx only) on sensitive dirs.
/// On Unix this sets mode 0700; on other platforms this is a no-op.
fn harden_dir_permissions(path: &Path) {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o700);
    let _ = std::fs::set_permissions(path, perms);
  }
  let _ = path;
}

/// Recursively tighten permissions on the OpenClaw state directory subtree.
/// Directories become 0700 and regular files become 0600.  This is a
/// best-effort sweep that addresses audit findings like
/// `fs.state_dir.perms_readable` and `fs.sessions_store.perms_readable`,
/// where files such as `agents/<id>/sessions/sessions.json` were created
/// by clawdbot itself with the default umask (e.g. mode 644) and need to
/// be tightened on every startup.  Errors are silently ignored — startup
/// must never fail because of a stat/chmod error on a stale file.
fn harden_state_subtree(root: &Path) {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    fn walk(path: &Path) {
      let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return,
      };
      if meta.file_type().is_symlink() {
        return; // never follow symlinks
      }
      if meta.is_dir() {
        if meta.permissions().mode() & 0o7777 != 0o700 {
          let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        }
        let entries = match std::fs::read_dir(path) {
          Ok(e) => e,
          Err(_) => return,
        };
        for entry in entries.flatten() {
          walk(&entry.path());
        }
      } else if meta.is_file() {
        if meta.permissions().mode() & 0o7777 != 0o600 {
          let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
      }
    }
    if root.exists() {
      walk(root);
    }
  }
  let _ = root;
}

fn schedule_state_subtree_hardening(root: &Path, context: &str) {
  harden_dir_permissions(root);

  #[cfg(unix)]
  {
    if !root.exists() {
      return;
    }

    let root = root.to_path_buf();
    let should_spawn = {
      let mut roots = BACKGROUND_STATE_HARDEN_ROOTS.lock().unwrap();
      roots.insert(root.clone())
    };
    if !should_spawn {
      return;
    }

    let context = context.to_string();
    std::thread::spawn(move || {
      std::thread::sleep(std::time::Duration::from_secs(30));
      let started = std::time::Instant::now();
      harden_state_subtree(&root);
      eprintln!(
        "[clawd/service] {}: background state permission sweep completed in {}ms for {}",
        context,
        started.elapsed().as_millis(),
        root.display()
      );
      let mut roots = BACKGROUND_STATE_HARDEN_ROOTS.lock().unwrap();
      roots.remove(&root);
    });
  }

  #[cfg(not(unix))]
  {
    let _ = context;
  }
}

fn load_or_create_tokens(app_handle: &tauri::AppHandle) -> Result<StoredTokens, String> {
  let _tokens_file_guard = TOKENS_FILE_LOCK
    .lock()
    .map_err(|_| "Token storage lock is unavailable".to_string())?;
  let home = app_clawdbot_home(app_handle);
  ensure_dir(&home)?;
  harden_dir_permissions(&home);

  let path = tokens_path(app_handle);
  if path.exists() {
    // Ensure permissions are tight even on existing files
    harden_file_permissions(&path);
    let s =
      fs::read_to_string(&path).map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
    let mut t: StoredTokens =
      serde_json::from_str(&s).map_err(|e| format!("Failed parsing {}: {}", path.display(), e))?;
    // Backfill any missing/empty auth tokens.  An empty gateway_token would
    // cause OpenClaw to start with `gateway.auth.token = ""`, which the
    // security audit reports as `gateway.loopback_no_auth` /
    // `browser.control_no_auth` (the gateway treats an empty token as
    // "auth disabled").
    let mut dirty = false;
    if t.gateway_token.trim().is_empty() {
      t.gateway_token = uuid::Uuid::new_v4().to_string() + &uuid::Uuid::new_v4().to_string();
      dirty = true;
    }
    if t.browser_control_token.trim().is_empty() {
      t.browser_control_token =
        uuid::Uuid::new_v4().to_string() + &uuid::Uuid::new_v4().to_string();
      dirty = true;
    }
    let api_auth_tokens_migrated = ensure_api_auth_tokens(&mut t);
    dirty |= api_auth_tokens_migrated;
    if dirty {
      let json = serde_json::to_string_pretty(&t)
        .map_err(|e| format!("Failed serializing {}: {}", path.display(), e))?;
      fs::write(&path, json).map_err(|e| {
        format!(
          "Failed persisting regenerated tokens to {}: {}",
          path.display(),
          e
        )
      })?;
      harden_file_permissions(&path);
      eprintln!(
        "[clawd/service] Regenerated empty auth token(s) in {}",
        path.display()
      );
      if api_auth_tokens_migrated {
        API_AUTH_TOKENS_MIGRATED.store(true, Ordering::Release);
      }
    }
    std::env::set_var(
      crate::server::auth::DESKTOP_API_TOKEN_ENV,
      &t.desktop_api_token,
    );
    return Ok(t);
  }

  // Generate long-ish random-ish tokens. (We can switch to a cryptographic RNG later.)
  let gateway_token = uuid::Uuid::new_v4().to_string() + &uuid::Uuid::new_v4().to_string();
  let browser_control_token = uuid::Uuid::new_v4().to_string() + &uuid::Uuid::new_v4().to_string();
  let desktop_api_token =
    uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
  let mobile_pairing_token = uuid::Uuid::new_v4().simple().to_string();
  let t = StoredTokens {
    gateway_token,
    browser_control_token,
    desktop_api_token,
    mobile_pairing_token,
    groq_api_key: None,
    openai_api_key: None, // User must provide their own API key
    openai_model: None,   // Defaults to gpt-5.6-terra
    anthropic_api_key: None,
    anthropic_model: None, // Defaults to claude-opus-5-5
    gemini_api_key: None,
    gemini_model: None, // Defaults to gemini-3.8-flash
    groq_model: None,   // Defaults to openai/gpt-oss-120b
    xai_api_key: None,
    xai_model: None, // Defaults to grok-4.7
    openrouter_api_key: None,
    openrouter_model: None, // Defaults to qwen/qwen3.8-27b:free
    trustedrouter_api_key: None,
    trustedrouter_model: None, // Defaults to trustedrouter/auto
    active_provider: None,     // Defaults to openai
    ollama_enabled: None,
    ollama_model: None,
    ollama_base_url: None,
    ollama_cloud_enabled: None,
    ollama_cloud_api_key: None,
    force_docker_mode: None,
    extra_provider_keys: None,
    preferred_coding_agent: None,
    knapsack_email: None,
    knapsack_model: None,
    knapsack_access_token: None,
    knapsack_refresh_token: None,
    session_capability_secret: None,
  };

  fs::write(&path, serde_json::to_string_pretty(&t).unwrap_or_default())
    .map_err(|e| format!("Failed writing {}: {}", path.display(), e))?;
  harden_file_permissions(&path);
  std::env::set_var(
    crate::server::auth::DESKTOP_API_TOKEN_ENV,
    &t.desktop_api_token,
  );

  Ok(t)
}

pub(crate) fn api_auth_tokens(app_handle: &tauri::AppHandle) -> Result<(String, String), String> {
  let tokens = load_or_create_tokens(app_handle)?;
  Ok((tokens.desktop_api_token, tokens.mobile_pairing_token))
}

#[tauri::command]
pub async fn get_desktop_api_token(app_handle: tauri::AppHandle) -> Result<String, String> {
  api_auth_tokens(&app_handle).map(|tokens| tokens.0)
}

#[tauri::command]
pub async fn get_mobile_pairing_token(app_handle: tauri::AppHandle) -> Result<String, String> {
  api_auth_tokens(&app_handle).map(|tokens| tokens.1)
}

/// Load saved LLM API keys from tokens.json and set them as environment
/// variables so they are available to the actix server (llm_complete, transcribe, etc.)
/// from the moment the process starts — not just after clawdbot service enable.
pub(crate) fn groq_privacy_fingerprint(app_handle: &tauri::AppHandle) -> Result<String, String> {
  let tokens = load_or_create_tokens(app_handle)?;
  let key = tokens.groq_api_key.filter(|key| !key.trim().is_empty()).ok_or("Connect Groq in AI Provider settings first")?;
  Ok(crate::privacy_mode::routes::credential_fingerprint(&key))
}

/// Configured routes, checked against the current owner policy and credential.
/// The renderer never needs API keys to select a qualified provider.
#[tauri::command]
pub fn privacy_provider_candidates(app_handle: tauri::AppHandle) -> Result<Vec<serde_json::Value>, String> {
  if crate::qa_launch::is_synthetic_build() { return Ok(vec![]); }
  let tokens = load_or_create_tokens(&app_handle)?;
  if tokens.active_provider.as_deref() == Some("openai")
    && tokens
      .openai_model
      .as_deref()
      .is_some_and(is_unsupported_desktop_openai_model)
  {
    return Err(
      "Your saved GPT-6.1 selection requires action. Choose a supported OpenAI model before changing privacy routes."
        .to_string(),
    );
  }
  let private = crate::privacy_mode::is_enabled();
  let routes = [
    ("knapsack", has_knapsack_runtime_auth(&tokens), tokens.knapsack_model.as_deref().unwrap_or("auto"), "https://api.knapsack.ai", ""),
    ("trustedrouter", has_nonempty(tokens.trustedrouter_api_key.as_ref()), if private { "trustedrouter/zdr" } else { tokens.trustedrouter_model.as_deref().unwrap_or("trustedrouter/auto") }, "https://api.trustedrouter.com/v1", tokens.trustedrouter_api_key.as_deref().unwrap_or("")),
    ("groq", has_nonempty(tokens.groq_api_key.as_ref()), if private { "openai/gpt-oss-120b" } else { tokens.groq_model.as_deref().unwrap_or("openai/gpt-oss-120b") }, "https://api.groq.com/openai/v1", tokens.groq_api_key.as_deref().unwrap_or("")),
    ("ollama", tokens.ollama_enabled.unwrap_or(false) && !ollama_cloud_enabled(&tokens), tokens.ollama_model.as_deref().unwrap_or(""), tokens.ollama_base_url.as_deref().unwrap_or(OLLAMA_LOCAL_BASE_URL), ""),
    ("openai", has_nonempty(tokens.openai_api_key.as_ref()) && !tokens.openai_model.as_deref().is_some_and(is_unsupported_desktop_openai_model), tokens.openai_model.as_deref().unwrap_or("gpt-4o"), "https://api.openai.com/v1", tokens.openai_api_key.as_deref().unwrap_or("")),
    ("anthropic", has_nonempty(tokens.anthropic_api_key.as_ref()), tokens.anthropic_model.as_deref().unwrap_or("claude-sonnet-4-20250514"), "https://api.anthropic.com/v1", tokens.anthropic_api_key.as_deref().unwrap_or("")),
    ("gemini", has_nonempty(tokens.gemini_api_key.as_ref()), tokens.gemini_model.as_deref().unwrap_or("gemini-2.5-flash"), "https://generativelanguage.googleapis.com", tokens.gemini_api_key.as_deref().unwrap_or("")),
    ("openrouter", has_nonempty(tokens.openrouter_api_key.as_ref()), tokens.openrouter_model.as_deref().unwrap_or("openrouter/auto"), "https://openrouter.ai/api/v1", tokens.openrouter_api_key.as_deref().unwrap_or("")),
    ("xai", has_nonempty(tokens.xai_api_key.as_ref()), tokens.xai_model.as_deref().unwrap_or("grok-3-mini"), "https://api.x.ai/v1", tokens.xai_api_key.as_deref().unwrap_or("")),
  ];
  let mut candidates: Vec<_> = routes.into_iter().filter_map(|(provider, configured, model, endpoint, key)| {
    if !configured || model.is_empty() { return None; }
    crate::privacy_mode::enforce_route(provider, model, endpoint, key).ok().map(|model| serde_json::json!({"provider": provider, "model": model}))
  }).collect();
  candidates.sort_by_key(|candidate| candidate["provider"].as_str() != tokens.active_provider.as_deref());
  Ok(candidates)
}

pub fn propagate_llm_keys_to_env(app_handle: &tauri::AppHandle) {
  if crate::qa_launch::is_synthetic_build() { return; }
  let mut tokens = match load_or_create_tokens(app_handle) {
    Ok(t) => t,
    Err(e) => {
      eprintln!(
        "[clawd/service] Could not load tokens for early key propagation: {}",
        e
      );
      return;
    }
  };
  if crate::privacy_mode::is_local_only() {
    crate::privacy_mode::apply_local_inference_env();
    return;
  }
  if let Err(e) = sync_portable_api_key_auth_profiles(app_handle, &tokens) {
    eprintln!(
      "[clawd/service] Could not sync portable auth profiles from tokens.json: {}",
      e
    );
  }
  if let Some(k) = &tokens.groq_api_key {
    let k = k.trim();
    if !k.is_empty() {
      std::env::set_var("GROQ_API_KEY", k);
    }
  }
  if let Some(k) = &tokens.xai_api_key {
    let k = k.trim();
    if !k.is_empty() {
      std::env::set_var("XAI_API_KEY", k);
    }
  }
  if let Some(k) = &tokens.openai_api_key {
    let k = k.trim();
    if !k.is_empty() {
      std::env::set_var("OPENAI_API_KEY", k);
    }
  }
  if let Some(k) = &tokens.anthropic_api_key {
    let k = k.trim();
    if !k.is_empty() {
      std::env::set_var("ANTHROPIC_API_KEY", k);
    }
  }
  if let Some(k) = &tokens.gemini_api_key {
    let k = k.trim();
    if !k.is_empty() {
      std::env::set_var("GEMINI_API_KEY", k);
      std::env::set_var("GOOGLE_API_KEY", k);
    }
  }
  // Propagate the active provider and model so the multi-provider
  // completion (meeting notes) can pick the right one.
  if let Some(p) = &tokens.active_provider {
    let p = p.trim();
    if !p.is_empty() {
      std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", p);
    }
  }
  if let Some(a) = &tokens.preferred_coding_agent {
    let a = a.trim();
    if !a.is_empty() {
      std::env::set_var("KNAPSACK_CODING_AGENT", a);
    }
  }
  if let Some(m) = &tokens.openai_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_OPENAI_MODEL", m);
    }
  }
  if let Some(m) = &tokens.anthropic_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_ANTHROPIC_MODEL", m);
    }
  }
  if let Some(m) = &tokens.gemini_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_GEMINI_MODEL", m);
    }
  }
  if let Some(m) = &tokens.groq_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_GROQ_MODEL", m);
    }
  }
  if let Some(m) = &tokens.xai_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_XAI_MODEL", m);
    }
  }
  if let Some(k) = tokens.openrouter_api_key.clone() {
    let k_trimmed = k.trim().to_string();
    if !k_trimmed.is_empty() {
      if validate_api_key_format(&k_trimmed).is_ok() {
        std::env::set_var("OPENROUTER_API_KEY", &k_trimmed);
      } else {
        eprintln!("[clawd/service] WARNING: stored OPENROUTER_API_KEY looks malformed (len={}), clearing from storage. Please re-enter your key in Settings.", k_trimmed.len());
        tokens.openrouter_api_key = None;
        let _ = save_tokens(app_handle, &tokens);
      }
    }
  }
  if let Some(m) = &tokens.openrouter_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_OPENROUTER_MODEL", m);
    }
  }
  if let Some(k) = tokens.trustedrouter_api_key.clone() {
    let k_trimmed = k.trim().to_string();
    if !k_trimmed.is_empty() {
      if validate_api_key_format(&k_trimmed).is_ok() {
        std::env::set_var("TRUSTEDROUTER_API_KEY", &k_trimmed);
      } else {
        eprintln!("[clawd/service] WARNING: stored TRUSTEDROUTER_API_KEY looks malformed (len={}), clearing from storage. Please re-enter your key in Settings.", k_trimmed.len());
        tokens.trustedrouter_api_key = None;
        let _ = save_tokens(app_handle, &tokens);
      }
    }
  }
  if let Some(m) = &tokens.trustedrouter_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_TRUSTEDROUTER_MODEL", m);
    }
  }
  // Propagate local or Cloud Ollama settings so OpenClaw subprocess picks them up.
  propagate_ollama_env(&tokens);
  // Propagate extra provider keys (MiniMax, ZAI/GLM, HuggingFace, etc.)
  if let Some(extra) = &tokens.extra_provider_keys {
    for (env_var, key) in extra {
      let key = key.trim();
      if !key.is_empty() && is_allowed_extra_env_var(env_var) {
        std::env::set_var(env_var, key);
      }
    }
  }
  // Propagate Knapsack cloud inference settings (active when user chose Knapsack as provider)
  if let Some(e) = &tokens.knapsack_email {
    let e = e.trim();
    if !e.is_empty() {
      std::env::set_var("KNAPSACK_USER_EMAIL", e);
    }
  }
  if let Some(token) = &tokens.knapsack_access_token {
    let token = token.trim();
    if !token.is_empty() {
      std::env::set_var("KNAPSACK_ACCESS_TOKEN", token);
    }
  }
  if let Some(token) = &tokens.knapsack_refresh_token {
    let token = token.trim();
    if !token.is_empty() {
      std::env::set_var("KNAPSACK_REFRESH_TOKEN", token);
    }
  }
  if let Some(m) = &tokens.knapsack_model {
    let m = m.trim();
    if !m.is_empty() {
      std::env::set_var("KNAPSACK_KNAPSACK_MODEL", m);
    }
  }

  // Propagate gateway token so that in-process gateway RPC callers
  // (browser_request, channel methods, etc.) can resolve the token
  // via `resolve_token(None)` without needing an explicit parameter.
  let gw_token = &tokens.gateway_token;
  if !gw_token.trim().is_empty() {
    std::env::set_var("OPENCLAW_GATEWAY_TOKEN", gw_token.trim());
  }

  // Set OPENCLAW_HOME so gateway_client can find the config file for
  // token sync and browser config patching (especially important on
  // Windows where HOME is not set).
  let home = app_clawdbot_home(app_handle);
  let home_str = home.to_string_lossy().to_string();
  std::env::set_var("OPENCLAW_HOME", &home_str);
  std::env::set_var("OPENCLAW_STATE_DIR", &home_str);
}

/// Allowlist of environment variable names that extra_provider_keys may set.
/// Prevents arbitrary env injection from a tampered tokens.json.
fn is_allowed_extra_env_var(name: &str) -> bool {
  matches!(
    name,
    "MINIMAX_API_KEY" | "ZAI_API_KEY" | "Z_AI_API_KEY" | "HF_TOKEN" | "HUGGINGFACE_HUB_TOKEN"
  )
}

fn sync_portable_api_key_auth_profiles(
  app_handle: &tauri::AppHandle,
  tokens: &StoredTokens,
) -> Result<(), String> {
  if crate::qa_launch::is_synthetic_build() { return Err(crate::qa_api::ISOLATED_MESSAGE.to_string()); }
  let agent_dir = app_clawdbot_home(app_handle)
    .join("agents")
    .join("main")
    .join("agent");
  ensure_dir(&agent_dir)?;
  harden_dir_permissions(&agent_dir);
  let auth_path = agent_dir.join("auth-profiles.json");

  let mut root = match fs::read_to_string(&auth_path) {
    Ok(content) => serde_json::from_str::<serde_json::Value>(&content).unwrap_or_else(|_| {
      serde_json::json!({
        "profiles": {}
      })
    }),
    Err(_) => serde_json::json!({
      "profiles": {}
    }),
  };

  if !root.is_object() {
    root = serde_json::json!({
      "profiles": {}
    });
  }

  let root_obj = root.as_object_mut().expect("root just forced to object");
  if !root_obj
    .get("profiles")
    .map(|value| value.is_object())
    .unwrap_or(false)
  {
    root_obj.insert("profiles".to_string(), serde_json::json!({}));
  }

  let profiles = root_obj
    .get_mut("profiles")
    .and_then(|value| value.as_object_mut())
    .expect("profiles just forced to object");

  let mut changed = false;
  let mut removed_profile_ids = Vec::new();
  let mut removed_provider_ids = Vec::new();

  let managed_profiles = [
    (
      "openai",
      "openai:default",
      vec!["openai:default"],
      tokens.openai_api_key.as_deref(),
    ),
    (
      "anthropic",
      "anthropic:default",
      vec!["anthropic:default"],
      tokens.anthropic_api_key.as_deref(),
    ),
    (
      "google",
      "google:default",
      vec!["google:default", "gemini:default"],
      tokens.gemini_api_key.as_deref(),
    ),
    (
      "groq",
      "groq:default",
      vec!["groq:default"],
      tokens.groq_api_key.as_deref(),
    ),
    (
      "xai",
      "xai:default",
      vec!["xai:default"],
      tokens.xai_api_key.as_deref(),
    ),
    (
      "openrouter",
      "openrouter:default",
      vec!["openrouter:default"],
      tokens.openrouter_api_key.as_deref(),
    ),
  ];

  for (provider, canonical_id, managed_ids, maybe_key) in managed_profiles {
    let normalized_key = maybe_key
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .map(str::to_string);

    match normalized_key {
      Some(key) => {
        let desired = serde_json::json!({
          "type": "api_key",
          "provider": provider,
          "key": key,
        });
        if profiles.get(canonical_id) != Some(&desired) {
          profiles.insert(canonical_id.to_string(), desired);
          changed = true;
        }
        for managed_id in managed_ids {
          if managed_id != canonical_id && profiles.remove(managed_id).is_some() {
            removed_profile_ids.push(managed_id.to_string());
            changed = true;
          }
        }
      }
      None => {
        for managed_id in managed_ids {
          if profiles.remove(managed_id).is_some() {
            removed_profile_ids.push(managed_id.to_string());
            changed = true;
          }
        }
        removed_provider_ids.push(provider.to_string());
      }
    }
  }

  if !removed_profile_ids.is_empty() {
    if let Some(usage_stats) = root_obj
      .get_mut("usageStats")
      .and_then(|value| value.as_object_mut())
    {
      for profile_id in &removed_profile_ids {
        if usage_stats.remove(profile_id).is_some() {
          changed = true;
        }
      }
      if usage_stats.is_empty() {
        root_obj.remove("usageStats");
        changed = true;
      }
    }

    if let Some(last_good) = root_obj
      .get_mut("lastGood")
      .and_then(|value| value.as_object_mut())
    {
      for provider_id in &removed_provider_ids {
        if last_good.remove(provider_id).is_some() {
          changed = true;
        }
      }
      if last_good.is_empty() {
        root_obj.remove("lastGood");
        changed = true;
      }
    }

    if let Some(order) = root_obj
      .get_mut("order")
      .and_then(|value| value.as_object_mut())
    {
      for provider_id in &removed_provider_ids {
        if order.remove(provider_id).is_some() {
          changed = true;
        }
      }
      if order.is_empty() {
        root_obj.remove("order");
        changed = true;
      }
    }
  }

  if changed {
    fs::write(
      &auth_path,
      serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("Failed writing {}: {}", auth_path.display(), e))?;
    harden_file_permissions(&auth_path);
  }

  Ok(())
}

fn sync_portable_api_key_auth_config(
  app_handle: &tauri::AppHandle,
  tokens: &StoredTokens,
) -> Result<(), String> {
  if crate::qa_launch::is_synthetic_build() { return Err(crate::qa_api::ISOLATED_MESSAGE.to_string()); }
  let config_path = app_clawdbot_home(app_handle).join("openclaw.json");
  if !config_path.exists() {
    return Ok(());
  }

  let mut root = match fs::read_to_string(&config_path) {
    Ok(content) => serde_json::from_str::<serde_json::Value>(&content)
      .map_err(|e| format!("Failed parsing {}: {}", config_path.display(), e))?,
    Err(e) => return Err(format!("Failed reading {}: {}", config_path.display(), e)),
  };

  if !root.is_object() {
    root = serde_json::json!({});
  }

  let root_obj = root.as_object_mut().expect("root just forced to object");
  if !root_obj
    .get("auth")
    .map(|value| value.is_object())
    .unwrap_or(false)
  {
    root_obj.insert("auth".to_string(), serde_json::json!({}));
  }

  let auth = root_obj
    .get_mut("auth")
    .and_then(|value| value.as_object_mut())
    .expect("auth just forced to object");

  let mut profiles = auth
    .get("profiles")
    .and_then(|value| value.as_object())
    .cloned()
    .unwrap_or_default();
  let mut order = auth
    .get("order")
    .and_then(|value| value.as_object())
    .cloned()
    .unwrap_or_default();

  let mut changed = false;

  let managed_profiles = [
    (
      "openai",
      "openai:default",
      vec!["openai:default"],
      tokens.openai_api_key.as_deref(),
    ),
    (
      "anthropic",
      "anthropic:default",
      vec!["anthropic:default"],
      tokens.anthropic_api_key.as_deref(),
    ),
    (
      "google",
      "google:default",
      vec!["google:default", "gemini:default"],
      tokens.gemini_api_key.as_deref(),
    ),
    (
      "groq",
      "groq:default",
      vec!["groq:default"],
      tokens.groq_api_key.as_deref(),
    ),
    (
      "xai",
      "xai:default",
      vec!["xai:default"],
      tokens.xai_api_key.as_deref(),
    ),
    (
      "openrouter",
      "openrouter:default",
      vec!["openrouter:default"],
      tokens.openrouter_api_key.as_deref(),
    ),
  ];

  for (provider, canonical_id, managed_ids, maybe_key) in managed_profiles {
    let has_key = maybe_key
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .is_some();

    if has_key {
      let desired = serde_json::json!({
        "provider": provider,
        "mode": "api_key",
      });
      if profiles.get(canonical_id) != Some(&desired) {
        profiles.insert(canonical_id.to_string(), desired);
        changed = true;
      }
      for managed_id in &managed_ids {
        if *managed_id != canonical_id && profiles.remove(*managed_id).is_some() {
          changed = true;
        }
      }
    } else {
      for managed_id in &managed_ids {
        if profiles.remove(*managed_id).is_some() {
          changed = true;
        }
      }
    }

    let next_order = order
      .get(provider)
      .and_then(|value| value.as_array())
      .map(|items| {
        items
          .iter()
          .filter_map(|value| value.as_str().map(|text| text.to_string()))
          .collect::<Vec<_>>()
      })
      .unwrap_or_default()
      .into_iter()
      .filter(|profile_id| {
        !managed_ids
          .iter()
          .any(|managed_id| managed_id == &profile_id.as_str())
      })
      .collect::<Vec<_>>();

    if has_key {
      let mut reordered = vec![canonical_id.to_string()];
      reordered.extend(next_order);
      let desired = serde_json::Value::Array(
        reordered
          .iter()
          .map(|profile_id| serde_json::Value::String(profile_id.clone()))
          .collect(),
      );
      if order.get(provider) != Some(&desired) {
        order.insert(provider.to_string(), desired);
        changed = true;
      }
    } else if next_order.is_empty() {
      if order.remove(provider).is_some() {
        changed = true;
      }
    } else {
      let desired = serde_json::Value::Array(
        next_order
          .iter()
          .map(|profile_id| serde_json::Value::String(profile_id.clone()))
          .collect(),
      );
      if order.get(provider) != Some(&desired) {
        order.insert(provider.to_string(), desired);
        changed = true;
      }
    }
  }

  if changed {
    auth.insert(
      "profiles".to_string(),
      serde_json::Value::Object(profiles.clone()),
    );
    if order.is_empty() {
      auth.remove("order");
    } else {
      auth.insert(
        "order".to_string(),
        serde_json::Value::Object(order.clone()),
      );
    }
    fs::write(
      &config_path,
      serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("Failed writing {}: {}", config_path.display(), e))?;
    harden_file_permissions(&config_path);
  }

  Ok(())
}

fn save_tokens(app_handle: &tauri::AppHandle, tokens: &StoredTokens) -> Result<(), String> {
  if crate::qa_launch::is_synthetic_build() { return Err(crate::qa_api::ISOLATED_MESSAGE.to_string()); }
  let home = app_clawdbot_home(app_handle);
  ensure_dir(&home)?;
  harden_dir_permissions(&home);
  let path = tokens_path(app_handle);
  fs::write(
    &path,
    serde_json::to_string_pretty(tokens).unwrap_or_default(),
  )
  .map_err(|e| format!("Failed writing {}: {}", path.display(), e))?;
  harden_file_permissions(&path);
  sync_portable_api_key_auth_profiles(app_handle, tokens)?;
  sync_portable_api_key_auth_config(app_handle, tokens)?;
  Ok(())
}

fn normalize_provider_model(provider: &str, model: &str) -> String {
  let model = model.trim();
  if model.is_empty() {
    return String::new();
  }
  if let Some((prefix, bare)) = model.split_once('/') {
    let canonical_provider = match provider {
      "gemini" => "google",
      "google" => "google",
      p => p,
    };
    let prefix = prefix.trim().to_lowercase();
    if prefix == canonical_provider {
      let bare = bare.trim();
      if provider == "openrouter" && bare.eq_ignore_ascii_case("free") {
        return "qwen/qwen3.8-27b:free".to_string();
      }
      return bare.to_string();
    }
  }
  if provider == "openrouter" && model.eq_ignore_ascii_case("free") {
    return "qwen/qwen3.8-27b:free".to_string();
  }
  model.to_string()
}

pub(crate) fn is_unsupported_desktop_openai_model(model: &str) -> bool {
  let bare = model
    .trim()
    .strip_prefix("openai/")
    .unwrap_or(model.trim());
  bare.eq_ignore_ascii_case("gpt-6.1") || bare.eq_ignore_ascii_case("gpt-6.1-sol")
}

#[cfg(test)]
mod provider_model_normalization_tests {
  use super::normalize_provider_model;

  #[test]
  fn unsupported_persisted_openai_models_are_preserved_and_marked() {
    for model in [
      "gpt-6.1",
      "gpt-6.1-sol",
      "openai/gpt-6.1",
      "openai/gpt-6.1-sol",
    ] {
      assert!(super::is_unsupported_desktop_openai_model(model));
      assert_eq!(
        normalize_provider_model("openai", model),
        model.trim_start_matches("openai/")
      );
    }
    assert_eq!(
      normalize_provider_model("openai", "gpt-6-astra"),
      "gpt-6-astra"
    );
    assert!(!super::is_unsupported_desktop_openai_model("gpt-6-astra"));
  }
}

async fn wait_for_gateway_and_channels_ready(
  token: &str,
  gateway_wait_ms: u64,
  channel_wait_ms: u64,
) -> (bool, bool) {
  let gateway_ready =
    crate::clawd::gateway_supervisor::wait_for_gateway_ready(token, gateway_wait_ms).await;
  if !gateway_ready {
    return (false, false);
  }

  if channel_wait_ms == 0 {
    return (true, false);
  }

  let start = std::time::Instant::now();
  while start.elapsed().as_millis() < channel_wait_ms as u128 {
    let response = tokio::time::timeout(
      std::time::Duration::from_millis(900),
      crate::clawd::gateway_ws::call_channel_method(
        "channels.status",
        Some(serde_json::json!({
          "probe": false,
          "timeoutMs": 600
        })),
        Some(token),
      ),
    )
    .await;

    match response {
      Ok(Ok(_)) => return (true, true),
      Ok(Err(msg)) => {
        eprintln!(
          "[clawd/service] channels.status returned error while waiting for readiness: {}",
          msg
        );
      }
      Err(_) => {
        eprintln!("[clawd/service] channels.status timed out while waiting for readiness");
      }
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
  }

  (true, false)
}

async fn gateway_ready_with_fallback(
  token: &str,
  gateway_wait_ms: u64,
  channel_wait_ms: u64,
) -> (bool, bool, bool) {
  let (gateway_ready, channel_ready) =
    wait_for_gateway_and_channels_ready(token, gateway_wait_ms, channel_wait_ms).await;
  if gateway_ready {
    return (true, channel_ready, false);
  }

  let fallback_ready = gateway_reachable_or_ready(GATEWAY_LOCAL_HEALTH_TIMEOUT).await
    || crate::clawd::gateway_client::is_gateway_port_open().await
    || crate::clawd::gateway_supervisor::is_gateway_healthy(token).await;

  if fallback_ready {
    eprintln!(
      "[clawd/service] gateway missed readiness deadline but direct probe shows it is reachable; treating provider change as successful warmup"
    );
    return (true, false, true);
  }

  (false, false, false)
}

/// Get the configured OpenAI model (defaults to GPT-5.6 Terra if not set)
pub fn get_openai_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.openai_model)
    .map(|model| normalize_provider_model("openai", &model))
    .filter(|model| !model.trim().is_empty())
    .unwrap_or_else(|| "gpt-5.6-terra".to_string())
}

/// Get the configured Anthropic model (defaults to Claude Opus 5.5 if not set)
pub fn get_anthropic_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.anthropic_model)
    .unwrap_or_else(|| "claude-opus-5-5".to_string())
}

/// Get the configured Gemini model (defaults to Gemini 3.8 Flash if not set)
pub fn get_gemini_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.gemini_model)
    .unwrap_or_else(|| "gemini-3.8-flash".to_string())
}

/// Get the configured Groq model (defaults to GPT-OSS 120B if not set)
pub fn get_groq_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.groq_model)
    .unwrap_or_else(|| "openai/gpt-oss-120b".to_string())
}

/// Get the configured xAI/Grok model (defaults to Grok 4.7 if not set)
pub fn get_xai_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.xai_model)
    .unwrap_or_else(|| "grok-4.7".to_string())
}

/// Get the configured OpenRouter model (defaults to Qwen 3.8 27B Free if not set)
pub fn get_openrouter_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.openrouter_model)
    .unwrap_or_else(|| "qwen/qwen3.8-27b:free".to_string())
}

/// Get the configured TrustedRouter model (defaults to trustedrouter/auto if not set)
pub fn get_trustedrouter_model(app_handle: &tauri::AppHandle) -> String {
  load_or_create_tokens(app_handle)
    .ok()
    .and_then(|t| t.trustedrouter_model)
    .unwrap_or_else(|| "trustedrouter/auto".to_string())
}

pub(crate) fn resource_path(app_handle: &tauri::AppHandle, rel: &str) -> PathBuf {
  // NOTE: resolve_resource returns an absolute path inside the .app bundle.
  app_handle
    .path_resolver()
    .resolve_resource(rel)
    .unwrap_or_else(|| PathBuf::from(rel))
}

fn generate_plist(program_args: &[String], env: &[(String, String)]) -> String {
  let mut env_xml = String::new();
  for (k, v) in env {
    env_xml.push_str(&format!(
      "    <key>{}</key>\n    <string>{}</string>\n",
      xml_escape(k),
      xml_escape(v)
    ));
  }

  let mut args_xml = String::new();
  for a in program_args {
    args_xml.push_str(&format!("    <string>{}</string>\n", xml_escape(a)));
  }

  format!(
    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>

  <key>RunAtLoad</key>
  <true/>

  <key>KeepAlive</key>
  <true/>

  <key>ProgramArguments</key>
  <array>
{args_xml}  </array>

  <key>EnvironmentVariables</key>
  <dict>
{env_xml}  </dict>

  <key>StandardOutPath</key>
  <string>{stdout}</string>
  <key>StandardErrorPath</key>
  <string>{stderr}</string>
</dict>
</plist>
"#,
    label = LAUNCH_AGENT_LABEL,
    args_xml = args_xml,
    env_xml = env_xml,
    stdout = gateway_stdout_log().to_string_lossy(),
    stderr = gateway_stderr_log().to_string_lossy()
  )
}

fn xml_escape(s: &str) -> String {
  s.replace('&', "&amp;")
    .replace('<', "&lt;")
    .replace('>', "&gt;")
    .replace('"', "&quot;")
    .replace('\'', "&apos;")
}

#[derive(Debug, Serialize)]
pub struct ServiceStatusResponse {
  pub success: bool,
  pub installed: bool,
  pub running: bool,
  pub label: String,
  pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ServiceHealthResponse {
  pub success: bool,
  pub gateway_ok: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub gateway_listening: Option<bool>,
  pub browser_ok: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub channels_ok: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub startup_elapsed_ms: Option<u64>,
  pub message: String,
  /// Structured crash classification for Amplitude/Sentry.
  /// Values: "mdns_crash", "port_conflict", "crash_loop", "gatekeeper_blocked",
  ///         "first_install", "service_not_loaded", "version_mismatch", "unknown"
  #[serde(skip_serializing_if = "Option::is_none")]
  pub diagnostic_type: Option<String>,
}

/// Tracks whether auto_enable_if_needed has started, so the health endpoint
/// can show a friendlier "first-time setup in progress" message instead of
/// "plist not found — service is registering" while auto-enable is running.
static AUTO_ENABLE_STARTED: AtomicBool = AtomicBool::new(false);

/// Parse the last N lines of the gateway stderr log and return a structured
/// crash classification for Sentry/Amplitude tagging.
fn is_openclaw_npm_cache_enoent(lower: &str) -> bool {
  lower.contains("enoent") && (lower.contains("openclaw-npm-cache") || lower.contains("_cacache"))
}

fn is_plugin_runtime_deps_corruption(lower: &str) -> bool {
  // `npm warn tar TAR_ENTRY_ERROR ENOENT` lines are non-fatal npm extraction
  // warnings that appear during a healthy install of packages with deep nesting
  // (e.g. @buape/carbon → discord-api-types). If those warnings are the only
  // ENOENT signal in the log — i.e. no actual module-resolution failures — we
  // must not classify as corruption. Doing so triggers an infinite loop:
  // self-heal wipes the deps dir → gateway restarts → npm warns again → repeat.
  let only_tar_enoent = lower.contains("tar_entry_error")
    && !lower.contains("cannot find module")
    && !lower.contains("err_module_not_found")
    && !lower.contains("cannot find package");
  if only_tar_enoent {
    return false;
  }

  let mentions_staged_plugin = lower.contains("plugin-runtime-deps")
    && (lower.contains("dist/extensions/")
      || lower.contains("dist/extensions/slack")
      || lower.contains("dist/extensions/telegram")
      || lower.contains("@slack/")
      || lower.contains("/slack/")
      || lower.contains("/telegram/"));

  // ESM `import 'openclaw'` inside a staging dir that is missing node_modules/openclaw -> ..
  let missing_openclaw_pkg = lower.contains("cannot find package")
    && lower.contains("openclaw")
    && lower.contains("plugin-runtime-deps");

  (lower.contains("enoent") && (mentions_staged_plugin || lower.contains("plugin-runtime-deps")))
    || (lower.contains("cannot find module") && mentions_staged_plugin)
    || (lower.contains("cannot find package") && lower.contains("plugin-runtime-deps"))
    || missing_openclaw_pkg
}

fn classify_gateway_crash(log_tail: &str) -> &'static str {
  let lower = log_tail.to_lowercase();
  if is_plugin_runtime_deps_corruption(&lower) {
    "plugin_install_fail"
  } else if lower.contains("cannot find module")
    && (lower.contains("plugin-sdk")
      || lower.contains("channel-config")
      || lower.contains("root-alias"))
  {
    // Stale plugin-runtime-deps with wrong internal structure — version prefix
    // matched so the normal cleanup skipped it, but the content is incompatible.
    "module_resolution_fail"
  } else if lower.contains("assertionerror")
    && (lower.contains("ipv4") || lower.contains("mdns") || lower.contains("address changed"))
  {
    "mdns_crash"
  } else if lower.contains("eaddrinuse") || lower.contains("address already in use") {
    "port_conflict"
  } else if lower.contains("node: no such file")
    || lower.contains("env: node")
    || lower.contains("node.js not found")
    || lower.contains("failed to run node")
    || (lower.contains("permission denied") && lower.contains("/node"))
  {
    "node_unavailable"
  } else if lower.contains("cannot find module")
    || lower.contains("err_module_not_found")
    || lower.contains("module_not_found")
    || lower.contains("node_modules")
  {
    "node_modules_missing"
  } else if lower.contains("assertionerror") || lower.contains("[err_assertion]") {
    "crash_loop"
  } else if lower.contains("gatekeeper")
    || lower.contains("sigkill")
    || lower.contains("exit code = 9")
  {
    "gatekeeper_blocked"
  } else if lower.contains("missing-meta-before-write") || lower.contains("config write anomaly") {
    "config_anomaly"
  } else if lower.contains("enotempty")
    || is_openclaw_npm_cache_enoent(&lower)
    || is_plugin_runtime_deps_corruption(&lower)
    || lower.contains("stage bundled runtime deps")
    || (lower.contains("plugin")
      && (lower.contains("npm install failed") || lower.contains("failed to install")))
  {
    "plugin_install_fail"
  } else {
    "unknown"
  }
}

fn sanitize_known_gateway_configs(
  app_handle: &tauri::AppHandle,
  bundle_version: Option<&str>,
  manage_global_cli_state: bool,
) {
  let app_home = app_clawdbot_home(app_handle);
  let mut candidates = vec![
    app_home.join("openclaw.json"),
    app_home.join(".openclaw").join("openclaw.json"),
    app_home.join("clawdbot.json"),
  ];

  if manage_global_cli_state {
    if let Some(home) = dirs::home_dir() {
      candidates.push(home.join(".openclaw").join("openclaw.json"));
      candidates.push(home.join(".clawdbot").join("clawdbot.json"));
    }
  }

  for path in candidates {
    if path.exists() {
      sanitize_config_file(&path, bundle_version, path.starts_with(&app_home));
    }
  }
}

fn remove_stale_gateway_lock_files() {
  #[cfg(target_os = "windows")]
  let lock_dir = std::env::temp_dir().join("openclaw");

  #[cfg(not(target_os = "windows"))]
  let lock_dir = {
    let uid = unsafe { libc::getuid() };
    std::path::PathBuf::from(format!("/tmp/openclaw-{}", uid))
  };

  if !lock_dir.is_dir() {
    return;
  }

  if let Ok(entries) = fs::read_dir(&lock_dir) {
    for entry in entries.flatten() {
      let name = entry.file_name();
      let name_str = name.to_string_lossy();
      if name_str.starts_with("gateway.") && name_str.ends_with(".lock") {
        match fs::remove_file(entry.path()) {
          Ok(_) => eprintln!(
            "[clawd/service] self-heal: removed stale gateway lock {}",
            entry.path().display()
          ),
          Err(e) => eprintln!(
            "[clawd/service] self-heal: warning: failed to remove stale gateway lock {}: {}",
            entry.path().display(),
            e
          ),
        }
      }
    }
  }
}

fn run_openclaw_doctor_fix(setup: &ServiceSetup, context: &str) -> bool {
  if setup.program_args.len() < 2 {
    eprintln!(
      "[clawd/service] {}: cannot run openclaw doctor --fix; missing program args",
      context
    );
    return false;
  }

  let mut cmd = std::process::Command::new(&setup.program_args[0]);
  cmd
    .arg(&setup.program_args[1])
    .args(["doctor", "--fix"])
    .envs(setup.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
    .current_dir(&setup.working_dir)
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());

  #[cfg(target_os = "windows")]
  {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    cmd.creation_flags(CREATE_NO_WINDOW);
  }

  let mut child = match cmd.spawn() {
    Ok(child) => child,
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: failed to run openclaw doctor --fix: {}",
        context, e
      );
      return false;
    }
  };

  let started = std::time::Instant::now();
  let timeout = std::time::Duration::from_secs(25);
  loop {
    match child.try_wait() {
      Ok(Some(_)) => break,
      Ok(None) if started.elapsed() < timeout => {
        std::thread::sleep(std::time::Duration::from_millis(200));
      }
      Ok(None) => {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!(
          "[clawd/service] {}: openclaw doctor --fix timed out after {:?}",
          context, timeout
        );
        return false;
      }
      Err(e) => {
        eprintln!(
          "[clawd/service] {}: openclaw doctor --fix wait failed: {}",
          context, e
        );
        return false;
      }
    }
  }

  match child.wait_with_output() {
    Ok(out) if out.status.success() => {
      eprintln!(
        "[clawd/service] {}: openclaw doctor --fix completed successfully",
        context
      );
      true
    }
    Ok(out) => {
      let stderr = String::from_utf8_lossy(&out.stderr);
      let stdout = String::from_utf8_lossy(&out.stdout);
      eprintln!(
        "[clawd/service] {}: openclaw doctor --fix exited with {}: {}{}",
        context,
        out.status,
        stderr.chars().take(700).collect::<String>(),
        if stderr.trim().is_empty() {
          stdout.chars().take(300).collect::<String>()
        } else {
          String::new()
        }
      );
      false
    }
    Err(e) => {
      eprintln!(
        "[clawd/service] {}: openclaw doctor --fix output failed: {}",
        context, e
      );
      false
    }
  }
}

#[cfg(target_os = "macos")]
fn bootout_gateway_launch_agent(label: &str) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] refusing to boot out gateway in local-only QA");
    return;
  }

  let uid = unsafe { libc::getuid() };
  let service = format!("gui/{}/{}", uid, label);
  match std::process::Command::new("launchctl")
    .args(["bootout", &service])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
  {
    Ok(status) if status.success() => {
      eprintln!("[clawd/service] self-heal: booted out {}", service);
    }
    Ok(_) | Err(_) => {
      // Best effort: the service may already be unloaded or launchd may only
      // accept the plist-form bootout on this macOS version.
    }
  }
}

async fn run_gateway_self_heal_cycle(
  app_handle: tauri::AppHandle,
  token: String,
  log_snapshot_lower: String,
) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] gateway recovery cycle disabled in local-only QA");
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
    return;
  }

  let crash_class = classify_gateway_crash(&log_snapshot_lower).to_string();
  eprintln!(
    "[clawd/service] self-heal: starting recovery cycle (class={})",
    crash_class
  );

  if gateway_reachable_or_ready(GATEWAY_LOCAL_HEALTH_TIMEOUT).await {
    eprintln!("[clawd/service] self-heal: gateway is already reachable; skipping recovery");
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
    return;
  }

  if qa_direct_gateway_mode() {
    eprintln!(
      "[clawd/service] self-heal: skipping launchd recovery in QA direct gateway mode; qa-dev-run supervises the gateway process"
    );
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
    return;
  }

  let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
    tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
  );

  let setup = match prepare_gateway_config(&app_handle, &cfg).await {
    Ok(setup) => setup,
    Err(e) => {
      eprintln!(
        "[clawd/service] self-heal: prepare_gateway_config failed: {}",
        e
      );
      GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
      return;
    }
  };

  sanitize_known_gateway_configs(
    &app_handle,
    None,
    should_manage_global_cli_state(qa_direct_gateway_mode()),
  );
  let doctor_ok = if std::env::var_os("KNAPSACK_RUN_OPENCLAW_DOCTOR_ON_SELF_HEAL").is_some() {
    run_openclaw_doctor_fix(&setup, "self-heal")
  } else {
    true
  };
  // Some doctor versions write config migrations that the bundled gateway does
  // not yet accept. Re-apply our compatibility sanitizers after doctor runs.
  sanitize_known_gateway_configs(
    &app_handle,
    None,
    should_manage_global_cli_state(qa_direct_gateway_mode()),
  );

  if gateway_startup_in_progress() {
    eprintln!("[clawd/service] self-heal: gateway startup is still in progress; deferring restart");
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
    return;
  }

  // The gateway can finish booting while this recovery task is doing config
  // and dependency checks. Re-check immediately before bootout/port-kill so a
  // slow-but-successful startup is not mistaken for a dead service.
  if gateway_reachable_or_ready(GATEWAY_LOCAL_HEALTH_TIMEOUT).await {
    eprintln!(
      "[clawd/service] self-heal: gateway became reachable before restart; skipping destructive recovery"
    );
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
    return;
  }

  #[cfg(any(target_os = "macos", target_os = "windows"))]
  kill_stale_clawdbot_chromes();

  #[cfg(target_os = "macos")]
  bootout_gateway_launch_agent(LAUNCH_AGENT_LABEL);

  #[cfg(not(target_os = "windows"))]
  {
    let evicted = evict_competing_gateway_plists();
    if !evicted.is_empty() {
      sentry::with_scope(
        |scope| scope.set_tag("competing_labels", &evicted.join(",")),
        || {
          sentry::capture_message(
            &format!(
              "[gateway] self-heal: evicted competing plist(s): {:?}",
              evicted
            ),
            sentry::Level::Warning,
          )
        },
      );
    }
  }

  kill_process_on_port(18789);
  remove_stale_gateway_lock_files();
  GATEWAY_UNREACHABLE_SINCE_MS.store(0, Ordering::Relaxed);

  let clawdbot_home = app_clawdbot_home(&app_handle);
  let bundle_version = read_clawdbot_bundle_version(&clawdbot_bundle_dir(&app_handle));
  remove_stale_plugin_runtime_deps_locks(&clawdbot_home);

  if crash_class == "module_resolution_fail" || crash_class == "plugin_install_fail" {
    eprintln!("[clawd/service] self-heal: plugin runtime corruption detected — force-wiping all plugin-runtime-deps dirs");
    remove_stale_plugin_runtime_deps_versions(&clawdbot_home, "");
  } else {
    remove_stale_plugin_runtime_deps_versions(&clawdbot_home, &bundle_version);
    let removed_incomplete =
      remove_incomplete_plugin_runtime_deps_dirs(&clawdbot_home, &bundle_version);
    if removed_incomplete > 0 {
      eprintln!(
        "[clawd/service] self-heal: removed {} incomplete plugin-runtime-deps dir(s)",
        removed_incomplete
      );
    }
  }

  if crash_class == "node_modules_missing"
    || crash_class == "module_resolution_fail"
    || is_openclaw_npm_cache_enoent(&log_snapshot_lower)
  {
    eprintln!("[clawd/service] self-heal: dependency install failure detected — wiping npm caches");
    remove_corrupt_openclaw_npm_caches(&clawdbot_home);
  }

  let extensions_dir = bundled_plugins_dir(&app_handle);
  if !cfg!(debug_assertions) {
    install_bundled_plugin_runtime_deps(&setup.node_path, &extensions_dir, None);
    ensure_plugin_runtime_deps_openclaw_links(&clawdbot_home);
  }

  #[cfg(target_os = "windows")]
  {
    eprintln!("[clawd/service] self-heal: Windows restart via direct spawn");
    let stdout_log = windows_log_path("stdout");
    let stderr_log = windows_log_path("stderr");
    if let (Ok(out_f), Ok(err_f)) = (fs::File::create(&stdout_log), fs::File::create(&stderr_log)) {
      use std::os::windows::process::CommandExt;
      const CREATE_NO_WINDOW: u32 = 0x08000000;
      match std::process::Command::new(&setup.program_args[0])
        .args(&setup.program_args[1..])
        .envs(setup.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(&setup.working_dir)
        .stdout(out_f)
        .stderr(err_f)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
      {
        Ok(child) => {
          let pid = child.id();
          GATEWAY_PID.store(pid, Ordering::Relaxed);
          *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup.clone());
          eprintln!("[clawd/service] self-heal: spawned gateway pid {}", pid);
        }
        Err(e) => eprintln!("[clawd/service] self-heal: Windows spawn failed: {}", e),
      }
    }
  }

  #[cfg(not(target_os = "windows"))]
  {
    use crate::clawd::gateway_supervisor;
    let result = gateway_supervisor::ensure_gateway_running(LAUNCH_AGENT_LABEL, &token).await;
    eprintln!(
      "[clawd/service] self-heal: gateway restart attempt: {} ({})",
      result.message,
      if result.running {
        "running"
      } else {
        "not running"
      }
    );
  }

  let ready = crate::clawd::gateway_supervisor::wait_for_gateway_ready(&token, 10_000).await;
  if ready {
    eprintln!("[clawd/service] self-heal: gateway healthy after recovery cycle");
    CONSECUTIVE_HEAL_FAILURES.store(0, Ordering::Relaxed);
    HEAL_SUPPRESSED_UNTIL_SECS.store(0, Ordering::Relaxed);
    gateway_client::invalidate();
    GATEWAY_WAS_HEALTHY.store(true, Ordering::Relaxed);
    BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
    patch_paired_json_scopes(&app_handle);
  } else {
    let failures = CONSECUTIVE_HEAL_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    eprintln!(
      "[clawd/service] self-heal: gateway still unhealthy after recovery cycle (class={}, doctor_ok={}, consecutive_failures={})",
      crash_class, doctor_ok, failures
    );
    if failures >= HEAL_FAILURE_CAP {
      let suppress_until = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_add(HEAL_SUPPRESS_SECS);
      HEAL_SUPPRESSED_UNTIL_SECS.store(suppress_until, Ordering::Relaxed);
      eprintln!(
        "[clawd/service] self-heal: {} consecutive failed recovery cycles (class={}) — suppressing restarts for {}s",
        failures, crash_class, HEAL_SUPPRESS_SECS
      );
      sentry::with_scope(
        |scope| {
          scope.set_tag("gateway_crash_type", &crash_class);
          scope.set_tag("consecutive_failures", &failures.to_string());
        },
        || {
          sentry::capture_message(
            &format!(
              "[gateway] self-heal suppressed after {} consecutive failures (class={})",
              failures, crash_class
            ),
            sentry::Level::Error,
          )
        },
      );
    }
  }

  sentry::with_scope(
    |scope| {
      scope.set_tag("gateway_crash_type", &crash_class);
      scope.set_tag("doctor_ok", if doctor_ok { "true" } else { "false" });
      scope.set_tag("recovered", if ready { "true" } else { "false" });
    },
    || sentry::capture_message("[gateway] self-heal cycle completed", sentry::Level::Info),
  );

  GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
}

/// The gateway can be unreachable for a while on first run while it installs
/// bundled plugin runtime dependencies. Treat that as startup progress, not a
/// crash, so health polling does not repeatedly SIGTERM the installer process.
pub(crate) fn gateway_runtime_deps_startup_in_progress() -> bool {
  if default_clawdbot_home_from_env()
    .as_deref()
    .map(plugin_runtime_deps_install_in_progress)
    .unwrap_or(false)
  {
    return true;
  }

  if qa_direct_gateway_mode() {
    return false;
  }

  let Ok(content) = std::fs::read_to_string(gateway_stdout_log()) else {
    return false;
  };
  gateway_runtime_deps_startup_in_progress_from_log(&content)
}

fn gateway_post_bind_startup_in_progress() -> bool {
  let Ok(content) = std::fs::read_to_string(gateway_stdout_log()) else {
    return false;
  };
  gateway_post_bind_startup_in_progress_from_log(&content)
}

pub(crate) fn gateway_startup_in_progress() -> bool {
  if qa_direct_gateway_grace_active().is_some() {
    return true;
  }

  if gateway_runtime_deps_startup_in_progress() {
    return true;
  }

  let Ok(content) = std::fs::read_to_string(gateway_stdout_log()) else {
    return false;
  };
  gateway_pre_bind_startup_in_progress_from_log(&content)
    || gateway_post_bind_startup_in_progress_from_log(&content)
}

pub(crate) async fn should_defer_optional_startup_api_work() -> bool {
  gateway_startup_in_progress()
}

pub(crate) fn is_bundled_channel_plugin_id(channel_id: &str) -> bool {
  KNAPSACK_BUNDLED_CHANNEL_PLUGIN_IDS
    .iter()
    .any(|id| id == &channel_id)
}

pub(crate) fn gateway_log_has_channel_started(channel_id: &str) -> bool {
  let stdout = match std::fs::read_to_string(gateway_stdout_log()) {
    Ok(contents) => contents,
    Err(_) => String::new(),
  };
  let stderr = match std::fs::read_to_string(gateway_stderr_log()) {
    Ok(contents) => contents,
    Err(_) => String::new(),
  };
  gateway_log_channel_started_from_log(&stdout, channel_id)
    || gateway_log_channel_started_from_log(&stderr, channel_id)
}

fn gateway_log_channel_started_from_log(content: &str, channel_id: &str) -> bool {
  let hay = content.to_lowercase();
  let channel = channel_id.to_lowercase();
  let target_lines = [
    format!("[gateway] [{}] started", channel),
    format!("starting {} channel", channel),
    format!("{} channel", channel),
    format!("{} plugin", channel),
    format!("\"{}\"", channel),
  ];
  target_lines
    .iter()
    .any(|marker| hay.contains(&marker.to_lowercase()))
}

/// Markers for the two failure lines the gateway logs when a sandboxed turn
/// can't reach Docker or its image (see `docker_session_sandbox_available`/
/// `try_build_knapsack_sandbox_image` for the Knapsack-side probe, and the
/// vendored gateway's own `Sandbox image not found` / `Docker daemon` errors
/// thrown at actual exec time — the two can disagree, e.g. the probe passes
/// but the daemon isn't fully up yet when a turn actually runs).
const DOCKER_SANDBOX_ERROR_MARKERS: &[&str] = &[
  "sandbox image not found",
  "docker daemon",
  "cannot connect to the docker daemon",
  "embedded agent failed before reply: sandbox",
];

/// Last Docker/sandbox-related error line seen in the gateway's own logs, for
/// troubleshooting from the Settings UI — see `docker_mode_status`. These
/// errors are always written to stderr in practice, but stdout is scanned too
/// as a fallback; within a stream, the last match is the most recent one.
/// Only scans the trailing ~200KB of each file so this stays cheap on a
/// long-running install with a large log.
pub(crate) fn last_docker_sandbox_error_from_logs() -> Option<String> {
  const TAIL_BYTES: usize = 200_000;
  let read_tail = |path: PathBuf| -> String {
    let Ok(bytes) = std::fs::read(&path) else {
      return String::new();
    };
    let start = bytes.len().saturating_sub(TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
  };
  let last_match = |content: &str| -> Option<String> {
    content
      .lines()
      .filter(|line| {
        let lower = line.to_lowercase();
        DOCKER_SANDBOX_ERROR_MARKERS
          .iter()
          .any(|marker| lower.contains(marker))
      })
      .last()
      .map(|line| line.trim().to_string())
  };

  last_match(&read_tail(gateway_stderr_log()))
    .or_else(|| last_match(&read_tail(gateway_stdout_log())))
}

pub(crate) fn gateway_ready_since_last_start() -> bool {
  let Ok(content) = std::fs::read_to_string(gateway_stdout_log()) else {
    return false;
  };
  gateway_ready_since_last_start_from_log(&content)
}

fn gateway_effectively_ready(
  direct_health_ok: bool,
  gateway_listening: bool,
  ready_marker_seen: bool,
) -> bool {
  direct_health_ok || (gateway_listening && ready_marker_seen)
}

pub(crate) fn gateway_health_self_heal_grace_active() -> Option<u64> {
  let first_seen = GATEWAY_UNREACHABLE_SINCE_MS.load(Ordering::Relaxed);
  if first_seen == 0 {
    return None;
  }
  let elapsed = now_epoch_ms().saturating_sub(first_seen);
  if elapsed < GATEWAY_HEALTH_SELF_HEAL_GRACE_MS {
    Some(elapsed)
  } else {
    None
  }
}

fn gateway_runtime_deps_startup_in_progress_from_log(content: &str) -> bool {
  let tail_start = content
    .char_indices()
    .rev()
    .nth(16_000)
    .map(|(idx, _)| idx)
    .unwrap_or(0);
  let tail = &content[tail_start..];

  let staging = tail.rfind("staging bundled runtime deps");
  let installed = tail.rfind("installed bundled runtime deps");
  let listening = tail.rfind("http server listening");
  let ready = tail.rfind("[gateway] ready");
  let terminated = tail.rfind("received SIGTERM; shutting down");
  let loading = tail.rfind("[gateway] loading configuration");

  let Some(staging_idx) = staging else {
    return false;
  };

  installed.unwrap_or(0) < staging_idx
    && listening.unwrap_or(0) < staging_idx
    && ready.unwrap_or(0) < staging_idx
    && terminated.unwrap_or(0) < staging_idx
    && loading.unwrap_or(0) < staging_idx
}

fn gateway_post_bind_startup_in_progress_from_log(content: &str) -> bool {
  let tail_start = content
    .char_indices()
    .rev()
    .nth(16_000)
    .map(|(idx, _)| idx)
    .unwrap_or(0);
  let tail = &content[tail_start..];

  let listening = tail.rfind("http server listening");
  let ready = tail.rfind("[gateway] ready");
  let loading = tail.rfind("[gateway] loading configuration");
  let terminated = tail.rfind("received SIGTERM; shutting down");

  let Some(listening_idx) = listening else {
    return false;
  };

  ready.unwrap_or(0) < listening_idx
    && loading.unwrap_or(0) < listening_idx
    && terminated.unwrap_or(0) < listening_idx
}

fn gateway_pre_bind_startup_in_progress_from_log(content: &str) -> bool {
  let tail_start = content
    .char_indices()
    .rev()
    .nth(16_000)
    .map(|(idx, _)| idx)
    .unwrap_or(0);
  let tail = &content[tail_start..];

  let loading = tail.rfind("[gateway] loading configuration");
  let resolving = tail.rfind("[gateway] resolving authentication");
  let starting = tail.rfind("[gateway] starting...");
  let latest_start_marker = [loading, resolving, starting].into_iter().flatten().max();
  let listening = tail.rfind("http server listening");
  let ready = tail.rfind("[gateway] ready");
  let terminated = tail.rfind("received SIGTERM; shutting down");

  let Some(start_idx) = latest_start_marker else {
    return false;
  };

  listening.unwrap_or(0) < start_idx
    && ready.unwrap_or(0) < start_idx
    && terminated.unwrap_or(0) < start_idx
}

fn gateway_ready_since_last_start_from_log(content: &str) -> bool {
  let tail_start = content
    .char_indices()
    .rev()
    .nth(16_000)
    .map(|(idx, _)| idx)
    .unwrap_or(0);
  let tail = &content[tail_start..];

  let ready = tail.rfind("[gateway] ready");
  let loading = tail.rfind("[gateway] loading configuration");
  let terminated = tail.rfind("received SIGTERM; shutting down");

  let Some(ready_idx) = ready else {
    return false;
  };

  loading.unwrap_or(0) < ready_idx && terminated.unwrap_or(0) < ready_idx
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserControlProbe {
  Ready,
  Starting,
  Down,
}

fn parse_browser_control_status_body(body: &str) -> BrowserControlProbe {
  let trimmed = body.trim();
  if trimmed.eq_ignore_ascii_case("ok") {
    return BrowserControlProbe::Starting;
  }

  match serde_json::from_str::<serde_json::Value>(trimmed) {
    Ok(value) => {
      let running = value
        .get("running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
      let cdp_ready = value
        .get("cdpReady")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

      if running && cdp_ready {
        BrowserControlProbe::Ready
      } else if running {
        BrowserControlProbe::Starting
      } else {
        BrowserControlProbe::Down
      }
    }
    Err(e) => {
      eprintln!(
        "[clawd/service] browser control status probe returned invalid response: {}",
        e
      );
      BrowserControlProbe::Down
    }
  }
}

fn gateway_recently_healthy(now_ms: u64, gateway_listening: bool) -> bool {
  if !gateway_listening {
    return false;
  }

  let last_healthy_ms = GATEWAY_LAST_HEALTHY_MS.load(Ordering::Relaxed);
  last_healthy_ms != 0
    && now_ms.saturating_sub(last_healthy_ms) < GATEWAY_TRANSIENT_FAILURE_GRACE_MS
}

fn is_transient_browser_probe_error(message: &str) -> bool {
  let lower = message.to_ascii_lowercase();
  lower.contains("channel closed")
    || lower.contains("operation was canceled")
    || lower.contains("received unexpected message from connection")
    || lower.contains("connection reset")
    || lower.contains("broken pipe")
}

fn is_noisy_browser_probe_error(message: &str) -> bool {
  let lower = message.to_ascii_lowercase();
  is_transient_browser_probe_error(message)
    || lower.contains("timed out")
    || lower.contains("deadline has elapsed")
}

async fn browser_control_status(
  gateway_token: &str,
  timeout: std::time::Duration,
) -> BrowserControlProbe {
  let client = match reqwest::Client::builder().timeout(timeout).build() {
    Ok(c) => c,
    Err(_) => return BrowserControlProbe::Down,
  };

  let fut = client
    .get("http://127.0.0.1:18791/")
    .query(&[("profile", "openclaw")])
    .bearer_auth(gateway_token)
    .send();

  let resp = match tokio::time::timeout(timeout, fut).await {
    Ok(Ok(resp)) => resp,
    Ok(Err(e)) => {
      let err_text = e.to_string();
      if is_transient_browser_probe_error(&err_text) {
        log::debug!(
          "[clawd/service] browser control status probe hit transient startup error: {}",
          err_text
        );
        return BrowserControlProbe::Starting;
      }
      if is_noisy_browser_probe_error(&err_text) {
        log::debug!(
          "[clawd/service] browser control status probe hit short-lived startup error: {}",
          err_text
        );
        return BrowserControlProbe::Down;
      }
      eprintln!(
        "[clawd/service] browser control status probe failed: {}",
        err_text
      );
      return BrowserControlProbe::Down;
    }
    Err(_) => {
      log::debug!(
        "[clawd/service] browser control status probe timed out ({}ms)",
        timeout.as_millis()
      );
      return BrowserControlProbe::Down;
    }
  };

  if !resp.status().is_success() {
    eprintln!(
      "[clawd/service] browser control status probe returned {}",
      resp.status()
    );
    return BrowserControlProbe::Down;
  }

  match resp.text().await {
    Ok(body) => parse_browser_control_status_body(&body),
    Err(e) => {
      let err_text = e.to_string();
      if is_transient_browser_probe_error(&err_text) {
        log::debug!(
          "[clawd/service] browser control status probe body read hit transient startup error: {}",
          err_text
        );
        BrowserControlProbe::Starting
      } else if is_noisy_browser_probe_error(&err_text) {
        log::debug!(
          "[clawd/service] browser control status probe body read hit short-lived startup error: {}",
          err_text
        );
        BrowserControlProbe::Down
      } else {
        eprintln!(
          "[clawd/service] browser control status probe failed to read response body: {}",
          err_text
        );
        BrowserControlProbe::Down
      }
    }
  }
}

async fn browser_control_rpc_ready(gateway_token: &str, timeout: std::time::Duration) -> bool {
  match tokio::time::timeout(
    timeout,
    gateway_client::browser_request(
      "GET",
      "/tabs",
      Some(serde_json::json!({ "profile": "openclaw" })),
      None,
      Some(gateway_token),
    ),
  )
  .await
  {
    Ok(Ok(_)) => true,
    Ok(Err(e)) => {
      eprintln!(
        "[clawd/service] browser control RPC fallback probe failed: {}",
        e
      );
      false
    }
    Err(_) => {
      eprintln!(
        "[clawd/service] browser control RPC fallback probe timed out ({}ms)",
        timeout.as_millis()
      );
      false
    }
  }
}

async fn browser_control_start_direct(
  gateway_token: &str,
  timeout: std::time::Duration,
  headless: Option<bool>,
) -> Result<(), String> {
  let client = reqwest::Client::builder()
    .timeout(timeout)
    .build()
    .map_err(|e| e.to_string())?;
  let mut request = client
    .post("http://127.0.0.1:18791/start")
    .query(&[("profile", "openclaw")])
    .bearer_auth(gateway_token);
  if let Some(headless) = headless {
    request = request.query(&[("headless", headless)]);
  }
  let resp = request.send().await.map_err(|e| e.to_string())?;

  if resp.status().is_success() {
    Ok(())
  } else {
    Err(format!("browser control /start returned {}", resp.status()))
  }
}

fn spawn_startup_browser_start_nudge(gateway_token: String) {
  if !startup_ready_browser_start_enabled() {
    return;
  }

  if BROWSER_START_NUDGED.swap(true, Ordering::Relaxed) {
    return;
  }

  BROWSER_LAST_NUDGE_MS.store(now_epoch_ms(), Ordering::Relaxed);
  tokio::spawn(async move {
    let started_at = std::time::Instant::now();
    let budget = std::time::Duration::from_secs(12);
    let mut last_error: Option<String> = None;

    while started_at.elapsed() < budget {
      if browser_cdp_port_open(std::time::Duration::from_millis(100)).await {
        eprintln!("[clawd/service] startup-ready browser nudge: CDP already reachable");
        return;
      }

      match browser_control_start_direct(
        &gateway_token,
        std::time::Duration::from_millis(900),
        None,
      )
      .await
      {
        Ok(()) => {
          eprintln!("[clawd/service] startup-ready browser /start nudge succeeded");
          return;
        }
        Err(e) => {
          last_error = Some(e);
          tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
      }
    }

    if let Some(e) = last_error {
      eprintln!(
        "[clawd/service] startup-ready browser /start nudge did not complete in time: {}",
        e
      );
    } else {
      eprintln!("[clawd/service] startup-ready browser /start nudge did not complete in time");
    }
    BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
  });
}

#[cfg(target_os = "macos")]
fn start_openclaw_chrome_direct(app_handle: &tauri::AppHandle) -> Result<(), String> {
  if browser_cdp_port_open_sync(std::time::Duration::from_millis(250)) {
    return Ok(());
  }

  let chrome = Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
  if !chrome.exists() {
    return Err("Google Chrome app binary was not found".to_string());
  }

  let user_data_dir = app_clawdbot_home(app_handle)
    .join("browser")
    .join("openclaw")
    .join("user-data");
  fs::create_dir_all(&user_data_dir).map_err(|e| {
    format!(
      "failed to create OpenClaw Chrome profile at {}: {}",
      user_data_dir.display(),
      e
    )
  })?;

  std::process::Command::new(chrome)
    .arg("--remote-debugging-port=18800")
    .arg(format!(
      "--user-data-dir={}",
      user_data_dir.to_string_lossy()
    ))
    .arg("--profile-directory=Default")
    .arg("--no-first-run")
    .arg("--no-default-browser-check")
    .arg("--disable-background-networking")
    .arg("--disable-features=Translate,OptimizationHints,MediaRouter")
    .arg("--no-proxy-server")
    .arg("--no-startup-window")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .map(|_| ())
    .map_err(|e| format!("failed to launch OpenClaw Chrome profile: {}", e))
}

#[cfg(target_os = "windows")]
fn start_openclaw_chrome_direct(app_handle: &tauri::AppHandle) -> Result<(), String> {
  if browser_cdp_port_open_sync(std::time::Duration::from_millis(250)) {
    return Ok(());
  }

  let program_files =
    std::env::var("PROGRAMFILES").unwrap_or_else(|_| r"C:\Program Files".to_string());
  let program_files_x86 =
    std::env::var("PROGRAMFILES(X86)").unwrap_or_else(|_| r"C:\Program Files (x86)".to_string());
  let local_appdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
  let candidates = [
    format!(r"{}\Google\Chrome\Application\chrome.exe", program_files),
    format!(
      r"{}\Google\Chrome\Application\chrome.exe",
      program_files_x86
    ),
    format!(r"{}\Google\Chrome\Application\chrome.exe", local_appdata),
    format!(
      r"{}\BraveSoftware\Brave-Browser\Application\brave.exe",
      program_files
    ),
    format!(
      r"{}\BraveSoftware\Brave-Browser\Application\brave.exe",
      program_files_x86
    ),
    format!(
      r"{}\BraveSoftware\Brave-Browser\Application\brave.exe",
      local_appdata
    ),
    format!(r"{}\Microsoft\Edge\Application\msedge.exe", program_files),
    format!(
      r"{}\Microsoft\Edge\Application\msedge.exe",
      program_files_x86
    ),
  ];
  let browser = candidates
    .iter()
    .map(Path::new)
    .find(|candidate| candidate.exists())
    .ok_or_else(|| "No Chrome-family browser found on this system".to_string())?;

  let user_data_dir = app_clawdbot_home(app_handle)
    .join("browser")
    .join("openclaw")
    .join("user-data");
  fs::create_dir_all(&user_data_dir).map_err(|e| {
    format!(
      "failed to create OpenClaw browser profile at {}: {}",
      user_data_dir.display(),
      e
    )
  })?;

  std::process::Command::new(browser)
    .arg("--remote-debugging-port=18800")
    .arg(format!(
      "--user-data-dir={}",
      user_data_dir.to_string_lossy()
    ))
    .arg("--profile-directory=Default")
    .arg("--no-first-run")
    .arg("--no-default-browser-check")
    .arg("--disable-background-networking")
    .arg("--disable-features=Translate,OptimizationHints,MediaRouter")
    .arg("--no-proxy-server")
    .arg("--no-startup-window")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .map(|_| ())
    .map_err(|e| format!("failed to launch OpenClaw browser profile: {}", e))
}

#[get("/api/clawd/service/health")]
pub async fn service_health(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  #[cfg(not(any(target_os = "macos", target_os = "windows")))]
  {
    // On unsupported platforms, still check if the gateway happens to be running.
    let gateway_ok = reqwest::Client::builder()
      .timeout(std::time::Duration::from_millis(800))
      .build()
      .ok()
      .map(|c| c.get("http://127.0.0.1:18789/health").send());
    let gateway_ok = match gateway_ok {
      Some(fut) => fut
        .await
        .map(|r| r.status().is_success() || r.status().as_u16() == 404)
        .unwrap_or(false),
      None => false,
    };
    let message = if gateway_ok {
      "Gateway is reachable (started externally). Auto-management not available on this platform."
        .to_string()
    } else {
      "Gateway not reachable. Service management is not available on this platform.".to_string()
    };
    return HttpResponse::Ok().json(ServiceHealthResponse {
      success: gateway_ok,
      gateway_ok,
      gateway_listening: Some(gateway_ok),
      browser_ok: false,
      channels_ok: None,
      startup_elapsed_ms: None,
      message,
      diagnostic_type: None,
    });
  }

  #[cfg(any(target_os = "macos", target_os = "windows"))]
  {
    let tokens = match load_or_create_tokens(&app_handle) {
      Ok(t) => t,
      Err(e) => {
        return HttpResponse::InternalServerError().json(ServiceHealthResponse {
          success: false,
          gateway_ok: false,
          gateway_listening: Some(false),
          browser_ok: false,
          channels_ok: None,
          startup_elapsed_ms: None,
          message: e,
          diagnostic_type: None,
        })
      }
    };

    // In qa:dev we sometimes observe the debug desktop process lose the
    // KNAPSACK_QA_DIRECT_GATEWAY marker even while the supervised direct
    // gateway process is still the active backend. Use the live process signal
    // as a fallback so health diagnostics do not regress into launchd-specific
    // "service not loaded" messaging mid-run.
    let qa_direct_runtime = qa_direct_gateway_mode() || qa_direct_gateway_process_active();

    let now_ms = now_epoch_ms();

    // Gateway health is intentionally unauthenticated. A bound TCP port alone
    // is not enough, but OpenClaw's explicit ready marker is authoritative.
    // Optional channel maintenance can block `/health` for minutes after that
    // marker even though the desktop gateway and browser RPC are usable.
    let direct_gateway_ok = gateway_reachable_or_ready(GATEWAY_LOCAL_HEALTH_TIMEOUT).await;
    let gateway_listening = if direct_gateway_ok {
      true
    } else {
      gateway_tcp_port_open(std::time::Duration::from_millis(150)).await
    };
    let gateway_ok = gateway_effectively_ready(
      direct_gateway_ok,
      gateway_listening,
      gateway_ready_since_last_start(),
    );
    let gateway_probe_failed = !gateway_ok;
    let gateway_transient_stall =
      !gateway_ok && gateway_recently_healthy(now_ms, gateway_listening);

    // Track gateway state transitions for recovery logic.
    let was_healthy = GATEWAY_WAS_HEALTHY.load(Ordering::Relaxed);

    let post_bind_startup = if gateway_ok || was_healthy {
      false
    } else {
      gateway_listening || gateway_post_bind_startup_in_progress()
    };
    let runtime_deps_startup = if gateway_ok || was_healthy {
      false
    } else {
      gateway_runtime_deps_startup_in_progress()
    };
    let launch_grace_elapsed_ms = if gateway_ok || was_healthy {
      None
    } else {
      gateway_launch_grace_active().or_else(qa_direct_gateway_grace_active)
    };
    let qa_direct_waiting_for_process =
      !gateway_ok && qa_direct_runtime && !qa_direct_gateway_process_active();
    let gateway_live_for_desktop = gateway_ok
      || (gateway_listening
        && (post_bind_startup || runtime_deps_startup || launch_grace_elapsed_ms.is_some()));
    #[cfg(target_os = "macos")]
    let launch_agent_loaded_during_grace = if !gateway_ok && !qa_direct_runtime {
      let uid = unsafe { libc::getuid() };
      let service = format!("gui/{}/{}", uid, LAUNCH_AGENT_LABEL);
      launchctl_service_loaded(&service, std::time::Duration::from_millis(250))
    } else {
      true
    };
    #[cfg(not(target_os = "macos"))]
    let launch_agent_loaded_during_grace = true;

    if gateway_ok {
      // Gateway is up — record it so we can detect down→up transitions.
      GATEWAY_WAS_HEALTHY.store(true, Ordering::Relaxed);
      GATEWAY_LAST_HEALTHY_MS.store(now_ms, Ordering::Relaxed);
      GATEWAY_UNREACHABLE_SINCE_MS.store(0, Ordering::Relaxed);
      GATEWAY_LAST_LAUNCH_MS.store(0, Ordering::Relaxed);
      QA_DIRECT_GATEWAY_FIRST_SEEN_MS.store(0, Ordering::Relaxed);

      // If the gateway just came back (was previously down), reset the
      // browser nudge flag so we'll send a fresh /start nudge if needed.
      if !was_healthy {
        eprintln!("[clawd/service] gateway recovered — resetting browser nudge flag");
        BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
        BROWSER_LAST_NUDGE_MS.store(0, Ordering::Relaxed);
        // Allow a fresh Sentry alert if the gateway goes down again.
        // Also send a recovery event so outage durations are visible in Sentry.
        if GATEWAY_DOWN_SENTRY_ALERTED.swap(false, Ordering::Relaxed) {
          sentry::capture_message("[gateway] recovered after outage", sentry::Level::Info);
        }
        // Kill stale managed Chrome processes from the previous gateway
        // session.  They may still hold the CDP port (18800), preventing
        // the new gateway from launching its own browser.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if !qa_direct_runtime {
          kill_stale_clawdbot_chromes();
        }
        // Invalidate the pooled WebSocket connection — the old one is dead.
        gateway_client::invalidate();
        // Warm the agent-owned browser as soon as the gateway becomes ready.
        // The existing single-flight guard prevents duplicate Chrome launches.
        spawn_startup_browser_start_nudge(tokens.gateway_token.clone());
      }
    } else if !gateway_transient_stall {
      GATEWAY_WAS_HEALTHY.store(false, Ordering::Relaxed);
      // Gateway is down — browser can't be healthy either, reset its state.
      BROWSER_WAS_HEALTHY.store(false, Ordering::Relaxed);
    }

    let unreachable_elapsed_ms = if gateway_ok {
      0
    } else {
      let first_seen = GATEWAY_UNREACHABLE_SINCE_MS.load(Ordering::Relaxed);
      if first_seen == 0 {
        GATEWAY_UNREACHABLE_SINCE_MS.store(now_ms, Ordering::Relaxed);
        0
      } else {
        now_ms.saturating_sub(first_seen)
      }
    };

    // If the HTTP health check is passing but the WS connection is gone and no
    // reconnect task is running, kick off a new reconnect task.  This handles
    // the case where spawn_reconnect_task gave up after 20 attempts while the
    // gateway stayed HTTP-healthy (e.g. after a competing-gateway eviction):
    // the health poll never calls invalidate() again (was_healthy stays true)
    // so no new task is ever spawned — the WS stays None indefinitely.
    if gateway_ok {
      gateway_client::ensure_reconnect_if_needed();
    }

    // If gateway is down, try to restart it via launchctl kickstart.
    // This runs in a background task to avoid blocking the health poll.
    // We guard with GATEWAY_RESTART_IN_PROGRESS to prevent concurrent restarts.
    if !gateway_ok && runtime_deps_startup {
      eprintln!(
        "[clawd/service] gateway not reachable but plugin runtime deps are staging - skipping restart"
      );
    } else if !gateway_ok && launch_grace_elapsed_ms.is_some() && launch_agent_loaded_during_grace {
      let elapsed = launch_grace_elapsed_ms.unwrap_or(0);
      eprintln!(
        "[clawd/service] gateway not reachable for {}ms after launch - waiting before self-heal",
        elapsed
      );
    } else if !gateway_ok && gateway_transient_stall {
      let last_healthy_ms = GATEWAY_LAST_HEALTHY_MS.load(Ordering::Relaxed);
      eprintln!(
        "[clawd/service] gateway health probe stalled for {}ms after a recent healthy response - waiting before self-heal",
        now_ms.saturating_sub(last_healthy_ms)
      );
    } else if !gateway_ok
      && !was_healthy
      && unreachable_elapsed_ms
        < if post_bind_startup {
          GATEWAY_POST_BIND_STARTUP_GRACE_MS
        } else if gateway_probe_failed {
          10_000
        } else {
          GATEWAY_HEALTH_SELF_HEAL_GRACE_MS
        }
    {
      eprintln!(
        "[clawd/service] gateway not reachable for {}ms (probe_failed={}, post_bind_startup={}) - waiting before self-heal",
        unreachable_elapsed_ms,
        gateway_probe_failed,
        post_bind_startup
      );
    } else if !gateway_ok && qa_local_only_mode() {
      eprintln!("[clawd/service] gateway self-heal disabled in local-only QA");
    } else if !gateway_ok && !GATEWAY_RESTART_IN_PROGRESS.swap(true, Ordering::Relaxed) {
      // Check if restarts are suppressed after too many consecutive failures.
      let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
      let suppressed_until = HEAL_SUPPRESSED_UNTIL_SECS.load(Ordering::Relaxed);
      if suppressed_until > now_secs {
        eprintln!(
          "[clawd/service] self-heal suppressed for {}s more (too many consecutive failures) — skipping restart",
          suppressed_until - now_secs
        );
        GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
      } else {
        let token = tokens.gateway_token.clone();
        #[cfg(target_os = "windows")]
        let restart_err_path = windows_log_path("stderr");
        #[cfg(not(target_os = "windows"))]
        let restart_err_path = gateway_stderr_log();
        let restart_log_lower = fs::read_to_string(&restart_err_path)
          .or_else(|_| fs::read_to_string("/tmp/knapsack-clawdbot.err.log"))
          .unwrap_or_default()
          .to_lowercase();
        let heal_app_handle: tauri::AppHandle = app_handle.get_ref().clone();
        eprintln!(
          "[clawd/service] gateway not reachable — starting background self-heal (class={})",
          classify_gateway_crash(&restart_log_lower)
        );
        tokio::spawn(async move {
          run_gateway_self_heal_cycle(heal_app_handle, token, restart_log_lower).await;
        });
      }
    }

    // Keep the UI health poll cheap. Browser automation still uses the gateway
    // RPC path, but health must not queue long-lived WebSocket requests.
    #[cfg(target_os = "windows")]
    let browser_probe_timeout = std::time::Duration::from_millis(1500);
    #[cfg(not(target_os = "windows"))]
    let browser_probe_timeout = std::time::Duration::from_millis(900);

    let mut browser_probe = if gateway_live_for_desktop {
      if browser_cdp_port_open(std::time::Duration::from_millis(100)).await {
        BrowserControlProbe::Ready
      } else if BROWSER_STATUS_PROBE_IN_PROGRESS
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
      {
        let probe = browser_control_status(&tokens.gateway_token, browser_probe_timeout).await;
        BROWSER_STATUS_PROBE_IN_PROGRESS.store(false, Ordering::Relaxed);
        probe
      } else {
        BrowserControlProbe::Starting
      }
    } else {
      BrowserControlProbe::Down
    };
    if gateway_transient_stall {
      browser_probe = BrowserControlProbe::Starting;
    } else if gateway_live_for_desktop
      && browser_probe == BrowserControlProbe::Down
      && browser_cdp_port_open(std::time::Duration::from_millis(250)).await
    {
      browser_probe = BrowserControlProbe::Starting;
    } else if gateway_live_for_desktop
      && browser_probe == BrowserControlProbe::Down
      && (browser_start_grace_active().is_some() || launch_grace_elapsed_ms.is_some())
    {
      browser_probe = BrowserControlProbe::Starting;
    } else if gateway_live_for_desktop && browser_probe == BrowserControlProbe::Down {
      let last_healthy_ms = BROWSER_LAST_HEALTHY_MS.load(Ordering::Relaxed);
      if last_healthy_ms != 0
        && now_ms.saturating_sub(last_healthy_ms) < BROWSER_TRANSIENT_FAILURE_GRACE_MS
      {
        browser_probe = BrowserControlProbe::Starting;
      }
    }
    let browser_ok = browser_probe == BrowserControlProbe::Ready;

    // Track browser state transitions for crash recovery.
    // If the browser was previously healthy and is now down, reset the
    // nudge flag so we can send a fresh /start to recover from crashes.
    let browser_was_healthy = BROWSER_WAS_HEALTHY.load(Ordering::Relaxed);
    if browser_ok {
      BROWSER_WAS_HEALTHY.store(true, Ordering::Relaxed);
      BROWSER_LAST_HEALTHY_MS.store(now_ms, Ordering::Relaxed);
    } else if browser_was_healthy && browser_probe == BrowserControlProbe::Down {
      // Browser just went from healthy → down (crashed).
      BROWSER_WAS_HEALTHY.store(false, Ordering::Relaxed);
      BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
      BROWSER_LAST_NUDGE_MS.store(0, Ordering::Relaxed);
      eprintln!("[clawd/service] browser was healthy but is now down — resetting nudge flag for crash recovery");
    }

    // Passive health polling should observe browser state, not unexpectedly
    // launch a visible Chrome window.  Keep the old self-heal path behind an
    // opt-in environment flag for targeted QA/debugging only.
    if gateway_live_for_desktop
      && browser_probe == BrowserControlProbe::Down
      && passive_browser_start_nudge_enabled()
      && now_epoch_ms().saturating_sub(BROWSER_LAST_NUDGE_MS.load(Ordering::Relaxed))
        >= BROWSER_START_NUDGE_COOLDOWN_MS
      && !BROWSER_START_NUDGED.swap(true, Ordering::Relaxed)
    {
      eprintln!("[clawd/service] browser not reachable — sending /start nudge");
      BROWSER_LAST_NUDGE_MS.store(now_epoch_ms(), Ordering::Relaxed);
      let token = tokens.gateway_token.clone();
      let nudge_app_handle: tauri::AppHandle = app_handle.get_ref().clone();
      tokio::spawn(async move {
        let embedded_browser = read_embedded_browser_preference_at(&nudge_app_handle);
        if qa_direct_runtime {
          #[cfg(target_os = "macos")]
          {
            match start_openclaw_chrome_direct(&nudge_app_handle) {
              Ok(()) => {
                eprintln!(
                  "[clawd/service] launched OpenClaw browser profile directly for QA startup"
                );
              }
              Err(e) => {
                eprintln!(
                  "[clawd/service] direct OpenClaw browser launch failed in QA startup: {}",
                  e
                );
                BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
              }
            }
            return;
          }

          #[cfg(not(any(target_os = "macos", target_os = "windows")))]
          {
            eprintln!(
              "[clawd/service] QA direct browser nudge is not implemented on this platform"
            );
            BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
            return;
          }
        }

        // Kill any stale Chrome holding the CDP port (18800) before asking the
        // gateway to start a new one.  This handles the case where the app
        // started with the gateway already running but Chrome crashed and left
        // an orphan process that prevents a fresh browser from binding the port.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        kill_stale_clawdbot_chromes();

        match tokio::time::timeout(
          std::time::Duration::from_secs(4),
          browser_control_start_direct(
            &token,
            std::time::Duration::from_secs(3),
            Some(embedded_browser),
          ),
        )
        .await
        {
          Ok(Ok(())) => {
            eprintln!("[clawd/service] browser direct /start nudge succeeded");
            return;
          }
          Ok(Err(e)) => {
            eprintln!("[clawd/service] browser direct /start nudge failed: {}", e);
          }
          Err(_) => {
            eprintln!("[clawd/service] browser direct /start nudge timed out");
          }
        }

        match tokio::time::timeout(
          std::time::Duration::from_secs(10),
          gateway_client::browser_request(
            "POST",
            "/start",
            Some(serde_json::json!({
              "profile": "openclaw",
              "headless": embedded_browser,
            })),
            None,
            None,
          ),
        )
        .await
        {
          Ok(Ok(_)) => eprintln!("[clawd/service] browser /start nudge succeeded"),
          Ok(Err(e)) => {
            eprintln!("[clawd/service] browser /start nudge failed: {}", e);
            // Reset so the next health-check cycle can retry rather than
            // staying stuck with BROWSER_START_NUDGED=true forever.
            BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
          }
          Err(_) => {
            eprintln!("[clawd/service] browser /start nudge timed out");
            BROWSER_START_NUDGED.store(false, Ordering::Relaxed);
          }
        }
      });
    }

    // When gateway is down, include the last few lines from stderr so the
    // user/UI can see why the process is failing without opening Terminal.
    let mut message = if gateway_ok && browser_ok {
      "Clawdbot gateway + browser are healthy".to_string()
    } else if gateway_ok && browser_probe == BrowserControlProbe::Starting {
      "Clawdbot gateway OK; browser is still starting up — waiting for Chrome CDP to become ready"
        .to_string()
    } else if gateway_transient_stall {
      "Clawdbot gateway is temporarily busy — waiting for health to recover".to_string()
    } else if runtime_deps_startup {
      "Clawdbot gateway is staging plugin runtime dependencies — please wait for startup to finish"
        .to_string()
    } else if !gateway_ok && gateway_listening {
      "Clawdbot gateway is listening but still completing startup — please wait for health to finish"
        .to_string()
    } else if launch_grace_elapsed_ms.is_some() {
      "Clawdbot gateway is starting — please wait for startup to finish".to_string()
    } else if qa_direct_waiting_for_process {
      "Clawdbot gateway is starting — waiting for the dev gateway manager to launch it".to_string()
    } else if gateway_ok {
      "Clawdbot gateway OK; browser control is not reachable".to_string()
    } else if browser_ok {
      "Browser control OK; gateway not reachable".to_string()
    } else {
      "Clawdbot not reachable — the background service may not be running".to_string()
    };

    let mut diagnostic_type: Option<String> = None;

    if !gateway_ok {
      // macOS-specific diagnostics: check LaunchAgent plist and launchctl status
      #[cfg(target_os = "macos")]
      {
        match launch_agent_plist_path() {
          Ok(plist) => {
            if qa_direct_runtime {
              if runtime_deps_startup {
                message.push_str(
                  "\n[diagnostic] QA direct gateway is installing plugin runtime dependencies.",
                );
                diagnostic_type = Some("runtime_deps_installing".to_string());
              } else if gateway_transient_stall {
                message.push_str(
                  "\n[diagnostic] QA direct gateway recently answered health checks and still owns port 18789, but its event loop is temporarily busy.",
                );
                diagnostic_type = Some("gateway_busy".to_string());
              } else if gateway_listening {
                message.push_str(
                  "\n[diagnostic] QA direct gateway is bound to port 18789 but /health is still blocked by startup work.",
                );
                diagnostic_type = Some("gateway_starting".to_string());
              } else if let Some(elapsed) = launch_grace_elapsed_ms {
                message.push_str(&format!(
                  "\n[diagnostic] QA direct gateway launched {}ms ago and is still starting.",
                  elapsed
                ));
                diagnostic_type = Some("gateway_starting".to_string());
              } else if qa_direct_waiting_for_process {
                message.push_str(
                  "\n[diagnostic] QA direct gateway manager has not spawned the gateway process yet.",
                );
                diagnostic_type = Some("gateway_starting".to_string());
              } else {
                message.push_str(
                  "\n[diagnostic] QA direct gateway is running outside launchd but is not responding yet.",
                );
                diagnostic_type = Some("gateway_starting".to_string());
              }
              if gateway_transient_stall {
                eprintln!("[clawd/service] gateway busy: QA direct gateway event loop is temporarily stalled");
              } else {
                eprintln!("[clawd/service] gateway down: QA direct gateway starting");
              }
            } else if !plist.exists() {
              // Differentiate: auto-enable already started means first-install race,
              // otherwise the service truly hasn't been set up.
              if AUTO_ENABLE_STARTED.load(Ordering::Relaxed) {
                message.push_str("\n[diagnostic] Service is starting for the first time — please wait a moment and retry.");
                diagnostic_type = Some("first_install".to_string());
              } else {
                message.push_str("\n[diagnostic] LaunchAgent plist not found — service is registering, please wait a moment and retry.");
                diagnostic_type = Some("service_not_installed".to_string());
              }
              eprintln!(
                "[clawd/service] gateway down: plist not found at {}",
                plist.display()
              );
            } else {
              let uid = unsafe { libc::getuid() };
              let domain = format!("gui/{}/{}", uid, LAUNCH_AGENT_LABEL);
              let loaded = launchctl_service_loaded(&domain, std::time::Duration::from_millis(800));
              if !loaded {
                message.push_str("\n[diagnostic] LaunchAgent plist exists but service is not loaded. Try disabling and re-enabling in Settings.");
                diagnostic_type = Some("service_not_loaded".to_string());
                eprintln!(
                  "[clawd/service] gateway down: plist exists but service not loaded (label={})",
                  LAUNCH_AGENT_LABEL
                );
              } else {
                eprintln!("[clawd/service] gateway down: service is loaded but not responding on port 18789");

                if runtime_deps_startup {
                  message.push_str(
                    "\n[diagnostic] Gateway process is installing plugin runtime dependencies.",
                  );
                  diagnostic_type = Some("runtime_deps_installing".to_string());
                } else if gateway_listening {
                  message.push_str(
                    "\n[diagnostic] Gateway process is listening on port 18789 but /health is still blocked by startup work.",
                  );
                  diagnostic_type = Some("gateway_starting".to_string());
                } else if let Some(elapsed) = launch_grace_elapsed_ms {
                  message.push_str(&format!(
                    "\n[diagnostic] Gateway launched {}ms ago and is still starting.",
                    elapsed
                  ));
                  diagnostic_type = Some("gateway_starting".to_string());
                }

                // Check if Gatekeeper quarantine is blocking the gateway binary.
                // macOS can silently kill quarantined or improperly signed processes.
                check_gatekeeper_quarantine(&app_handle, &mut message);
              }
            }
          }
          Err(e) => {
            message.push_str(&format!(
              "\n[diagnostic] Could not resolve LaunchAgent path: {}",
              e
            ));
          }
        }
      }

      // Windows-specific diagnostics: check tracked PID
      #[cfg(target_os = "windows")]
      {
        let pid = GATEWAY_PID.load(Ordering::Relaxed);
        if pid == 0 {
          message.push_str("\n[diagnostic] No gateway process tracked — service may not be enabled. Try toggling Enable.");
          eprintln!("[clawd/service] gateway down: no PID tracked");
        } else if !is_pid_alive(pid) {
          message.push_str(&format!(
            "\n[diagnostic] Gateway process (pid {}) is no longer running. Try re-enabling.",
            pid
          ));
          eprintln!("[clawd/service] gateway down: tracked pid {} is dead", pid);
        } else {
          eprintln!(
            "[clawd/service] gateway down: process pid {} alive but not responding on port 18789",
            pid
          );
        }
      }

      #[cfg(target_os = "windows")]
      let err_path = windows_log_path("stderr");
      #[cfg(not(target_os = "windows"))]
      let err_path = gateway_stderr_log();
      // Also check legacy /tmp path for users who haven't restarted the service yet.
      let legacy_err_path = std::path::PathBuf::from("/tmp/knapsack-clawdbot.err.log");
      let log_content =
        read_log_tail_lines_bounded(&[err_path.clone(), legacy_err_path], 256 * 1024, 400);
      if runtime_deps_startup || launch_grace_elapsed_ms.is_some() || qa_direct_runtime {
        // During active startup the stderr file commonly contains stale lines
        // from previous gateway runs. Showing/classifying those makes the UI
        // report old crashes while the current gateway is still booting.
      } else if let Ok(content) = log_content {
        // Detect version mismatch before noise-filtering so we can tag diagnostic_type,
        // even though the lines are stripped from the user-visible tail below.
        let has_version_mismatch = content.lines().any(|l| {
          let l = l.to_ascii_lowercase();
          l.contains("config was last written by a newer openclaw")
            || l.contains("config was last written by an older openclaw")
        });
        if has_version_mismatch && diagnostic_type.is_none() {
          diagnostic_type = Some("version_mismatch".to_string());
          message.push_str(
            "\n[diagnostic] OpenClaw version mismatch detected. Knapsack keeps using the active Knapsack gateway and ignores stale config writes from older/newer OpenClaw versions.",
          );
        }

        // Strip known-noisy lines that appear during normal gateway operation
        // and would only confuse users when shown as a diagnostic.
        let is_noise = |line: &str| {
          let l = line.to_ascii_lowercase();
          l.contains("bonjour: watchdog detected non-announced service")
            || l.contains("bonjour: gateway name conflict resolved")
            || l.contains("bonjour: gateway hostname conflict resolved")
            || l.contains("unhandled promise rejection: ciao")
            || (l.contains("security warning") && l.contains("allowinsecureauth"))
            || l.contains("config was last written by a newer openclaw")
            || l.contains("config was last written by an older openclaw")
        };
        let all_filtered: Vec<&str> = content.lines().filter(|l| !is_noise(l)).collect();
        let start = all_filtered.len().saturating_sub(25);
        let tail: Vec<&str> = all_filtered[start..].to_vec();
        if !tail.is_empty() {
          let tail_text = tail.join("\n");

          // Classify crash from log tail — overrides plist-based type when log evidence is stronger.
          let crash_class = classify_gateway_crash(&tail_text);
          if diagnostic_type.is_none() || crash_class != "unknown" {
            diagnostic_type = Some(crash_class.to_string());
          }

          message.push_str("\n--- last stderr ---\n");
          message.push_str(&tail_text);

          // Sentry early alert: fired once per outage (GATEWAY_DOWN_SENTRY_ALERTED
          // is reset when the gateway recovers so the next outage triggers a new alert).
          if !GATEWAY_DOWN_SENTRY_ALERTED.swap(true, Ordering::Relaxed) {
            sentry::with_scope(
              |scope| {
                scope.set_tag("gateway_crash_type", crash_class);
                scope.set_tag("component", "gateway");
              },
              || {
                sentry::capture_message(
                  &format!(
                    "[gateway] down — type={} tail_snippet={}",
                    crash_class,
                    tail_text.lines().last().unwrap_or("").trim()
                  ),
                  sentry::Level::Error,
                )
              },
            );
            eprintln!(
              "[clawd/service] Sentry alert sent: crash_type={}",
              crash_class
            );
          }
        }
      } else {
        message.push_str(&format!(
          "\n[diagnostic] No stderr log found at {} — gateway may have never started.",
          err_path.display()
        ));
        if diagnostic_type.is_none() {
          diagnostic_type = Some("no_log".to_string());
        }
      }
    }

    HttpResponse::Ok().json(ServiceHealthResponse {
      success: true,
      gateway_ok,
      gateway_listening: Some(gateway_listening),
      browser_ok,
      channels_ok: None,
      startup_elapsed_ms: None,
      message,
      diagnostic_type,
    })
  }
}

/// Startup readiness endpoint: waits for gateway-live within the launch budget.
/// Browser control and channels are reported separately because they can keep
/// warming after the local gateway is safe for the desktop to use.
#[get("/api/clawd/service/startup-ready")]
pub async fn service_startup_ready(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  use crate::clawd::{gateway_supervisor, gateway_ws};

  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(ServiceHealthResponse {
        success: false,
        gateway_ok: false,
        gateway_listening: Some(false),
        browser_ok: false,
        channels_ok: None,
        startup_elapsed_ms: None,
        message: format!("Could not load tokens: {}", e),
        diagnostic_type: None,
      })
    }
  };

  let started_at = std::time::Instant::now();
  let gateway_port_open_for_startup =
    gateway_tcp_port_open(std::time::Duration::from_millis(50)).await;
  #[cfg(target_os = "macos")]
  if !gateway_port_open_for_startup && !qa_local_only_mode() {
    if let Some(grace_ms) = gateway_launch_grace_active() {
      eprintln!(
        "[clawd/service] startup-ready: gateway launch already in progress for {}ms; waiting",
        grace_ms
      );
      if !qa_direct_gateway_mode() && grace_ms > 15_000 {
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{}/{}", uid, LAUNCH_AGENT_LABEL);
        let loaded = launchctl_service_loaded(&domain, std::time::Duration::from_millis(800));
        if !loaded && launch_agent_plist_looks_current(app_handle.get_ref()) {
          eprintln!(
            "[clawd/service] startup-ready: launch grace active but no LaunchAgent is loaded; bootstrapping supervised gateway"
          );
          bootstrap_current_launch_agent_without_bootout_detached(
            "startup-ready bootstrap during missing service grace",
          );
        }
      }
    } else if let Ok(lifecycle_guard) = GATEWAY_LIFECYCLE_MUTEX.try_lock() {
      if !launch_agent_plist_looks_current(app_handle.get_ref()) {
        let rewrote = tokio::time::timeout(
          std::time::Duration::from_millis(3000),
          write_current_launch_agent_plist(app_handle.get_ref(), "startup-ready"),
        )
        .await
        .ok()
        .unwrap_or(false);
        if !rewrote {
          eprintln!(
            "[clawd/service] startup-ready: stale LaunchAgent plist rewrite did not complete before bootstrap"
          );
        }
      }
      bootstrap_current_launch_agent_detached("startup-ready bootstrap");
      drop(lifecycle_guard);
    } else {
      eprintln!(
        "[clawd/service] startup-ready: gateway lifecycle operation already in progress; waiting"
      );
      if launch_agent_plist_looks_current(app_handle.get_ref()) {
        bootstrap_current_launch_agent_without_bootout_detached(
          "startup-ready bootstrap during setup",
        );
      }
    }
  }

  #[cfg(target_os = "windows")]
  if !qa_local_only_mode()
    && !gateway_tcp_port_open(std::time::Duration::from_millis(50)).await
  {
    if GATEWAY_RESTART_IN_PROGRESS.load(Ordering::Relaxed) {
      let tracked_pid = GATEWAY_PID.load(Ordering::Relaxed);
      let stale_launch = gateway_launch_grace_active()
        .map(|elapsed| elapsed > 120_000)
        .unwrap_or(true);
      if tracked_pid == 0 && stale_launch && !gateway_startup_in_progress() {
        eprintln!(
          "[clawd/service] startup-ready: clearing stale Windows gateway startup flag and retrying"
        );
        GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
        let ah = app_handle.get_ref().clone();
        tokio::spawn(async move {
          auto_enable_if_needed(&ah).await;
        });
      } else {
        eprintln!("[clawd/service] startup-ready: Windows gateway startup already in progress");
      }
    } else {
      if let Some(grace_ms) = gateway_launch_grace_active() {
        eprintln!(
          "[clawd/service] startup-ready: Windows gateway launch already in progress for {}ms; waiting",
          grace_ms
        );
      } else {
        let ah = app_handle.get_ref().clone();
        tokio::spawn(async move {
          auto_enable_if_needed(&ah).await;
        });
      }
    }
  }

  let gateway_listening_for_startup =
    gateway_tcp_port_open(std::time::Duration::from_millis(150)).await;
  let startup_progress_for_desktop = (gateway_listening_for_startup
    && gateway_startup_in_progress())
    || gateway_post_bind_startup_in_progress()
    || gateway_runtime_deps_startup_in_progress()
    || gateway_launch_grace_active().is_some();
  let ready = if startup_progress_for_desktop {
    true
  } else {
    gateway_supervisor::wait_for_gateway_ready(&tokens.gateway_token, GATEWAY_READY_BUDGET_MS).await
  };

  let remaining_ms =
    || STARTUP_READY_BUDGET_MS.saturating_sub(started_at.elapsed().as_millis() as u64);

  let browser_ok = if ready {
    if browser_cdp_port_open(std::time::Duration::from_millis(100)).await {
      true
    } else {
      let mut probe =
        browser_control_status(&tokens.gateway_token, std::time::Duration::from_millis(500)).await;
      if probe == BrowserControlProbe::Down
        && startup_ready_browser_start_enabled()
        && remaining_ms() > 1500
      {
        BROWSER_LAST_NUDGE_MS.store(now_epoch_ms(), Ordering::Relaxed);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
          match start_openclaw_chrome_direct(app_handle.get_ref()) {
            Ok(()) => {
              for _ in 0..8 {
                if browser_cdp_port_open(std::time::Duration::from_millis(250)).await {
                  break;
                }
              }
            }
            Err(e) => {
              eprintln!(
                "[clawd/service] startup-ready direct browser launch failed: {}",
                e
              );
            }
          }
        }
        let _ = browser_control_start_direct(
          &tokens.gateway_token,
          std::time::Duration::from_millis(900),
          Some(read_embedded_browser_preference_at(app_handle.get_ref())),
        )
        .await;
        probe =
          browser_control_status(&tokens.gateway_token, std::time::Duration::from_millis(500))
            .await;
      }
      while probe != BrowserControlProbe::Ready && remaining_ms() > 1800 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        probe =
          browser_control_status(&tokens.gateway_token, std::time::Duration::from_millis(500))
            .await;
      }
      if probe == BrowserControlProbe::Ready {
        true
      } else {
        browser_control_rpc_ready(
          &tokens.gateway_token,
          std::time::Duration::from_millis(1200),
        )
        .await
      }
    }
  } else {
    false
  };

  let channels_ok = if ready && startup_progress_for_desktop {
    true
  } else if ready && remaining_ms() > 500 {
    tokio::time::timeout(
      std::time::Duration::from_millis(remaining_ms().min(1200)),
      gateway_ws::call_channel_method(
        "channels.status",
        Some(serde_json::json!({
          "probe": false,
          "timeoutMs": 800
        })),
        Some(&tokens.gateway_token),
      ),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false)
  } else {
    false
  };

  let elapsed_ms = started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
  // Startup-ready is the full launch gate. Keep gateway listening visible so
  // callers can distinguish desktop-safe startup progress from full readiness.
  let success = ready && browser_ok && channels_ok;

  HttpResponse::Ok().json(ServiceHealthResponse {
    success,
    gateway_ok: ready,
    gateway_listening: Some(ready || gateway_listening_for_startup),
    browser_ok,
    channels_ok: Some(channels_ok),
    startup_elapsed_ms: Some(elapsed_ms),
    message: if ready && browser_ok && channels_ok {
      "Gateway, browser, and channels are ready".to_string()
    } else if ready && browser_ok {
      "Gateway and browser are ready; channels are still starting up".to_string()
    } else if ready {
      "Gateway is ready; browser and channels are still starting up".to_string()
    } else {
      format!(
        "Gateway did not become ready within {}s",
        STARTUP_READY_BUDGET_MS / 1000
      )
    },
    diagnostic_type: None,
  })
}

#[derive(Debug, Deserialize)]
pub struct ServiceLogsParams {
  /// stdout | stderr
  pub stream: Option<String>,
  pub lines: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ServiceLogsResponse {
  pub success: bool,
  pub stream: String,
  pub lines: usize,
  pub text: String,
}

#[get("/api/clawd/service/logs")]
pub async fn service_logs(query: web::Query<ServiceLogsParams>) -> impl Responder {
  #[cfg(not(any(target_os = "macos", target_os = "windows")))]
  {
    return HttpResponse::NotImplemented().json(ServiceLogsResponse {
      success: false,
      stream: query.stream.clone().unwrap_or("stderr".to_string()),
      lines: query.lines.unwrap_or(200),
      text: "Service management is not implemented for this platform".to_string(),
    });
  }

  #[cfg(target_os = "windows")]
  {
    let stream = query.stream.clone().unwrap_or("stderr".to_string());
    let lines = query.lines.unwrap_or(200).min(2000);
    let path = windows_log_path(&stream);

    let mut s = String::new();
    if let Ok(mut f) = fs::File::open(&path) {
      let _ = f.read_to_string(&mut s);
    }

    let mut out_lines = s.lines().rev().take(lines).collect::<Vec<_>>();
    out_lines.reverse();

    return HttpResponse::Ok().json(ServiceLogsResponse {
      success: true,
      stream,
      lines,
      text: out_lines.join("\n"),
    });
  }

  #[cfg(target_os = "macos")]
  {
    let stream = query.stream.clone().unwrap_or("stderr".to_string());
    let lines = query.lines.unwrap_or(200).min(2000);

    let path = match stream.as_str() {
      "stdout" => gateway_stdout_log(),
      _ => gateway_stderr_log(),
    };

    let mut s = String::new();
    if let Ok(mut f) = fs::File::open(&path) {
      let _ = f.read_to_string(&mut s);
    }

    // keep last N lines
    let mut out_lines = s.lines().rev().take(lines).collect::<Vec<_>>();
    out_lines.reverse();

    HttpResponse::Ok().json(ServiceLogsResponse {
      success: true,
      stream,
      lines,
      text: out_lines.join("\n"),
    })
  }
}

fn mac_service_status_summary(
  installed: bool,
  launchctl_running: bool,
  gateway_ready: bool,
  gateway_listening: bool,
  launch_grace_ms: Option<u64>,
  qa_direct_grace_ms: Option<u64>,
  qa_direct_running: bool,
) -> (bool, String) {
  let startup_grace_ms = launch_grace_ms.or(qa_direct_grace_ms);
  let running = startup_grace_ms.is_none() && (gateway_ready || qa_direct_running);

  let message = if let Some(ms) = startup_grace_ms {
    format!("Clawdbot gateway is starting ({}ms)", ms)
  } else if running {
    "Clawdbot service is running".to_string()
  } else if gateway_listening && !gateway_ready {
    "Clawdbot gateway is listening but still completing startup".to_string()
  } else if launchctl_running {
    "Clawdbot service is registered but the gateway is not reachable".to_string()
  } else if installed {
    "Clawdbot service is installed but not running".to_string()
  } else {
    "Clawdbot service not installed".to_string()
  };

  (running, message)
}

#[get("/api/clawd/service/status")]
pub async fn service_status() -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  #[cfg(not(any(target_os = "macos", target_os = "windows")))]
  {
    return HttpResponse::NotImplemented().json(ServiceStatusResponse {
      success: false,
      installed: false,
      running: false,
      label: LAUNCH_AGENT_LABEL.to_string(),
      message: "Service management is not implemented for this platform".to_string(),
    });
  }

  #[cfg(target_os = "windows")]
  {
    // Check if the tracked process is alive, or if the gateway port is responding
    let pid = GATEWAY_PID.load(Ordering::Relaxed);
    let pid_alive = is_pid_alive(pid);

    // Fallback: check if port 18789 is open (gateway may have been started externally)
    let port_open = if !pid_alive {
      std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 18789u16)),
        std::time::Duration::from_millis(500),
      )
      .is_ok()
    } else {
      true
    };

    let running = pid_alive || port_open;

    return HttpResponse::Ok().json(ServiceStatusResponse {
      success: true,
      installed: true,
      running,
      label: LAUNCH_AGENT_LABEL.to_string(),
      message: if running {
        "Clawdbot service is running".to_string()
      } else {
        "Clawdbot service is not running".to_string()
      },
    });
  }

  #[cfg(target_os = "macos")]
  {
    let plist_path = match launch_agent_plist_path() {
      Ok(p) => p,
      Err(e) => {
        return HttpResponse::InternalServerError().json(ServiceStatusResponse {
          success: false,
          installed: false,
          running: false,
          label: LAUNCH_AGENT_LABEL.to_string(),
          message: e,
        })
      }
    };

    let installed = plist_path.exists();

    let direct_gateway_ok = gateway_reachable_or_ready(GATEWAY_LOCAL_HEALTH_TIMEOUT).await;
    let gateway_listening = if direct_gateway_ok {
      true
    } else {
      gateway_tcp_port_open(std::time::Duration::from_millis(150)).await
    };
    let port_ok = gateway_effectively_ready(
      direct_gateway_ok,
      gateway_listening,
      gateway_ready_since_last_start(),
    );

    // Best-effort fallback: `launchctl print gui/<uid>/<label>` exits 0 when loaded.
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{}/{}", uid, LAUNCH_AGENT_LABEL);
    let launchctl_running = if port_ok {
      true
    } else {
      match tokio::task::spawn_blocking(move || {
        launchctl_service_loaded(&domain, std::time::Duration::from_millis(800))
      })
      .await
      {
        Ok(running) => running,
        Err(_) => false,
      }
    };

    let launch_grace_ms = gateway_launch_grace_active();
    let qa_direct_grace_ms = qa_direct_gateway_grace_active();
    let qa_direct_running = qa_direct_gateway_mode() && qa_direct_gateway_process_active();
    let (running, message) = mac_service_status_summary(
      installed,
      launchctl_running,
      port_ok,
      gateway_listening,
      launch_grace_ms,
      qa_direct_grace_ms,
      qa_direct_running,
    );

    HttpResponse::Ok().json(ServiceStatusResponse {
      success: true,
      installed,
      running,
      label: LAUNCH_AGENT_LABEL.to_string(),
      message,
    })
  }
}

#[derive(Debug, Deserialize)]
pub struct EnableServiceRequest {
  pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct EnableServiceResponse {
  pub success: bool,
  pub enabled: bool,
  pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct SetLlmKeysRequest {
  pub groq_api_key: Option<String>,
  pub openai_api_key: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SetLlmKeysResponse {
  pub success: bool,
  pub message: String,
}

/// Mask an API key, showing only the last 4 characters: "••••••••abcd"
fn mask_key(key: &str) -> String {
  let trimmed = key.trim();
  if trimmed.len() <= 4 {
    return "••••••••".to_string();
  }
  let last4 = &trimmed[trimmed.len() - 4..];
  format!("••••••••{}", last4)
}

/// Check API key status for all providers
#[derive(Debug, Serialize)]
pub struct ApiKeyStatusResponse {
  pub success: bool,
  pub has_key: bool,
  pub message: String,
  pub model: Option<String>,
  pub active_provider: Option<String>,
  pub has_openai_key: bool,
  pub has_anthropic_key: bool,
  pub has_gemini_key: bool,
  pub has_groq_key: bool,
  pub has_xai_key: bool,
  pub has_openrouter_key: bool,
  pub has_trustedrouter_key: bool,
  pub has_gemini_cli_key: bool,
  pub openai_key_hint: Option<String>,
  pub anthropic_key_hint: Option<String>,
  pub gemini_key_hint: Option<String>,
  pub groq_key_hint: Option<String>,
  pub xai_key_hint: Option<String>,
  pub openrouter_key_hint: Option<String>,
  pub trustedrouter_key_hint: Option<String>,
  pub gemini_cli_email: Option<String>,
  // Ollama local/Cloud status. The key itself is never returned.
  pub ollama_enabled: bool,
  pub ollama_cloud_enabled: bool,
  pub ollama_cloud_key_hint: Option<String>,
  pub ollama_model: Option<String>,
  pub ollama_base_url: Option<String>,
  /// Extra providers: list of {id, env_var, has_key, key_hint}
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub extra_providers: Vec<ExtraProviderStatus>,
  /// User's preferred coding CLI: "claude", "codex", "gemini", or "opencode".
  /// Null means auto-select based on available API keys.
  pub preferred_coding_agent: Option<String>,
  // Knapsack cloud inference
  pub has_knapsack: bool,
  pub knapsack_auth_expired: bool,
  pub knapsack_email: Option<String>,
  pub knapsack_model: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExtraProviderStatus {
  pub id: String,
  pub env_var: String,
  pub has_key: bool,
  pub key_hint: Option<String>,
}

fn has_nonempty(value: Option<&String>) -> bool {
  value.map(|v| !v.trim().is_empty()).unwrap_or(false)
}

fn has_usable_knapsack_token(value: Option<&String>) -> bool {
  value
    .map(|token| token.trim())
    .filter(|token| !token.is_empty())
    .map(|token| !crate::clawd::browser::knapsack_token_is_expired(token))
    .unwrap_or(false)
}

fn has_knapsack_runtime_auth(tokens: &StoredTokens) -> bool {
  has_nonempty(tokens.knapsack_email.as_ref())
    && (has_usable_knapsack_token(tokens.knapsack_access_token.as_ref())
      || has_usable_knapsack_token(tokens.knapsack_refresh_token.as_ref()))
}

fn knapsack_auth_is_expired(tokens: &StoredTokens) -> bool {
  let has_stored_token = has_nonempty(tokens.knapsack_access_token.as_ref())
    || has_nonempty(tokens.knapsack_refresh_token.as_ref());
  has_nonempty(tokens.knapsack_email.as_ref())
    && has_stored_token
    && !has_knapsack_runtime_auth(tokens)
}

#[get("/api/clawd/service/api-key-status")]
pub async fn api_key_status(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(ApiKeyStatusResponse {
        success: false,
        has_key: false,
        message: e,
        model: None,
        active_provider: None,
        has_openai_key: false,
        has_anthropic_key: false,
        has_gemini_key: false,
        has_groq_key: false,
        has_xai_key: false,
        has_openrouter_key: false,
        has_trustedrouter_key: false,
        has_gemini_cli_key: false,
        openai_key_hint: None,
        anthropic_key_hint: None,
        gemini_key_hint: None,
        groq_key_hint: None,
        xai_key_hint: None,
        openrouter_key_hint: None,
        trustedrouter_key_hint: None,
        gemini_cli_email: None,
        ollama_enabled: false,
        ollama_cloud_enabled: false,
        ollama_cloud_key_hint: None,
        ollama_model: None,
        ollama_base_url: None,
        extra_providers: vec![],
        preferred_coding_agent: None,
        has_knapsack: false,
        knapsack_auth_expired: false,
        knapsack_email: None,
        knapsack_model: None,
      })
    }
  };

  let has_openai = tokens
    .openai_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let has_anthropic = tokens
    .anthropic_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let has_gemini = tokens
    .gemini_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let has_groq = tokens
    .groq_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let has_xai = tokens
    .xai_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let has_openrouter = tokens
    .openrouter_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let has_trustedrouter = tokens
    .trustedrouter_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false);
  let ollama_enabled = tokens.ollama_enabled.unwrap_or(false);
  let ollama_cloud_enabled = ollama_cloud_enabled(&tokens);
  let ollama_cloud_hint = tokens
    .ollama_cloud_api_key
    .as_ref()
    .filter(|key| !key.trim().is_empty())
    .map(|key| mask_key(key));
  let (has_gemini_cli, gemini_cli_email) = read_gemini_cli_auth(&app_handle);
  let has_knapsack = has_knapsack_runtime_auth(&tokens);
  let knapsack_auth_expired = knapsack_auth_is_expired(&tokens);
  let has_key = has_openai
    || has_anthropic
    || has_gemini
    || has_groq
    || has_xai
    || has_openrouter
    || has_trustedrouter
    || ollama_enabled
    || has_gemini_cli
    || has_knapsack;

  // Local-only policy overrides the cloud preference at runtime. Report the
  // effective provider so the toolbar and request selection cannot show stale
  // cloud labels while the gateway is using Ollama.
  let active_provider = if crate::privacy_mode::is_local_only() { "ollama".to_string() } else {
    tokens.active_provider.clone().unwrap_or_else(|| "openai".to_string())
  };
  let model = match active_provider.as_str() {
    "openai" => tokens.openai_model.clone(),
    "anthropic" => tokens.anthropic_model.clone(),
    "gemini" => tokens.gemini_model.clone(),
    "groq" => tokens.groq_model.clone(),
    "xai" => tokens.xai_model.clone(),
    "openrouter" => tokens.openrouter_model.clone(),
    "trustedrouter" => tokens.trustedrouter_model.clone(),
    "ollama" => tokens
      .ollama_model
      .clone()
      .or_else(|| Some("llama3.1:latest".to_string())),
    "knapsack" => tokens
      .knapsack_model
      .clone()
      .or_else(|| Some("auto".to_string())),
    _ => tokens.openai_model.clone(),
  };

  let openai_hint = tokens
    .openai_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));
  let anthropic_hint = tokens
    .anthropic_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));
  let gemini_hint = tokens
    .gemini_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));
  let groq_hint = tokens
    .groq_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));
  let xai_hint = tokens
    .xai_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));
  let openrouter_hint = tokens
    .openrouter_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));
  let trustedrouter_hint = tokens
    .trustedrouter_api_key
    .as_ref()
    .filter(|k| !k.trim().is_empty())
    .map(|k| mask_key(k));

  // Build extra provider status list
  let extra_provider_defs: &[(&str, &str)] = &[
    ("minimax", "MINIMAX_API_KEY"),
    ("zai", "ZAI_API_KEY"),
    ("huggingface", "HF_TOKEN"),
  ];
  let extra_providers: Vec<ExtraProviderStatus> = extra_provider_defs
    .iter()
    .map(|(id, env_var)| {
      let key = tokens
        .extra_provider_keys
        .as_ref()
        .and_then(|m| m.get(*env_var))
        .filter(|k| !k.trim().is_empty());
      ExtraProviderStatus {
        id: id.to_string(),
        env_var: env_var.to_string(),
        has_key: key.is_some(),
        key_hint: key.map(|k| mask_key(k)),
      }
    })
    .collect();

  HttpResponse::Ok().json(ApiKeyStatusResponse {
    success: true,
    has_key,
    message: if has_key {
      "API key is set".to_string()
    } else {
      "No API key configured".to_string()
    },
    model,
    active_provider: Some(active_provider),
    has_openai_key: has_openai,
    has_anthropic_key: has_anthropic,
    has_gemini_key: has_gemini,
    has_groq_key: has_groq,
    has_xai_key: has_xai,
    has_openrouter_key: has_openrouter,
    has_trustedrouter_key: has_trustedrouter,
    has_gemini_cli_key: has_gemini_cli,
    openai_key_hint: openai_hint,
    anthropic_key_hint: anthropic_hint,
    gemini_key_hint: gemini_hint,
    groq_key_hint: groq_hint,
    xai_key_hint: xai_hint,
    openrouter_key_hint: openrouter_hint,
    trustedrouter_key_hint: trustedrouter_hint,
    gemini_cli_email,
    ollama_enabled,
    ollama_cloud_enabled,
    ollama_cloud_key_hint: ollama_cloud_hint,
    ollama_model: tokens.ollama_model.clone(),
    ollama_base_url: tokens.ollama_base_url.clone(),
    extra_providers,
    preferred_coding_agent: tokens.preferred_coding_agent.clone(),
    has_knapsack,
    knapsack_auth_expired,
    knapsack_email: tokens.knapsack_email.clone(),
    knapsack_model: tokens.knapsack_model.clone(),
  })
}

/// Validate an API key by making a lightweight test request to the provider.
#[derive(Debug, Deserialize)]
pub struct ValidateApiKeyRequest {
  pub key: String,
  /// "openai", "anthropic", "gemini", "groq", or "xai"
  pub provider: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ValidateApiKeyResponse {
  pub success: bool,
  pub valid: bool,
  pub message: String,
}

#[post("/api/clawd/service/validate-api-key")]
pub async fn validate_api_key(payload: web::Json<ValidateApiKeyRequest>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let key = payload.key.trim().to_string();
  if key.is_empty() {
    return HttpResponse::BadRequest().json(ValidateApiKeyResponse {
      success: false,
      valid: false,
      message: "API key cannot be empty".to_string(),
    });
  }

  let provider = payload
    .provider
    .as_deref()
    .unwrap_or("openai")
    .to_lowercase();
  let mut client_builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10));
  if provider == "trustedrouter" {
    client_builder = client_builder.http1_only();
  }
  let client = client_builder.build().unwrap_or_default();

  let result = match provider.as_str() {
    "anthropic" => {
      // Use the messages API with max_tokens=1 for a minimal validation call
      client
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", &key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-haiku-4-5-20251001","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
    }
    "gemini" => {
      // List models endpoint to validate the key
      let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models?key={}",
        key
      );
      client.get(&url).send().await
    }
    "groq" => {
      client
        .get("https://api.groq.com/openai/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
    "xai" => {
      client
        .get("https://api.x.ai/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
    "minimax" => {
      // MiniMax uses Anthropic-messages-compatible endpoint
      client
        .get("https://api.minimax.io/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
    "zai" => {
      // ZAI/GLM uses Anthropic-messages-compatible endpoint
      client
        .get("https://api.synthetic.new/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
    "openrouter" => {
      // OpenRouter: list models to validate key
      client
        .get("https://openrouter.ai/api/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
    "trustedrouter" => {
      // TrustedRouter: OpenAI-compatible models endpoint.
      client
        .get("https://api.trustedrouter.com/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
    "huggingface" => {
      // Hugging Face: validate with whoami endpoint
      client
        .get("https://huggingface.co/api/whoami-v2")
        .bearer_auth(&key)
        .send()
        .await
    }
    _ => {
      // OpenAI: list models
      client
        .get("https://api.openai.com/v1/models")
        .bearer_auth(&key)
        .send()
        .await
    }
  };

  match result {
    Ok(resp) => {
      let status = resp.status();
      if status.is_success() {
        HttpResponse::Ok().json(ValidateApiKeyResponse {
          success: true,
          valid: true,
          message: "API key is valid".to_string(),
        })
      } else if status.as_u16() == 401 || status.as_u16() == 403 {
        HttpResponse::Ok().json(ValidateApiKeyResponse {
          success: true,
          valid: false,
          message: "Invalid API key".to_string(),
        })
      } else {
        let body = resp.text().await.unwrap_or_default();
        HttpResponse::Ok().json(ValidateApiKeyResponse {
          success: true,
          valid: false,
          message: format!("Provider returned error ({}): {}", status.as_u16(), body),
        })
      }
    }
    Err(e) => HttpResponse::Ok().json(ValidateApiKeyResponse {
      success: true,
      valid: false,
      message: format!("Could not reach provider: {}", e),
    }),
  }
}

/// Validate that a string looks like a real API key (not markdown, prose, or garbage).
/// Returns `Ok(())` if valid, or `Err(message)` with a human-readable reason.
fn validate_api_key_format(key: &str) -> Result<(), String> {
  // API keys should be printable ASCII only
  if key.bytes().any(|b| b < 0x20 || b > 0x7e) {
    return Err("API key contains invalid characters. Keys should be printable ASCII only.".into());
  }
  // API keys are typically under 256 characters; 693 chars of markdown is not a key
  if key.len() > 256 {
    return Err(format!(
      "API key is too long ({} characters). Please paste only the key, not documentation.",
      key.len()
    ));
  }
  // Reject strings that look like markdown or prose (start with heading, bullet, etc.)
  let lower = key.trim_start();
  if lower.starts_with('#') || lower.starts_with("* ") || lower.starts_with("- ") {
    return Err("This looks like markdown or documentation text, not an API key.".into());
  }
  // Reject if it contains spaces (API keys never contain spaces)
  if key.contains(' ') {
    return Err("API key contains spaces. Please paste only the key value.".into());
  }
  Ok(())
}

/// Set API key for any provider (OpenAI, Anthropic, Gemini, OpenRouter, TrustedRouter, or extra providers)
#[derive(Debug, Deserialize)]
pub struct SetApiKeyRequest {
  #[serde(default)]
  pub key: String,
  pub model: Option<String>,
  /// "openai" (default), "anthropic", "gemini", "groq", "openrouter", "trustedrouter", "minimax", "zai", "huggingface"
  pub provider: Option<String>,
  /// For extra providers: the environment variable name to store the key under.
  /// e.g. "MINIMAX_API_KEY", "ZAI_API_KEY", "HF_TOKEN"
  pub env_var: Option<String>,
  /// Preferred coding CLI agent: "claude", "codex", "antigravity", "gemini", or "opencode".
  /// When provided alongside or without a key change, updates the stored preference.
  pub preferred_coding_agent: Option<String>,
  /// A Desktop privacy switch waits for inference, not unrelated messaging channels.
  #[serde(default)]
  pub inference_only: bool,
}

#[derive(Debug, Serialize)]
pub struct SetApiKeyResponse {
  pub success: bool,
  pub message: String,
}

fn normalize_coding_agent(agent: &str) -> Option<String> {
  let agent = agent.trim().to_lowercase();
  if [
    "claude",
    "codex",
    "antigravity",
    "agy",
    "gemini",
    "grok",
    "opencode",
  ]
  .contains(&agent.as_str())
  {
    if agent == "agy" {
      return Some("antigravity".to_string());
    }
    Some(agent)
  } else {
    None
  }
}

#[post("/api/clawd/service/set-api-key")]
pub async fn set_api_key(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<SetApiKeyRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(SetApiKeyResponse {
        success: false,
        message: e,
      })
    }
  };

  let key = payload.key.trim().to_string();
  let provider = payload
    .provider
    .as_deref()
    .unwrap_or("openai")
    .to_lowercase();

  if provider == "openai"
    && payload
      .model
      .as_deref()
      .is_some_and(is_unsupported_desktop_openai_model)
  {
    return HttpResponse::BadRequest().json(SetApiKeyResponse {
      success: false,
      message: "GPT-6.1 is not supported by this Desktop route yet. Choose a supported OpenAI model.".to_string(),
    });
  }

  if key.is_empty() && payload.model.is_none() && payload.env_var.is_none() {
    if let Some(agent) = &payload.preferred_coding_agent {
      tokens.preferred_coding_agent = normalize_coding_agent(agent);
      match &tokens.preferred_coding_agent {
        Some(agent) => std::env::set_var("KNAPSACK_CODING_AGENT", agent),
        None => std::env::remove_var("KNAPSACK_CODING_AGENT"),
      }
      if let Err(e) = save_tokens(&app_handle, &tokens) {
        return HttpResponse::InternalServerError().json(SetApiKeyResponse {
          success: false,
          message: e,
        });
      }
      return HttpResponse::Ok().json(SetApiKeyResponse {
        success: true,
        message: "Coding agent preference saved".to_string(),
      });
    }
  }

  if let Err(message) =
    crate::privacy_mode::validate_inference(&provider, tokens.ollama_base_url.as_deref())
  {
    return HttpResponse::Forbidden().json(SetApiKeyResponse {
      success: false,
      message,
    });
  }

  if key.is_empty() && payload.model.is_none() && payload.env_var.is_none() {
    if let Some(agent) = &payload.preferred_coding_agent {
      tokens.preferred_coding_agent = normalize_coding_agent(agent);
      match &tokens.preferred_coding_agent {
        Some(agent) => std::env::set_var("KNAPSACK_CODING_AGENT", agent),
        None => std::env::remove_var("KNAPSACK_CODING_AGENT"),
      }
      if let Err(e) = save_tokens(&app_handle, &tokens) {
        return HttpResponse::InternalServerError().json(SetApiKeyResponse {
          success: false,
          message: e,
        });
      }
      return HttpResponse::Ok().json(SetApiKeyResponse {
        success: true,
        message: "Coding agent preference saved".to_string(),
      });
    }
  }

  // Validate key format before storing (skip for ollama and knapsack which don't use API keys)
  if !key.is_empty() && provider != "ollama" && provider != "knapsack" {
    if let Err(msg) = validate_api_key_format(&key) {
      return HttpResponse::BadRequest().json(SetApiKeyResponse {
        success: false,
        message: msg,
      });
    }
  }

  // If no key provided, allow switching to a provider that already has a saved key
  if key.is_empty() {
    let has_existing = match provider.as_str() {
      "anthropic" => tokens
        .anthropic_api_key
        .as_ref()
        .map_or(false, |k| !k.is_empty()),
      "gemini" => tokens
        .gemini_api_key
        .as_ref()
        .map_or(false, |k| !k.is_empty()),
      "groq" => tokens
        .groq_api_key
        .as_ref()
        .map_or(false, |k| !k.is_empty()),
      "xai" => tokens.xai_api_key.as_ref().map_or(false, |k| !k.is_empty()),
      "openrouter" => tokens
        .openrouter_api_key
        .as_ref()
        .map_or(false, |k| !k.is_empty()),
      "trustedrouter" => tokens
        .trustedrouter_api_key
        .as_ref()
        .map_or(false, |k| !k.is_empty()),
      "ollama" => true,
      "knapsack" => tokens
        .knapsack_email
        .as_ref()
        .map_or(false, |e| !e.is_empty()),
      _ => tokens
        .openai_api_key
        .as_ref()
        .map_or(false, |k| !k.is_empty()),
    };
    if !has_existing {
      return HttpResponse::BadRequest().json(SetApiKeyResponse {
        success: false,
        message: "API key cannot be empty".to_string(),
      });
    }
    // Switch active provider and update model only
    tokens.active_provider = Some(provider.clone());
    if let Some(model) = &payload.model {
      match provider.as_str() {
        "anthropic" => {
          tokens.anthropic_model = Some(normalize_provider_model("anthropic", model));
        }
        "gemini" => {
          tokens.gemini_model = Some(normalize_provider_model("gemini", model));
        }
        "groq" => {
          tokens.groq_model = Some(normalize_provider_model("groq", model));
        }
        "xai" => {
          tokens.xai_model = Some(normalize_provider_model("xai", model));
        }
        "openrouter" => {
          tokens.openrouter_model = Some(normalize_provider_model("openrouter", model));
        }
        "trustedrouter" => {
          tokens.trustedrouter_model = Some(model.trim().to_string());
        }
        "ollama" => {
          tokens.ollama_model = Some(normalize_provider_model("ollama", model));
        }
        "knapsack" => {
          tokens.knapsack_model = Some(normalize_provider_model("knapsack", model));
        }
        _ => {
          tokens.openai_model = Some(normalize_provider_model("openai", model));
        }
      }
    }
    let provider_name = match provider.as_str() {
      "anthropic" => "Anthropic",
      "gemini" => "Gemini",
      "groq" => "Groq",
      "xai" => "Grok (xAI)",
      "openrouter" => "OpenRouter",
      "trustedrouter" => "TrustedRouter",
      "ollama" => "Ollama",
      "knapsack" => "Knapsack",
      _ => "OpenAI",
    };
    if let Err(e) = save_tokens(&app_handle, &tokens) {
      return HttpResponse::InternalServerError().json(SetApiKeyResponse {
        success: false,
        message: e,
      });
    }
    // Propagate env vars for the switched provider
    if let Some(p) = &tokens.active_provider {
      std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", p);
    }
    if let Some(k) = &tokens.openai_api_key {
      std::env::set_var("OPENAI_API_KEY", k);
    }
    if let Some(k) = &tokens.anthropic_api_key {
      std::env::set_var("ANTHROPIC_API_KEY", k);
    }
    if let Some(k) = &tokens.gemini_api_key {
      std::env::set_var("GEMINI_API_KEY", k);
      std::env::set_var("GOOGLE_API_KEY", k);
    }
    if let Some(m) = &tokens.openai_model {
      std::env::set_var("KNAPSACK_OPENAI_MODEL", m);
    }
    if let Some(m) = &tokens.anthropic_model {
      std::env::set_var("KNAPSACK_ANTHROPIC_MODEL", m);
    }
    if let Some(m) = &tokens.gemini_model {
      std::env::set_var("KNAPSACK_GEMINI_MODEL", m);
    }
    if let Some(m) = &tokens.groq_model {
      std::env::set_var("KNAPSACK_GROQ_MODEL", m);
    }
    if let Some(m) = &tokens.xai_model {
      std::env::set_var("KNAPSACK_XAI_MODEL", m);
    }
    if let Some(m) = &tokens.openrouter_model {
      std::env::set_var("KNAPSACK_OPENROUTER_MODEL", m);
    }
    if let Some(m) = &tokens.trustedrouter_model {
      std::env::set_var("KNAPSACK_TRUSTEDROUTER_MODEL", m);
    }
    if let Some(k) = &tokens.groq_api_key {
      std::env::set_var("GROQ_API_KEY", k);
    }
    if let Some(k) = &tokens.xai_api_key {
      std::env::set_var("XAI_API_KEY", k);
    }
    if let Some(k) = &tokens.openrouter_api_key {
      let k = k.trim();
      if !k.is_empty() && validate_api_key_format(k).is_ok() {
        std::env::set_var("OPENROUTER_API_KEY", k);
      } else if !k.is_empty() {
        eprintln!("[clawd/service] WARNING: stored OPENROUTER_API_KEY looks malformed, skipping propagation. Please re-enter your key in Settings.");
      }
    }
    if let Some(k) = &tokens.trustedrouter_api_key {
      let k = k.trim();
      if !k.is_empty() && validate_api_key_format(k).is_ok() {
        std::env::set_var("TRUSTEDROUTER_API_KEY", k);
      } else if !k.is_empty() {
        eprintln!("[clawd/service] WARNING: stored TRUSTEDROUTER_API_KEY looks malformed, skipping propagation. Please re-enter your key in Settings.");
      }
    }
    // Ollama env vars: only set when Ollama is the active provider.
    // When switching AWAY from Ollama, clear the env vars so the gateway's
    // provider discovery won't pick up a stale Ollama provider.
    if provider == "ollama" && tokens.ollama_enabled.unwrap_or(false) {
      propagate_ollama_env(&tokens);
    } else if provider != "ollama" {
      std::env::remove_var("OLLAMA_API_KEY");
      std::env::remove_var("KNAPSACK_OLLAMA_MODEL");
      std::env::remove_var("OLLAMA_HOST");
    }
    // Propagate Knapsack inference settings
    if provider == "knapsack" {
      if let Some(e) = &tokens.knapsack_email {
        std::env::set_var("KNAPSACK_USER_EMAIL", e);
      }
      if let Some(token) = &tokens.knapsack_access_token {
        std::env::set_var("KNAPSACK_ACCESS_TOKEN", token);
      }
      if let Some(token) = &tokens.knapsack_refresh_token {
        std::env::set_var("KNAPSACK_REFRESH_TOKEN", token);
      }
      if let Some(m) = &tokens.knapsack_model {
        std::env::set_var("KNAPSACK_KNAPSACK_MODEL", m);
      }
    }

    // Update agents.defaults.model in the config file so the gateway uses
    // the correct model on restart.  Without this, a stale model (e.g.
    // ollama/deepseek-r1:8b) persists in openclaw.json even after the user
    // switches providers via the toolbar (no-key switch path).
    let config_path = app_clawdbot_home(&app_handle).join("openclaw.json");
    if let Ok(cfg_str) = fs::read_to_string(&config_path) {
      if let Ok(mut cfg_val) = serde_json::from_str::<serde_json::Value>(&cfg_str) {
        let model_cfg = crate::clawd::gateway_client::build_model_config();
        let model = crate::clawd::gateway_client::resolve_default_model();
        let agents = cfg_val
          .as_object_mut()
          .unwrap()
          .entry("agents")
          .or_insert_with(|| serde_json::json!({}));
        let mut empty_map = serde_json::Map::new();
        let defaults = agents
          .as_object_mut()
          .unwrap_or(&mut empty_map)
          .entry("defaults")
          .or_insert_with(|| serde_json::json!({}));
        defaults.as_object_mut().map(|d| {
          d.insert("model".to_string(), model_cfg);
        });
        if let Ok(json) = serde_json::to_string_pretty(&cfg_val) {
          let _ = fs::write(&config_path, json);
          harden_file_permissions(&config_path);
          eprintln!("[clawd/service] Updated agents.defaults.model to '{}' in config file (provider switch)", model);
        }
      }
    }

    // Provider switch requires a full gateway restart — a config.patch only
    // updates the default model but does NOT re-run provider discovery, so
    // the old provider (e.g. Ollama) stays in the catalog and the gateway
    // keeps routing requests through it.
    let switch_model = crate::clawd::gateway_client::resolve_default_model();
    eprintln!(
      "[clawd/service] Provider switch to '{}' (model: {}) — restarting gateway for provider re-discovery",
      provider, switch_model
    );
    if qa_local_only_mode() {
      return HttpResponse::Ok().json(SetApiKeyResponse {
        success: true,
        message: format!(
          "Switched to {}. Gateway remains disabled for local-only QA.",
          provider_name
        ),
      });
    }
    crate::clawd::gateway_client::invalidate();
    #[cfg(target_os = "windows")]
    {
      kill_process_on_port(18789);
    }
    #[cfg(target_os = "macos")]
    {
      if let Ok(plist_path) = launch_agent_plist_path() {
        regenerate_macos_plist_with_current_env(&plist_path);
        let qa_direct = qa_direct_gateway_mode();
        if qa_direct {
          mark_gateway_self_heal_started();
          kill_process_on_port(18789);
          eprintln!(
            "[clawd/service] Provider switch to '{}' requested a QA direct gateway restart",
            provider
          );
        }
        if should_restart_gateway_via_launchd(qa_direct, qa_local_only_mode()) {
          let uid = unsafe { libc::getuid() };
          let domain = format!("gui/{}", uid);
          let _ = std::process::Command::new("launchctl")
            .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
            .status();
          std::thread::sleep(std::time::Duration::from_millis(500));
          let _ = std::process::Command::new("launchctl")
            .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
            .status();
          let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
          launchctl_kickstart_with_timeout(&service, "provider switch kickstart");
        }
      }
    }
    let (gateway_ready, channel_ready, fallback_ready) = if payload.inference_only {
      // Do not treat an open port as route readiness or wait on Slack/other channels.
      let ready = crate::clawd::gateway_supervisor::wait_for_gateway_ready(
        &tokens.gateway_token,
        PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS,
      ).await;
      (ready, true, false)
    } else {
      gateway_ready_with_fallback(
        &tokens.gateway_token,
        PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS,
        PROVIDER_RESTART_CHANNEL_READY_BUDGET_MS,
      ).await
    };
    if !gateway_ready {
      return HttpResponse::ServiceUnavailable().json(SetApiKeyResponse {
        success: false,
        message: format!(
          "Provider switched, but gateway did not become ready within {}s",
          PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS / 1000
        ),
      });
    }
    if !channel_ready {
      eprintln!(
        "[clawd/service] Provider switch to '{}' completed, but channels were not confirmed ready within 120s",
        provider
      );
      if fallback_ready {
        return HttpResponse::Ok().json(SetApiKeyResponse {
          success: true,
          message: format!(
            "Switched to {}. Gateway is still warming up and channels may take a moment to reconnect.",
            provider_name
          ),
        });
      }
    }
    return HttpResponse::Ok().json(SetApiKeyResponse {
      success: true,
      message: format!("Switched to {}", provider_name),
    });
  }

  let provider_name = match provider.as_str() {
    "anthropic" => {
      tokens.anthropic_api_key = Some(key);
      tokens.active_provider = Some("anthropic".to_string());
      if let Some(model) = &payload.model {
        tokens.anthropic_model = Some(normalize_provider_model("anthropic", model));
      }
      "Anthropic"
    }
    "gemini" => {
      tokens.gemini_api_key = Some(key);
      tokens.active_provider = Some("gemini".to_string());
      if let Some(model) = &payload.model {
        tokens.gemini_model = Some(normalize_provider_model("gemini", model));
      }
      "Gemini"
    }
    "groq" => {
      tokens.groq_api_key = Some(key);
      tokens.active_provider = Some("groq".to_string());
      if let Some(model) = &payload.model {
        tokens.groq_model = Some(normalize_provider_model("groq", model));
      }
      "Groq"
    }
    "xai" => {
      tokens.xai_api_key = Some(key);
      tokens.active_provider = Some("xai".to_string());
      if let Some(model) = &payload.model {
        tokens.xai_model = Some(normalize_provider_model("xai", model));
      }
      "Grok (xAI)"
    }
    "openrouter" => {
      tokens.openrouter_api_key = Some(key);
      tokens.active_provider = Some("openrouter".to_string());
      if let Some(model) = &payload.model {
        tokens.openrouter_model = Some(normalize_provider_model("openrouter", model));
      }
      "OpenRouter"
    }
    "trustedrouter" => {
      tokens.trustedrouter_api_key = Some(key);
      tokens.active_provider = Some("trustedrouter".to_string());
      if let Some(model) = &payload.model {
        tokens.trustedrouter_model = Some(model.trim().to_string());
      }
      "TrustedRouter"
    }
    "ollama" => {
      // Ollama doesn't need a real API key — just enable it and store settings
      tokens.ollama_enabled = Some(true);
      tokens.active_provider = Some("ollama".to_string());
      if let Some(model) = &payload.model {
        tokens.ollama_model = Some(normalize_provider_model("ollama", model));
      }
      "Ollama"
    }
    "knapsack" => {
      // Knapsack cloud inference: key field carries the user's email (no API key needed)
      tokens.knapsack_email = Some(key);
      tokens.active_provider = Some("knapsack".to_string());
      if let Some(model) = &payload.model {
        tokens.knapsack_model = Some(normalize_provider_model("knapsack", model));
      }
      "Knapsack"
    }
    "minimax" | "zai" | "huggingface" => {
      // Extra providers: store key in extra_provider_keys map.
      // Determine the env var name from the request or derive from provider.
      let env_var = payload
        .env_var
        .clone()
        .unwrap_or_else(|| match provider.as_str() {
          "minimax" => "MINIMAX_API_KEY".to_string(),
          "zai" => "ZAI_API_KEY".to_string(),
          "huggingface" => "HF_TOKEN".to_string(),
          _ => format!("{}_API_KEY", provider.to_uppercase()),
        });
      if !is_allowed_extra_env_var(&env_var) {
        return HttpResponse::BadRequest().json(SetApiKeyResponse {
          success: false,
          message: format!("Environment variable {} is not allowed", env_var),
        });
      }
      let extra = tokens
        .extra_provider_keys
        .get_or_insert_with(std::collections::HashMap::new);
      extra.insert(env_var.clone(), key);
      // Don't change active_provider — these are supplementary to the main 4.
      match provider.as_str() {
        "minimax" => "MiniMax",
        "zai" => "ZAI (GLM)",
        "huggingface" => "Hugging Face",
        _ => "Extra Provider",
      }
    }
    _ => {
      tokens.openai_api_key = Some(key);
      tokens.active_provider = Some("openai".to_string());
      // Save model if provided, default to gpt-5.4
      if let Some(model) = &payload.model {
        tokens.openai_model = Some(normalize_provider_model("openai", model));
      }
      "OpenAI"
    }
  };

  // Persist coding agent preference if provided ("claude", "codex", "gemini", or "opencode")
  if let Some(agent) = &payload.preferred_coding_agent {
    if let Some(agent) = normalize_coding_agent(agent) {
      tokens.preferred_coding_agent = Some(agent.clone());
      std::env::set_var("KNAPSACK_CODING_AGENT", &agent);
    }
  }

  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError().json(SetApiKeyResponse {
      success: false,
      message: e,
    });
  }

  // Propagate saved keys as env vars for in-process consumers (notetaker, transcription).
  if let Some(k) = &tokens.groq_api_key {
    std::env::set_var("GROQ_API_KEY", k);
  }
  if let Some(k) = &tokens.xai_api_key {
    std::env::set_var("XAI_API_KEY", k);
  }
  if let Some(k) = &tokens.openai_api_key {
    std::env::set_var("OPENAI_API_KEY", k);
  }
  if let Some(k) = &tokens.anthropic_api_key {
    std::env::set_var("ANTHROPIC_API_KEY", k);
  }
  if let Some(k) = &tokens.gemini_api_key {
    std::env::set_var("GEMINI_API_KEY", k);
    std::env::set_var("GOOGLE_API_KEY", k);
  }
  if let Some(k) = &tokens.openrouter_api_key {
    let k = k.trim();
    if !k.is_empty() && validate_api_key_format(k).is_ok() {
      eprintln!(
        "[clawd/service] set-api-key: propagating OPENROUTER_API_KEY len={}",
        k.len()
      );
      std::env::set_var("OPENROUTER_API_KEY", k);
    } else if !k.is_empty() {
      eprintln!("[clawd/service] WARNING: stored OPENROUTER_API_KEY looks malformed (len={}), skipping propagation. Please re-enter your key in Settings.", k.len());
    }
  }
  if let Some(k) = &tokens.trustedrouter_api_key {
    let k = k.trim();
    if !k.is_empty() && validate_api_key_format(k).is_ok() {
      eprintln!(
        "[clawd/service] set-api-key: propagating TRUSTEDROUTER_API_KEY len={}",
        k.len()
      );
      std::env::set_var("TRUSTEDROUTER_API_KEY", k);
    } else if !k.is_empty() {
      eprintln!("[clawd/service] WARNING: stored TRUSTEDROUTER_API_KEY looks malformed (len={}), skipping propagation. Please re-enter your key in Settings.", k.len());
    }
  }
  if let Some(p) = &tokens.active_provider {
    std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", p);
  }
  if let Some(m) = &tokens.openai_model {
    std::env::set_var("KNAPSACK_OPENAI_MODEL", m);
  }
  if let Some(m) = &tokens.anthropic_model {
    std::env::set_var("KNAPSACK_ANTHROPIC_MODEL", m);
  }
  if let Some(m) = &tokens.gemini_model {
    std::env::set_var("KNAPSACK_GEMINI_MODEL", m);
  }
  if let Some(m) = &tokens.groq_model {
    std::env::set_var("KNAPSACK_GROQ_MODEL", m);
  }
  if let Some(m) = &tokens.xai_model {
    std::env::set_var("KNAPSACK_XAI_MODEL", m);
  }
  if let Some(m) = &tokens.openrouter_model {
    std::env::set_var("KNAPSACK_OPENROUTER_MODEL", m);
  }
  if let Some(m) = &tokens.trustedrouter_model {
    std::env::set_var("KNAPSACK_TRUSTEDROUTER_MODEL", m);
  }
  // Propagate Ollama settings — only when Ollama is the active provider.
  // When switching away, clear the env vars so the gateway won't discover
  // a stale Ollama provider on restart.
  if provider == "ollama" && tokens.ollama_enabled.unwrap_or(false) {
    propagate_ollama_env(&tokens);
  } else if provider != "ollama" {
    std::env::remove_var("OLLAMA_API_KEY");
    std::env::remove_var("KNAPSACK_OLLAMA_MODEL");
    std::env::remove_var("OLLAMA_HOST");
  }
  // Propagate Knapsack cloud inference settings
  if provider == "knapsack" {
    if let Some(e) = &tokens.knapsack_email {
      std::env::set_var("KNAPSACK_USER_EMAIL", e);
    }
    if let Some(token) = &tokens.knapsack_access_token {
      std::env::set_var("KNAPSACK_ACCESS_TOKEN", token);
    }
    if let Some(token) = &tokens.knapsack_refresh_token {
      std::env::set_var("KNAPSACK_REFRESH_TOKEN", token);
    }
    if let Some(m) = &tokens.knapsack_model {
      std::env::set_var("KNAPSACK_KNAPSACK_MODEL", m);
    }
  }
  if let Some(extra) = &tokens.extra_provider_keys {
    for (env_var, key) in extra {
      if is_allowed_extra_env_var(env_var) && !key.trim().is_empty() {
        std::env::set_var(env_var, key.trim());
      }
    }
  }

  // Update agents.defaults.model in the config file so the gateway uses
  // the correct model on restart.  Without this, a stale model (e.g.
  // ollama/llama3.2) persists in openclaw.json even after the user
  // switches to Claude or another provider, causing orphaned messages
  // when the gateway tries the wrong model.
  let config_path = app_clawdbot_home(&app_handle).join("openclaw.json");
  if let Ok(cfg_str) = fs::read_to_string(&config_path) {
    if let Ok(mut cfg_val) = serde_json::from_str::<serde_json::Value>(&cfg_str) {
      let model = crate::clawd::gateway_client::resolve_default_model();
      let model_cfg = crate::clawd::gateway_client::build_model_config();
      let agents = cfg_val
        .as_object_mut()
        .unwrap()
        .entry("agents")
        .or_insert_with(|| serde_json::json!({}));
      let mut empty_map = serde_json::Map::new();
      let defaults = agents
        .as_object_mut()
        .unwrap_or(&mut empty_map)
        .entry("defaults")
        .or_insert_with(|| serde_json::json!({}));
      defaults.as_object_mut().map(|d| {
        d.insert("model".to_string(), model_cfg);
      });
      if let Ok(json) = serde_json::to_string_pretty(&cfg_val) {
        let _ = fs::write(&config_path, json);
        harden_file_permissions(&config_path);
        eprintln!(
          "[clawd/service] Updated agents.defaults.model to '{}' in config file",
          model
        );
      }
    }
  }

  // Restart the gateway so provider discovery runs with updated env vars.
  // A config.patch alone only updates the default model but doesn't re-run
  // provider discovery — the old provider stays in the catalog.
  let model_for_gateway = crate::clawd::gateway_client::resolve_default_model();
  eprintln!(
    "[clawd/service] API key saved for '{}' (model: {}) — restarting gateway for provider re-discovery",
    provider, model_for_gateway
  );
  if qa_local_only_mode() {
    return HttpResponse::Ok().json(SetApiKeyResponse {
      success: true,
      message: format!(
        "{} API key saved. Gateway remains disabled for local-only QA.",
        provider_name
      ),
    });
  }
  crate::clawd::gateway_client::invalidate();
  #[cfg(target_os = "windows")]
  {
    kill_process_on_port(18789);
  }
  #[cfg(target_os = "macos")]
  {
    if let Ok(plist_path) = launch_agent_plist_path() {
      // Regenerate the plist with the new key baked in, then do a full restart
      // so the gateway picks up the updated env vars.  Just bootout + relying on
      // the health-check is not enough because the health-check uses kickstart
      // which re-uses the old (stale) plist.
      regenerate_macos_plist_with_current_env(&plist_path);
      let qa_direct = qa_direct_gateway_mode();
      if should_restart_gateway_via_launchd(qa_direct, qa_local_only_mode()) {
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{}", uid);
        let _ = std::process::Command::new("launchctl")
          .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
          .status();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let _ = std::process::Command::new("launchctl")
          .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
          .status();
        let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
        launchctl_kickstart_with_timeout(&service, "api key restart kickstart");
      } else {
        mark_gateway_self_heal_started();
        kill_process_on_port(18789);
        eprintln!("[clawd/service] API key update requested a QA direct gateway restart");
      }
    }
  }

  let (gateway_ready, channel_ready, fallback_ready) = gateway_ready_with_fallback(
    &tokens.gateway_token,
    PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS,
    PROVIDER_RESTART_CHANNEL_READY_BUDGET_MS,
  )
  .await;
  if !gateway_ready {
    return HttpResponse::ServiceUnavailable().json(SetApiKeyResponse {
      success: false,
      message: format!(
        "API key saved, but gateway did not become ready within {}s",
        PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS / 1000
      ),
    });
  }
  if !channel_ready {
    eprintln!(
      "[clawd/service] API key saved for '{}' but channels were not confirmed ready within 120s",
      provider
    );
    if fallback_ready {
      return HttpResponse::Ok().json(SetApiKeyResponse {
        success: true,
        message: format!(
          "{} API key saved. Gateway is still warming up and channels may take a moment to reconnect.",
          provider_name
        ),
      });
    }
  }

  HttpResponse::Ok().json(SetApiKeyResponse {
    success: true,
    message: format!("{} API key saved successfully", provider_name),
  })
}

/// The Snowflake identity broker's HMAC signing secret — a single shared
/// value the Scout/broker team provides, not something generated locally.
/// Saved through the same `tokens.json` (0600) path as provider API keys,
/// but kept as its own small endpoint rather than folded into
/// `set_api_key`/`SetApiKeyRequest`, since it isn't an LLM provider key and
/// has none of that endpoint's provider-switching logic.
#[derive(Debug, Deserialize)]
pub struct SetSessionCapabilitySecretRequest {
  #[serde(default)]
  pub secret: String,
}

#[derive(Debug, Serialize)]
pub struct SetSessionCapabilitySecretResponse {
  pub success: bool,
  pub message: String,
}

#[post("/api/clawd/service/set-session-capability-secret")]
pub async fn set_session_capability_secret(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<SetSessionCapabilitySecretRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(SetSessionCapabilitySecretResponse {
        success: false,
        message: e,
      })
    }
  };

  let secret = payload.secret.trim().to_string();
  tokens.session_capability_secret = if secret.is_empty() {
    None
  } else {
    Some(secret)
  };

  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError().json(SetSessionCapabilitySecretResponse {
      success: false,
      message: e,
    });
  }

  HttpResponse::Ok().json(SetSessionCapabilitySecretResponse {
    success: true,
    message: if tokens.session_capability_secret.is_some() {
      "Snowflake broker secret saved".to_string()
    } else {
      "Snowflake broker secret cleared".to_string()
    },
  })
}

#[derive(Debug, Serialize)]
pub struct SessionCapabilitySecretStatusResponse {
  pub success: bool,
  /// Never the secret itself — just whether one is on file, so the Settings
  /// UI can show "configured" without ever displaying or re-transmitting it.
  pub configured: bool,
}

#[get("/api/clawd/service/session-capability-secret-status")]
pub async fn session_capability_secret_status(
  app_handle: web::Data<tauri::AppHandle>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(_) => {
      return HttpResponse::Ok().json(SessionCapabilitySecretStatusResponse {
        success: true,
        configured: false,
      })
    }
  };
  HttpResponse::Ok().json(SessionCapabilitySecretStatusResponse {
    success: true,
    configured: tokens
      .session_capability_secret
      .as_ref()
      .is_some_and(|s| !s.is_empty()),
  })
}

/// Remove an extra provider key.
#[derive(Debug, Deserialize)]
pub struct DeleteExtraProviderKeyRequest {
  pub env_var: String,
}

#[post("/api/clawd/service/delete-extra-provider-key")]
pub async fn delete_extra_provider_key(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<DeleteExtraProviderKeyRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(SetApiKeyResponse {
        success: false,
        message: e,
      })
    }
  };

  let env_var = payload.env_var.trim();
  if !is_allowed_extra_env_var(env_var) {
    return HttpResponse::BadRequest().json(SetApiKeyResponse {
      success: false,
      message: format!("Environment variable {} is not allowed", env_var),
    });
  }

  if let Some(extra) = tokens.extra_provider_keys.as_mut() {
    extra.remove(env_var);
  }
  std::env::remove_var(env_var);

  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError().json(SetApiKeyResponse {
      success: false,
      message: e,
    });
  }

  HttpResponse::Ok().json(SetApiKeyResponse {
    success: true,
    message: format!("Removed {}", env_var),
  })
}

// ── Ollama local and Cloud endpoints ───────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct OllamaStatusResponse {
  pub running: bool,
  pub base_url: String,
}

#[derive(Debug, Deserialize)]
pub struct OllamaRuntimeQuery {
  #[serde(default)]
  pub cloud: bool,
}

fn local_ollama_base_url(tokens: Option<&StoredTokens>) -> String {
  if crate::privacy_mode::is_enabled() {
    return OLLAMA_LOCAL_BASE_URL.to_string();
  }
  tokens
    .and_then(|tokens| tokens.ollama_base_url.as_deref())
    .map(str::trim)
    .filter(|url| !url.is_empty() && *url != OLLAMA_CLOUD_BASE_URL)
    .unwrap_or(OLLAMA_LOCAL_BASE_URL)
    .to_string()
}

/// Check whether the configured Ollama runtime is reachable.
#[get("/api/knapsack/ollama/status")]
pub async fn ollama_status(
  app_handle: web::Data<tauri::AppHandle>,
  query: web::Query<OllamaRuntimeQuery>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  let tokens = load_or_create_tokens(&app_handle).ok();
  let base_url = if query.cloud {
    OLLAMA_CLOUD_BASE_URL.to_string()
  } else {
    local_ollama_base_url(tokens.as_ref())
  };

  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(3))
    .build()
    .unwrap_or_default();

  let mut request = client.get(format!("{}/api/tags", &base_url));
  if query.cloud {
    if let Some(key) = tokens
      .as_ref()
      .and_then(|tokens| tokens.ollama_cloud_api_key.as_deref())
    {
      request = request.bearer_auth(key.trim());
    }
  }
  let running = request
    .send()
    .await
    .map(|r| r.status().is_success())
    .unwrap_or(false);

  HttpResponse::Ok().json(OllamaStatusResponse { running, base_url })
}

#[derive(Debug, Serialize)]
pub struct OllamaModel {
  pub name: String,
  pub size: Option<u64>,
  pub parameter_size: Option<String>,
  pub family: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct OllamaModelsResponse {
  pub success: bool,
  pub models: Vec<OllamaModel>,
  pub message: String,
}

/// List models from the configured local runtime or Ollama Cloud account.
#[get("/api/knapsack/ollama/models")]
pub async fn ollama_models(
  app_handle: web::Data<tauri::AppHandle>,
  query: web::Query<OllamaRuntimeQuery>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  let tokens = load_or_create_tokens(&app_handle).ok();
  let base_url = if query.cloud {
    OLLAMA_CLOUD_BASE_URL.to_string()
  } else {
    local_ollama_base_url(tokens.as_ref())
  };

  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(5))
    .build()
    .unwrap_or_default();

  let mut request = client.get(format!("{}/api/tags", &base_url));
  if query.cloud {
    if let Some(key) = tokens
      .as_ref()
      .and_then(|tokens| tokens.ollama_cloud_api_key.as_deref())
    {
      request = request.bearer_auth(key.trim());
    }
  }
  let resp = match request.send().await {
    Ok(r) => r,
    Err(e) => {
      return HttpResponse::Ok().json(OllamaModelsResponse {
        success: false,
        models: vec![],
        message: format!("Cannot reach Ollama at {}: {}", base_url, e),
      })
    }
  };

  if !resp.status().is_success() {
    return HttpResponse::Ok().json(OllamaModelsResponse {
      success: false,
      models: vec![],
      message: format!("Ollama returned status {}", resp.status()),
    });
  }

  let body: serde_json::Value = match resp.json().await {
    Ok(v) => v,
    Err(e) => {
      return HttpResponse::Ok().json(OllamaModelsResponse {
        success: false,
        models: vec![],
        message: format!("Failed to parse Ollama response: {}", e),
      })
    }
  };

  let models: Vec<OllamaModel> = body["models"]
    .as_array()
    .unwrap_or(&vec![])
    .iter()
    .map(|m| OllamaModel {
      name: m["name"].as_str().unwrap_or("").to_string(),
      size: m["size"].as_u64(),
      parameter_size: m["details"]["parameter_size"]
        .as_str()
        .map(|s| s.to_string()),
      family: m["details"]["family"].as_str().map(|s| s.to_string()),
    })
    .collect();

  HttpResponse::Ok().json(OllamaModelsResponse {
    success: true,
    message: format!("Found {} models", models.len()),
    models,
  })
}

#[derive(Debug, Deserialize)]
pub struct OllamaConfigRequest {
  pub enabled: bool,
  /// Omitted by older callers that only manage local Ollama settings. In that
  /// case preserve the saved runtime mode instead of silently switching Cloud
  /// users back to local mode.
  #[serde(default)]
  pub cloud: Option<bool>,
  /// A new Cloud key. Omitted when retaining the saved key.
  #[serde(default)]
  pub api_key: Option<String>,
  pub model: Option<String>,
  pub base_url: Option<String>,
  /// Select the validated local model in the same operation as configuration.
  #[serde(default)]
  pub activate: bool,
}

fn activate_local_ollama_for_privacy(requested: bool, enabled: bool, cloud: bool, local_only: bool) -> bool {
  requested && enabled && !cloud && local_only
}

#[cfg(test)]
#[test]
fn explicit_ollama_activation_requires_an_enabled_local_route_and_local_policy() {
  assert!(activate_local_ollama_for_privacy(true, true, false, true));
  assert!(!activate_local_ollama_for_privacy(false, true, false, true));
  assert!(!activate_local_ollama_for_privacy(true, false, false, true));
  assert!(!activate_local_ollama_for_privacy(true, true, true, true));
  assert!(!activate_local_ollama_for_privacy(true, true, false, false));
}

fn parse_ollama_num_ctx(parameters: &str) -> Option<u64> {
  let mut last_value = None;
  for raw_line in parameters.lines() {
    let trimmed = raw_line.trim();
    let Some(rest) = trimmed.strip_prefix("num_ctx") else {
      continue;
    };
    let digits: String = rest
      .trim_start()
      .chars()
      .take_while(|c| c.is_ascii_digit())
      .collect();
    if let Ok(parsed) = digits.parse::<u64>() {
      if parsed > 0 {
        last_value = Some(parsed);
      }
    }
  }
  last_value
}

fn parse_ollama_show_context_window(body: &serde_json::Value) -> Option<u64> {
  let mut context_window = None;
  if let Some(model_info) = body.get("model_info").and_then(|v| v.as_object()) {
    for (key, value) in model_info {
      if !key.ends_with(".context_length") {
        continue;
      }
      if let Some(parsed) = value.as_u64() {
        if parsed > 0 {
          context_window = Some(context_window.unwrap_or(0).max(parsed));
        }
      }
    }
  }

  if let Some(parameters) = body.get("parameters").and_then(|v| v.as_str()) {
    if let Some(parsed) = parse_ollama_num_ctx(parameters) {
      context_window = Some(context_window.unwrap_or(0).max(parsed));
    }
  }

  context_window
}

async fn fetch_ollama_model_runtime_details(
  base_url: &str,
  model: &str,
  api_key: Option<&str>,
) -> Option<(Option<u64>, bool)> {
  if crate::qa_launch::is_synthetic_build() { return None; }
  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(5))
    .build()
    .ok()?;

  let mut request = client
    .post(format!("{}/api/show", base_url.trim_end_matches('/')))
    .json(&serde_json::json!({ "name": model }));
  if let Some(key) = api_key.filter(|key| *key != "ollama-local") {
    request = request.bearer_auth(key);
  }
  let response = request.send().await.ok()?;

  if !response.status().is_success() {
    return None;
  }

  let body = response.json::<serde_json::Value>().await.ok()?;
  Some((parse_ollama_show_context_window(&body), ollama_requires_thinking(&body)))
}

fn ollama_requires_thinking(details: &serde_json::Value) -> bool {
  details.get("model_info")
    .and_then(|info| info.get("general.finetune"))
    .and_then(|value| value.as_str())
    .is_some_and(|finetune| finetune.eq_ignore_ascii_case("thinking"))
}

// A model's advertised context is an architecture limit, not a safe
// allocation on a workstation. Keep prompt budgeting and native Ollama in sync.
const LOCAL_OLLAMA_MAX_CONTEXT_TOKENS: u64 = 32_768;

fn cap_local_ollama_model_context(entry: &mut serde_json::Map<String, serde_json::Value>) -> bool {
  let configured = [
    entry.get("contextWindow").and_then(|v| v.as_u64()),
    entry.get("contextTokens").and_then(|v| v.as_u64()),
    entry.get("params").and_then(|v| v.get("num_ctx")).and_then(|v| v.as_u64()),
  ];
  let budget = configured.into_iter().flatten().filter(|n| *n > 0)
    .min().unwrap_or(LOCAL_OLLAMA_MAX_CONTEXT_TOKENS)
    .min(LOCAL_OLLAMA_MAX_CONTEXT_TOKENS);
  let mut patched = false;
  for key in ["contextWindow", "contextTokens"] {
    if entry.get(key).and_then(|v| v.as_u64()) != Some(budget) {
      entry.insert(key.to_string(), serde_json::json!(budget));
      patched = true;
    }
  }
  let output = entry.get("maxTokens").and_then(|v| v.as_u64())
    .filter(|n| *n > 0).unwrap_or(8192).min(budget);
  if entry.get("maxTokens").and_then(|v| v.as_u64()) != Some(output) {
    entry.insert("maxTokens".to_string(), serde_json::json!(output));
    patched = true;
  }
  let params = entry.entry("params").or_insert_with(|| serde_json::json!({}));
  if !params.is_object() {
    *params = serde_json::json!({});
    patched = true;
  }
  if let Some(params) = params.as_object_mut() {
    if params.get("num_ctx").and_then(|v| v.as_u64()) != Some(budget) {
      params.insert("num_ctx".to_string(), serde_json::json!(budget));
      patched = true;
    }
  }
  patched
}

fn cap_saved_local_ollama_context(cfg: &mut serde_json::Value) -> bool {
  let Some(provider) = cfg.pointer_mut("/models/providers/ollama") else {
    return false;
  };
  // The configurator uses this sentinel for local endpoints, including custom
  // LAN endpoints. Do not cap Cloud or rewrite standalone OpenClaw configs.
  if provider.get("apiKey").and_then(|v| v.as_str()) != Some("ollama-local") {
    return false;
  }
  let Some(models) = provider.get_mut("models").and_then(|v| v.as_array_mut()) else {
    return false;
  };
  let mut patched = false;
  for entry in models.iter_mut().filter_map(|v| v.as_object_mut()) {
    patched |= cap_local_ollama_model_context(entry);
  }
  patched
}

fn upsert_ollama_provider_config(
  cfg_val: &mut serde_json::Value,
  base_url: &str,
  api_key: &str,
  model: Option<&str>,
  context_window: Option<u64>,
  requires_thinking: bool,
) {
  let Some(root) = cfg_val.as_object_mut() else {
    return;
  };
  let models = root
    .entry("models")
    .or_insert_with(|| serde_json::json!({}))
    .as_object_mut();
  let Some(models) = models else {
    return;
  };
  let providers = models
    .entry("providers")
    .or_insert_with(|| serde_json::json!({}))
    .as_object_mut();
  let Some(providers) = providers else {
    return;
  };
  let provider = providers
    .entry("ollama")
    .or_insert_with(|| serde_json::json!({}))
    .as_object_mut();
  let Some(provider) = provider else {
    return;
  };

  provider.insert("baseUrl".to_string(), serde_json::json!(base_url));
  provider.insert("api".to_string(), serde_json::json!("ollama"));
  provider.insert("apiKey".to_string(), serde_json::json!(api_key));

  let Some(model) = model.filter(|m| !m.trim().is_empty()) else {
    return;
  };

  let models_value = provider
    .entry("models")
    .or_insert_with(|| serde_json::json!([]))
    .as_array_mut();
  let Some(models_value) = models_value else {
    return;
  };

  let existing_entry = models_value
    .iter_mut()
    .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(model));

  let entry = if let Some(existing_entry) = existing_entry {
    existing_entry
  } else {
    models_value.push(serde_json::json!({ "id": model, "name": model }));
    models_value.last_mut().unwrap()
  };

  let Some(entry_obj) = entry.as_object_mut() else {
    return;
  };
  entry_obj.insert("id".to_string(), serde_json::json!(model));
  entry_obj.insert("name".to_string(), serde_json::json!(model));

  if let Some(context_window) = context_window {
    let context_window = if api_key == "ollama-local" {
      let previous = entry_obj.get("params").and_then(|v| v.get("num_ctx"))
        .and_then(|v| v.as_u64()).filter(|n| *n > 0);
      context_window.min(LOCAL_OLLAMA_MAX_CONTEXT_TOKENS)
        .min(previous.unwrap_or(LOCAL_OLLAMA_MAX_CONTEXT_TOKENS))
    } else {
      context_window
    };
    entry_obj.insert(
      "contextWindow".to_string(),
      serde_json::json!(context_window),
    );
    entry_obj.insert(
      "contextTokens".to_string(),
      serde_json::json!(context_window),
    );
    let max_tokens = context_window.min(8192);
    entry_obj.insert("maxTokens".to_string(), serde_json::json!(max_tokens));
    let params = entry_obj.entry("params").or_insert_with(|| serde_json::json!({}));
    if let Some(params) = params.as_object_mut() {
      params.insert("num_ctx".to_string(), serde_json::json!(context_window));
    }
  }
  if api_key == "ollama-local" {
    cap_local_ollama_model_context(entry_obj);
  }
  // Aliases can point to thinking-only weights. Keep their reasoning in the
  // separate thinking channel instead of forcing it into visible answer text.
  if requires_thinking {
    entry_obj.insert("reasoning".to_string(), serde_json::json!(true));
    let params = entry_obj.entry("params").or_insert_with(|| serde_json::json!({}));
    if let Some(params) = params.as_object_mut() {
      if !params.contains_key("think") && !params.contains_key("thinking") {
        params.insert("thinking".to_string(), serde_json::json!(true));
      }
    }
  }
}

#[cfg(test)]
mod local_ollama_response_tests {
  use super::{cap_saved_local_ollama_context, ollama_requires_thinking, upsert_ollama_provider_config};

  #[test]
  fn advertised_local_max_is_not_allocated() {
    let mut cfg = serde_json::json!({});
    upsert_ollama_provider_config(&mut cfg, "http://127.0.0.1:11434", "ollama-local", Some("qwen3.5:35b"), Some(262144), false);
    let model = &cfg["models"]["providers"]["ollama"]["models"][0];
    assert_eq!(model["contextWindow"], 32768);
    assert_eq!(model["contextTokens"], 32768);
    assert_eq!(model["params"]["num_ctx"], 32768);
    assert_eq!(model["maxTokens"], 8192);
  }

  #[test]
  fn startup_clamps_legacy_local_config_without_disturbing_other_settings() {
    let mut cfg = serde_json::json!({"models":{"providers":{
      "ollama":{"apiKey":"ollama-local","models":[
        {"id":"35b","contextWindow":262144,"contextTokens":262144,"maxTokens":8192,"params":{"num_ctx":262144,"temperature":0.2}},
        {"id":"small","contextWindow":8192,"contextTokens":8192,"maxTokens":1024,"params":{"num_ctx":8192}}
      ]},
      "other":{"models":[{"contextWindow":262144}]}
    }}});
    let small = cfg["models"]["providers"]["ollama"]["models"][1].clone();
    assert!(cap_saved_local_ollama_context(&mut cfg));
    let big = &cfg["models"]["providers"]["ollama"]["models"][0];
    assert_eq!(big["contextWindow"], 32768);
    assert_eq!(big["contextTokens"], 32768);
    assert_eq!(big["params"]["num_ctx"], 32768);
    assert_eq!(big["params"]["temperature"], 0.2);
    assert_eq!(cfg["models"]["providers"]["ollama"]["models"][1], small);
    assert_eq!(cfg["models"]["providers"]["other"]["models"][0]["contextWindow"], 262144);
    assert!(!cap_saved_local_ollama_context(&mut cfg));
  }

  #[test]
  fn unspecified_local_context_is_bounded_and_cloud_is_unchanged() {
    let mut cfg = serde_json::json!({});
    upsert_ollama_provider_config(&mut cfg, "http://127.0.0.1:11434", "ollama-local", Some("local"), None, false);
    assert_eq!(cfg["models"]["providers"]["ollama"]["models"][0]["params"]["num_ctx"], 32768);
    let mut cloud = serde_json::json!({});
    upsert_ollama_provider_config(&mut cloud, "https://ollama.com", "synthetic-cloud-key", Some("cloud"), Some(262144), false);
    let original = cloud.clone();
    assert!(!cap_saved_local_ollama_context(&mut cloud));
    assert_eq!(cloud, original);
    assert_eq!(cloud["models"]["providers"]["ollama"]["models"][0]["params"]["num_ctx"], 262144);
  }

  #[test]
  fn thinking_only_identity_uses_metadata_not_alias() {
    assert!(ollama_requires_thinking(&serde_json::json!({"model_info":{"general.finetune":"Thinking"}})));
    assert!(!ollama_requires_thinking(&serde_json::json!({"model_info":{"general.finetune":"Instruct"}})));
    assert!(!ollama_requires_thinking(&serde_json::json!({})));
    let mut cfg = serde_json::json!({});
    upsert_ollama_provider_config(&mut cfg, "http://127.0.0.1:11434", "ollama-local", Some("custom-alias"), Some(32768), true);
    assert_eq!(cfg["models"]["providers"]["ollama"]["models"][0]["params"]["thinking"], true);
    assert_eq!(cfg["models"]["providers"]["ollama"]["models"][0]["reasoning"], true);
  }

  #[test]
  fn context_refresh_preserves_explicit_model_parameters() {
    let mut cfg = serde_json::json!({});
    upsert_ollama_provider_config(&mut cfg, "http://127.0.0.1:11434", "ollama-local", Some("qwen3:4b"), None, false);
    let model = &mut cfg["models"]["providers"]["ollama"]["models"][0];
    assert_eq!(model["params"]["num_ctx"], 32768);
    model["params"] = serde_json::json!({"think": false, "temperature": 0.2});
    upsert_ollama_provider_config(&mut cfg, "http://127.0.0.1:11434", "ollama-local", Some("qwen3:4b"), Some(16384), true);
    let params = &cfg["models"]["providers"]["ollama"]["models"][0]["params"];
    assert_eq!(params["think"], false);
    assert!(params.get("thinking").is_none());
    assert_eq!(params["temperature"], 0.2);
    assert_eq!(params["num_ctx"], 16384);
  }
}

fn upsert_knapsack_local_provider_config(
  cfg_val: &mut serde_json::Value,
  model: Option<&str>,
) -> bool {
  let Some(root) = cfg_val.as_object_mut() else {
    return false;
  };
  let models = root
    .entry("models")
    .or_insert_with(|| serde_json::json!({}))
    .as_object_mut();
  let Some(models) = models else {
    return false;
  };
  let providers = models
    .entry("providers")
    .or_insert_with(|| serde_json::json!({}))
    .as_object_mut();
  let Some(providers) = providers else {
    return false;
  };
  let provider = providers
    .entry("knapsack-local")
    .or_insert_with(|| serde_json::json!({}))
    .as_object_mut();
  let Some(provider) = provider else {
    return false;
  };

  let mut patched = false;
  let base_url = "http://127.0.0.1:8897/api/clawd/knapsack/v1";
  let desired_model = model
    .map(|m| m.trim())
    .filter(|m| !m.is_empty())
    .unwrap_or("default");

  if provider.get("baseUrl").and_then(|v| v.as_str()) != Some(base_url) {
    provider.insert("baseUrl".to_string(), serde_json::json!(base_url));
    patched = true;
  }
  if provider.get("api").and_then(|v| v.as_str()) != Some("openai-completions") {
    provider.insert("api".to_string(), serde_json::json!("openai-completions"));
    patched = true;
  }
  if provider.get("apiKey").and_then(|v| v.as_str()) != Some("knapsack-local") {
    provider.insert("apiKey".to_string(), serde_json::json!("knapsack-local"));
    patched = true;
  }
  if let Ok(token) = crate::server::auth::desktop_api_token_from_env() {
    let headers = serde_json::json!({
      (crate::server::auth::DESKTOP_API_TOKEN_HEADER): token,
    });
    if provider.get("headers") != Some(&headers) {
      provider.insert("headers".to_string(), headers);
      patched = true;
    }
  }
  if provider.get("timeoutSeconds").and_then(|v| v.as_u64()) != Some(120) {
    provider.insert("timeoutSeconds".to_string(), serde_json::json!(120));
    patched = true;
  }

  let models_value = provider
    .entry("models")
    .or_insert_with(|| serde_json::json!([]))
    .as_array_mut();
  let Some(models_value) = models_value else {
    return patched;
  };

  let mut needs_insert = true;
  for entry in models_value.iter_mut() {
    if entry.get("id").and_then(|v| v.as_str()) == Some(desired_model) {
      let desired = serde_json::json!({
        "id": desired_model,
        "name": "Knapsack",
        "input": ["text", "image"],
        "reasoning": true,
        "contextWindow": 200000,
        "maxTokens": 8192,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
      });
      if *entry != desired {
        *entry = desired;
        patched = true;
      }
      needs_insert = false;
      break;
    }
  }
  if needs_insert {
    models_value.push(serde_json::json!({
      "id": desired_model,
      "name": "Knapsack",
      "input": ["text", "image"],
      "reasoning": true,
      "contextWindow": 200000,
      "maxTokens": 8192,
      "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
    }));
    patched = true;
  }

  patched
}

#[derive(Debug, Serialize)]
pub struct DockerModeStatusResponse {
  pub success: bool,
  pub force_docker_mode: bool,
  pub docker_sandbox_available: bool,
  pub message: Option<String>,
  /// Most recent Docker/sandbox failure line pulled from the gateway's own
  /// logs (e.g. "Sandbox image not found: ..."), if any — see
  /// `last_docker_sandbox_error_from_logs`. Surfaced so a live failure that
  /// only happens mid-turn (the probe here can pass while a turn still fails)
  /// is visible from Settings instead of only in the log files on disk.
  pub last_gateway_error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DockerModeConfigureRequest {
  pub enabled: bool,
}

/// Whether Docker is force-enabled ("all" sessions) rather than the default
/// "non-main"/auto behaviour. Still gated by actual Docker availability —
/// see `docker_session_sandbox_available` and CLAUDE.md's "never block
/// startup" invariant.
#[get("/api/clawd/service/docker-mode-status")]
pub async fn docker_mode_status(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(DockerModeStatusResponse {
        success: false,
        force_docker_mode: false,
        docker_sandbox_available: false,
        message: Some(e),
        last_gateway_error: None,
      })
    }
  };
  let docker_sandbox_status = docker_session_sandbox_available();
  HttpResponse::Ok().json(DockerModeStatusResponse {
    success: true,
    force_docker_mode: tokens.force_docker_mode.unwrap_or(false),
    docker_sandbox_available: docker_sandbox_status.is_ok(),
    message: docker_sandbox_status.err(),
    last_gateway_error: last_docker_sandbox_error_from_logs(),
  })
}

/// Persist the "force Docker mode" preference. Takes effect on the next
/// gateway config sync (`prepare_gateway_config` / the shared-channel patch
/// path), which re-reads `tokens.force_docker_mode` each time it runs.
#[post("/api/clawd/service/docker-mode-configure")]
pub async fn docker_mode_configure(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<DockerModeConfigureRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(DockerModeStatusResponse {
        success: false,
        force_docker_mode: false,
        docker_sandbox_available: false,
        message: Some(e),
        last_gateway_error: None,
      })
    }
  };

  tokens.force_docker_mode = Some(payload.enabled);
  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError().json(DockerModeStatusResponse {
      success: false,
      force_docker_mode: payload.enabled,
      docker_sandbox_available: false,
      message: Some(e),
      last_gateway_error: None,
    });
  }

  let docker_sandbox_status = docker_session_sandbox_available();
  HttpResponse::Ok().json(DockerModeStatusResponse {
    success: true,
    force_docker_mode: payload.enabled,
    docker_sandbox_available: docker_sandbox_status.is_ok(),
    message: docker_sandbox_status.err(),
    last_gateway_error: last_docker_sandbox_error_from_logs(),
  })
}

fn sync_active_provider_for_ollama_toggle(tokens: &mut StoredTokens, enabled: bool) {
  if enabled {
    if tokens
      .active_provider
      .as_deref()
      .map(|provider| provider.trim().is_empty())
      .unwrap_or(true)
    {
      tokens.active_provider = Some("ollama".to_string());
    }
  } else if tokens.active_provider.as_deref() == Some("ollama") {
    tokens.active_provider = None;
  }
}

/// Enable/disable Ollama and update its configuration.
#[post("/api/knapsack/ollama/configure")]
pub async fn ollama_configure(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<OllamaConfigRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(SetApiKeyResponse {
        success: false,
        message: e,
      })
    }
  };

  let was_cloud = tokens.ollama_cloud_enabled.unwrap_or(false);
  let cloud = payload
    .cloud
    .unwrap_or_else(|| tokens.ollama_cloud_enabled.unwrap_or(false));

  if crate::privacy_mode::is_enabled() {
    if !payload.enabled || cloud {
      return HttpResponse::Forbidden().json(SetApiKeyResponse {
        success: false,
        message: "Privacy Mode requires local Ollama. Turn off Privacy Mode yourself in Settings before using Cloud or disabling it.".to_string(),
      });
    }
    if let Err(message) = crate::privacy_mode::validate_inference(
      "ollama",
      payload
        .base_url
        .as_deref()
        .or(tokens.ollama_base_url.as_deref()),
    ) {
      return HttpResponse::Forbidden().json(SetApiKeyResponse {
        success: false,
        message,
      });
    }
  }

  // A local Ollama daemon can itself proxy cloud models. Verify the selected
  // model is installed locally before enabling it under the local-only policy.
  if payload.enabled && crate::privacy_mode::is_enabled() {
    let model = payload.model.as_deref().or(tokens.ollama_model.as_deref()).unwrap_or("");
    let client = reqwest::Client::builder()
      .timeout(std::time::Duration::from_secs(10))
      .build().unwrap_or_default();
    let details = match client.post(format!("{}/api/show", OLLAMA_LOCAL_BASE_URL))
      .json(&serde_json::json!({ "model": model })).send().await {
      Ok(response) if response.status().is_success() => response.json::<serde_json::Value>().await.ok(),
      _ => None,
    };
    if !details.as_ref().is_some_and(|details| {
      details.get("remote_model").and_then(|v| v.as_str()).unwrap_or("").is_empty()
        && details.get("remote_host").and_then(|v| v.as_str()).unwrap_or("").is_empty()
        && details.get("model_info").and_then(|v| v.as_object()).is_some_and(|info| !info.is_empty())
    }) {
      return HttpResponse::BadRequest().json(SetApiKeyResponse {
        success: false,
        message: "Privacy Mode needs an installed local model. Open Ollama and download a local model before selecting it; cloud-backed models are not allowed.".to_string(),
      });
    }
  }

  let supplied_cloud_key = payload
    .api_key
    .as_deref()
    .map(str::trim)
    .filter(|key| !key.is_empty());
  if payload.enabled
    && cloud
    && supplied_cloud_key.is_none()
    && !tokens
      .ollama_cloud_api_key
      .as_ref()
      .is_some_and(|key| !key.trim().is_empty())
  {
    return HttpResponse::BadRequest().json(SetApiKeyResponse {
      success: false,
      message: "Enter an Ollama Cloud API key before enabling Cloud.".to_string(),
    });
  }
  if let Some(key) = supplied_cloud_key {
    if let Err(message) = validate_api_key_format(key) {
      return HttpResponse::BadRequest().json(SetApiKeyResponse {
        success: false,
        message,
      });
    }
    tokens.ollama_cloud_api_key = Some(key.to_string());
  }

  tokens.ollama_enabled = Some(payload.enabled);
  // Runtime enablement and the selected mode are independent.  Retaining the
  // mode lets a temporarily-disabled Cloud configuration be enabled again
  // without silently falling back to a local marker against the Cloud URL.
  tokens.ollama_cloud_enabled = Some(cloud);
  if let Some(model) = &payload.model {
    let m = model.trim().to_string();
    tokens.ollama_model = if m.is_empty() { None } else { Some(m) };
  }
  // Cloud's endpoint is selected by `ollama_runtime_base_url`; do not replace
  // the saved local endpoint here.  That endpoint can be a LAN or self-hosted
  // daemon and must be available again when the user switches back from Cloud.
  if !cloud {
    if let Some(url) = &payload.base_url {
      let u = url.trim().to_string();
      tokens.ollama_base_url = if u.is_empty() { None } else { Some(u) };
    } else if was_cloud && tokens.ollama_base_url.as_deref() == Some(OLLAMA_CLOUD_BASE_URL) {
      // Migrate configurations written by earlier versions which persisted the
      // Cloud endpoint in the local-endpoint field.
      tokens.ollama_base_url = None;
    }
  }

  if activate_local_ollama_for_privacy(
    payload.activate, payload.enabled, cloud, crate::privacy_mode::is_local_only(),
  ) {
    tokens.active_provider = Some("ollama".to_string());
  } else {
    sync_active_provider_for_ollama_toggle(&mut tokens, payload.enabled);
  }

  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError().json(SetApiKeyResponse {
      success: false,
      message: e,
    });
  }

  // Propagate env vars
  if payload.enabled {
    propagate_ollama_env(&tokens);
    if tokens.active_provider.as_deref() == Some("ollama") {
      std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", "ollama");
    }
    if let Some(m) = &tokens.ollama_model {
      std::env::set_var("KNAPSACK_OLLAMA_MODEL", m);
    }
  } else {
    std::env::remove_var("OLLAMA_API_KEY");
    std::env::remove_var("KNAPSACK_OLLAMA_MODEL");
    std::env::remove_var("OLLAMA_HOST");
    if tokens.active_provider.as_deref() == Some("ollama") {
      std::env::remove_var("KNAPSACK_ACTIVE_PROVIDER");
    }
  }

  // Update agents.defaults.model in the config file so the gateway uses
  // the correct model on restart (same fix as set_api_key).
  let config_path = app_clawdbot_home(&app_handle).join("openclaw.json");
  let ollama_runtime_details = if payload.enabled {
    match (&tokens.ollama_model, ollama_runtime_key(&tokens)) {
      (Some(model), Some(api_key)) => {
        fetch_ollama_model_runtime_details(&ollama_runtime_base_url(&tokens), model, Some(&api_key))
          .await
      }
      _ => None,
    }
  } else {
    None
  };
  if let Ok(cfg_str) = fs::read_to_string(&config_path) {
    if let Ok(mut cfg_val) = serde_json::from_str::<serde_json::Value>(&cfg_str) {
      let model = crate::clawd::gateway_client::resolve_default_model();
      let model_cfg = crate::clawd::gateway_client::build_model_config();
      let agents = cfg_val
        .as_object_mut()
        .unwrap()
        .entry("agents")
        .or_insert_with(|| serde_json::json!({}));
      let mut empty_map = serde_json::Map::new();
      let defaults = agents
        .as_object_mut()
        .unwrap_or(&mut empty_map)
        .entry("defaults")
        .or_insert_with(|| serde_json::json!({}));
      defaults.as_object_mut().map(|d| {
        d.insert("model".to_string(), model_cfg);
      });
      if payload.enabled {
        let base_url = ollama_runtime_base_url(&tokens);
        let api_key = ollama_runtime_key(&tokens).unwrap_or_else(|| "ollama-local".to_string());
        upsert_ollama_provider_config(
          &mut cfg_val,
          &base_url,
          &api_key,
          tokens.ollama_model.as_deref(),
          ollama_runtime_details.and_then(|details| details.0),
          ollama_runtime_details.is_some_and(|details| details.1),
        );
      }
      if let Ok(json) = serde_json::to_string_pretty(&cfg_val) {
        let _ = fs::write(&config_path, json);
        harden_file_permissions(&config_path);
        eprintln!(
          "[clawd/service] Updated agents.defaults.model to '{}' in config file",
          model
        );
      }
    }
  }

  // Restart the gateway so provider discovery runs with the updated Ollama
  // environment. A live config.patch updates the default model but does not
  // rebuild the provider catalog, and can fail if config.get returns redacted
  // secret sentinels in unrelated plugin config.
  let ollama_model = crate::clawd::gateway_client::resolve_default_model();
  eprintln!(
    "[clawd/service] Ollama configure (enabled={}, model: {}) - restarting gateway for provider re-discovery",
    payload.enabled, ollama_model
  );
  if qa_local_only_mode() {
    return HttpResponse::Ok().json(SetApiKeyResponse {
      success: true,
      message: if payload.enabled {
        "Ollama enabled. Gateway remains disabled for local-only QA.".to_string()
      } else {
        "Ollama disabled. Gateway remains disabled for local-only QA.".to_string()
      },
    });
  }
  crate::clawd::gateway_client::invalidate();
  #[cfg(target_os = "windows")]
  {
    kill_process_on_port(18789);
  }
  #[cfg(target_os = "macos")]
  {
    if let Ok(plist_path) = launch_agent_plist_path() {
      regenerate_macos_plist_with_current_env(&plist_path);
      let uid = unsafe { libc::getuid() };
      let domain = format!("gui/{}", uid);
      let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
        .status();
      std::thread::sleep(std::time::Duration::from_millis(500));
      let _ = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
        .status();
      let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
      let _ = std::process::Command::new("launchctl")
        .args(["kickstart", "-k", &service])
        .status();
    }
  }

  HttpResponse::Ok().json(SetApiKeyResponse {
    success: true,
    message: if payload.enabled {
      "Ollama enabled".to_string()
    } else {
      "Ollama disabled".to_string()
    },
  })
}

#[derive(Debug, Deserialize)]
pub struct OllamaPullRequest {
  pub model: String,
}

#[derive(Debug, Deserialize)]
pub struct OllamaDeleteRequest {
  pub model: String,
}

/// Delete a model from the local Ollama instance.
#[post("/api/knapsack/ollama/delete")]
pub async fn ollama_delete(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<OllamaDeleteRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let tokens = load_or_create_tokens(&app_handle).ok();
  let base_url = local_ollama_base_url(tokens.as_ref());

  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(30))
    .build()
    .unwrap_or_default();

  let resp = match client
    .delete(format!("{}/api/delete", &base_url))
    .json(&serde_json::json!({ "model": &payload.model }))
    .send()
    .await
  {
    Ok(r) => r,
    Err(e) => {
      return HttpResponse::BadGateway().json(serde_json::json!({
        "success": false,
        "message": format!("Cannot reach Ollama at {}: {}", base_url, e),
      }))
    }
  };

  if !resp.status().is_success() {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    return HttpResponse::BadGateway().json(serde_json::json!({
      "success": false,
      "message": format!("Ollama delete error ({}): {}", status, body),
    }));
  }

  eprintln!("[clawd/service] Deleted Ollama model: {}", &payload.model);

  HttpResponse::Ok().json(serde_json::json!({
    "success": true,
    "message": format!("Deleted model {}", &payload.model),
  }))
}

/// Pull (download) a model from the Ollama registry.
/// Streams progress back as newline-delimited JSON lines.
#[post("/api/knapsack/ollama/pull")]
pub async fn ollama_pull(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<OllamaPullRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let tokens = load_or_create_tokens(&app_handle).ok();
  let base_url = local_ollama_base_url(tokens.as_ref());

  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(3600)) // large models may take a while
    .build()
    .unwrap_or_default();

  let resp = match client
    .post(format!("{}/api/pull", &base_url))
    .json(&serde_json::json!({ "name": &payload.model, "stream": true }))
    .send()
    .await
  {
    Ok(r) => r,
    Err(e) => {
      return HttpResponse::BadGateway().json(serde_json::json!({
        "success": false,
        "message": format!("Cannot reach Ollama at {}: {}", base_url, e),
      }))
    }
  };

  if !resp.status().is_success() {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    return HttpResponse::BadGateway().json(serde_json::json!({
      "success": false,
      "message": format!("Ollama pull error ({}): {}", status, body),
    }));
  }

  // Stream the Ollama pull progress lines through to the frontend.
  let stream = resp.bytes_stream().map(|chunk| {
    chunk
      .map(|b| actix_web::web::Bytes::from(b.to_vec()))
      .map_err(|e| actix_web::error::ErrorBadGateway(format!("Stream error: {}", e)))
  });

  HttpResponse::Ok()
    .content_type("application/x-ndjson")
    .streaming(stream)
}

/// Retrieve stored API keys for frontend use (voice/TTS, provider selection).
/// This keeps tokens.json as the single source of truth instead of localStorage.
#[derive(Debug, Serialize)]
pub struct GetApiKeyResponse {
  pub success: bool,
  pub key: Option<String>,
  pub model: Option<String>,
  pub active_provider: Option<String>,
  pub openai_key: Option<String>,
  pub anthropic_key: Option<String>,
  pub gemini_key: Option<String>,
  pub groq_key: Option<String>,
  pub xai_key: Option<String>,
  pub anthropic_model: Option<String>,
  pub gemini_model: Option<String>,
  pub groq_model: Option<String>,
  pub xai_model: Option<String>,
  pub openrouter_model: Option<String>,
  pub trustedrouter_model: Option<String>,
}

#[get("/api/clawd/service/get-api-key")]
pub async fn get_api_key(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::isolated_status(); }
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(_) => {
      return HttpResponse::InternalServerError().json(GetApiKeyResponse {
        success: false,
        key: None,
        model: None,
        active_provider: None,
        openai_key: None,
        anthropic_key: None,
        gemini_key: None,
        groq_key: None,
        xai_key: None,
        anthropic_model: None,
        gemini_model: None,
        groq_model: None,
        xai_model: None,
        openrouter_model: None,
        trustedrouter_model: None,
      })
    }
  };

  let openai_key = tokens.openai_api_key.filter(|k| !k.trim().is_empty());
  let anthropic_key = tokens.anthropic_api_key.filter(|k| !k.trim().is_empty());
  let gemini_key = tokens.gemini_api_key.filter(|k| !k.trim().is_empty());
  let groq_key = tokens.groq_api_key.filter(|k| !k.trim().is_empty());
  let xai_key = tokens.xai_api_key.filter(|k| !k.trim().is_empty());

  // Return the currently active provider's key as `key` for backwards compatibility (voice/TTS)
  let active = tokens.active_provider.as_deref().unwrap_or("openai");
  let key = match active {
    "anthropic" => anthropic_key.clone(),
    "gemini" => gemini_key.clone(),
    "groq" => groq_key.clone(),
    "xai" => xai_key.clone(),
    _ => openai_key.clone(),
  };
  let model = match active {
    "openai" => tokens.openai_model.clone(),
    "anthropic" => tokens.anthropic_model.clone(),
    "gemini" => tokens.gemini_model.clone(),
    "groq" => tokens.groq_model.clone(),
    "xai" => tokens.xai_model.clone(),
    "openrouter" => tokens.openrouter_model.clone(),
    "trustedrouter" => tokens.trustedrouter_model.clone(),
    "ollama" => tokens
      .ollama_model
      .or_else(|| Some("llama3.1:latest".to_string())),
    "knapsack" => tokens.knapsack_model.or_else(|| Some("auto".to_string())),
    _ => tokens.openai_model,
  };

  HttpResponse::Ok().json(GetApiKeyResponse {
    success: true,
    key,
    model,
    active_provider: tokens.active_provider,
    openai_key,
    anthropic_key,
    gemini_key,
    groq_key,
    xai_key,
    anthropic_model: tokens.anthropic_model.clone(),
    gemini_model: tokens.gemini_model.clone(),
    groq_model: tokens.groq_model.clone(),
    xai_model: tokens.xai_model.clone(),
    openrouter_model: tokens.openrouter_model.clone(),
    trustedrouter_model: tokens.trustedrouter_model.clone(),
  })
}

/// Set LLM keys used by the embedded Clawdbot sidecars.
#[post("/api/clawd/service/llm_keys")]
pub async fn set_llm_keys(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<SetLlmKeysRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError().json(SetLlmKeysResponse {
        success: false,
        message: e,
      })
    }
  };

  tokens.groq_api_key = payload
    .groq_api_key
    .clone()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());

  tokens.openai_api_key = payload
    .openai_api_key
    .clone()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());

  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError().json(SetLlmKeysResponse {
      success: false,
      message: e,
    });
  }

  // Also set env vars in the current process so the notetaker/transcription can use them.
  if let Some(k) = &tokens.groq_api_key {
    std::env::set_var("GROQ_API_KEY", k);
  }
  if let Some(k) = &tokens.openai_api_key {
    std::env::set_var("OPENAI_API_KEY", k);
  }

  HttpResponse::Ok().json(SetLlmKeysResponse {
    success: true,
    message: "Saved LLM keys".to_string(),
  })
}

// ── Shared gateway config setup (used by both macOS and Windows) ────────

#[derive(Clone)]
struct ServiceSetup {
  node_path: PathBuf,
  is_bundled_node: bool,
  program_args: Vec<String>,
  env: Vec<(String, String)>,
  app_version: String,
  os_info: String,
  working_dir: PathBuf,
}

/// Whether any known LLM provider env var is populated.  Used by the gateway
/// config setup to decide whether it's safe to pin `agents.defaults.model` —
/// if no keys are available at all, pinning any model just produces a
/// different "No API key found" error, so we leave the field unset and let
/// the user configure a provider first.
fn any_provider_key_available() -> bool {
  const VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "OPENROUTER_API_KEY",
    "TRUSTEDROUTER_API_KEY",
    "OLLAMA_API_KEY",
  ];
  VARS.iter().any(|v| {
    std::env::var(v)
      .map(|k| !k.trim().is_empty())
      .unwrap_or(false)
  })
}

/// Whether the provider prefix in a model ref (e.g. "openai/gpt-5.4",
/// "anthropic/claude-opus-4-6") has an available API key in the environment.
/// Unknown prefixes return `true` so we don't clobber user-configured custom
/// providers.
fn model_ref_has_key(model_ref: &str) -> bool {
  let provider = model_ref.split('/').next().unwrap_or("").to_lowercase();
  let has = |var: &str| {
    std::env::var(var)
      .map(|k| !k.trim().is_empty())
      .unwrap_or(false)
  };
  match provider.as_str() {
    "openai" | "openai-codex" => has("OPENAI_API_KEY"),
    "anthropic" => has("ANTHROPIC_API_KEY"),
    "google" | "gemini" | "vertex" => has("GEMINI_API_KEY") || has("GOOGLE_API_KEY"),
    "groq" => has("GROQ_API_KEY"),
    "xai" => has("XAI_API_KEY"),
    "openrouter" => has("OPENROUTER_API_KEY"),
    "trustedrouter" => has("TRUSTEDROUTER_API_KEY"),
    "ollama" => has("OLLAMA_API_KEY"),
    // Desktop-only Knapsack cloud refs (for example `knapsack/auto`) are not
    // valid gateway providers, so they should be re-resolved on startup.
    "knapsack" => false,
    "knapsack-local" => {
      has("KNAPSACK_ACCESS_TOKEN") || has("KNAPSACK_REFRESH_TOKEN") || has("KNAPSACK_USER_EMAIL")
    }
    _ => true,
  }
}

const RELEASE_NODE_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DEFAULT_NODE_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

fn node_readiness_timeout_for(
  debug_build: bool,
  qa_mode: bool,
  macos_build: bool,
) -> std::time::Duration {
  if debug_build || qa_mode {
    std::time::Duration::from_secs(10)
  } else if macos_build {
    // The first invocation of a nested, notarized executable can spend several
    // seconds in macOS Gatekeeper validation. Keep this above the observed
    // cold-start validation time so a healthy bundled Node.js is not killed.
    RELEASE_NODE_READINESS_TIMEOUT
  } else {
    DEFAULT_NODE_READINESS_TIMEOUT
  }
}

fn node_readiness_timeout() -> std::time::Duration {
  node_readiness_timeout_for(
    cfg!(debug_assertions),
    qa_direct_gateway_mode(),
    cfg!(target_os = "macos"),
  )
}

fn ensure_node_binary_ready(node_path: &Path) -> Result<(), String> {
  if !node_path.exists() {
    return Err(format!(
      "Node.js binary is missing at {}",
      node_path.display()
    ));
  }

  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = fs::metadata(node_path) {
      let mode = metadata.permissions().mode();
      if mode & 0o111 == 0 {
        let mut permissions = metadata.permissions();
        permissions.set_mode(mode | 0o755);
        fs::set_permissions(node_path, permissions).map_err(|e| {
          format!(
            "Node.js binary exists but is not executable, and chmod failed at {}: {}",
            node_path.display(),
            e
          )
        })?;
        eprintln!(
          "[clawd/service] self-heal: restored execute bit on {}",
          node_path.display()
        );
      }
    }
  }

  let mut child = std::process::Command::new(node_path)
    .arg("--version")
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .map_err(|e| format!("Failed to run Node.js at {}: {}", node_path.display(), e))?;

  let started = std::time::Instant::now();
  let timeout = node_readiness_timeout();
  loop {
    match child.try_wait() {
      Ok(Some(_)) => break,
      Ok(None) if started.elapsed() < timeout => {
        std::thread::sleep(std::time::Duration::from_millis(100));
      }
      Ok(None) => {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
          "Node.js at {} did not respond to --version within {:?}",
          node_path.display(),
          timeout
        ));
      }
      Err(e) => {
        return Err(format!(
          "Failed waiting for Node.js at {}: {}",
          node_path.display(),
          e
        ))
      }
    }
  }

  match child.wait_with_output() {
    Ok(out) if out.status.success() => Ok(()),
    Ok(out) => {
      let stderr = String::from_utf8_lossy(&out.stderr);
      Err(format!(
        "Node.js at {} exited with {} while checking --version: {}",
        node_path.display(),
        out.status,
        stderr.trim()
      ))
    }
    Err(e) => Err(format!(
      "Failed reading Node.js --version output at {}: {}",
      node_path.display(),
      e
    )),
  }
}

#[cfg(test)]
mod node_readiness_tests {
  use super::*;

  #[test]
  fn release_timeout_covers_notarized_macos_cold_start() {
    assert_eq!(
      node_readiness_timeout_for(false, false, true),
      std::time::Duration::from_secs(30)
    );
  }

  #[test]
  fn non_macos_release_timeout_remains_fast() {
    assert_eq!(
      node_readiness_timeout_for(false, false, false),
      std::time::Duration::from_secs(3)
    );
  }

  #[test]
  fn development_and_qa_timeout_remains_fast() {
    assert_eq!(
      node_readiness_timeout_for(true, false, true),
      std::time::Duration::from_secs(10)
    );
    assert_eq!(
      node_readiness_timeout_for(false, true, false),
      std::time::Duration::from_secs(10)
    );
  }
}

/// Platform-agnostic gateway configuration setup.
/// Finds Node.js, resolves paths, creates/patches config files, builds env vars.
/// Returns everything needed to spawn the gateway process.
async fn prepare_gateway_config(
  app_handle: &tauri::AppHandle,
  cfg: &SharedClawdbotConfig,
) -> Result<ServiceSetup, String> {
  let prepare_started = std::time::Instant::now();
  let tokens = load_or_create_tokens(app_handle)?;
  sync_portable_api_key_auth_profiles(app_handle, &tokens)?;

  fn first_existing(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|p| p.exists()).cloned()
  }

  // ── Find Node.js binary ──────────────────────────────────────────────
  let bundled_node = resource_path(
    app_handle,
    if cfg!(target_os = "windows") {
      "resources/node/node.exe"
    } else {
      "resources/node/node"
    },
  );

  let node_candidates: Vec<PathBuf> = if cfg!(target_os = "windows") {
    let mut candidates = Vec::new();
    if !cfg!(debug_assertions) {
      candidates.push(bundled_node.clone());
    }
    // Search PATH for node.exe
    if let Ok(path_var) = std::env::var("PATH") {
      for dir in path_var.split(';') {
        let candidate = PathBuf::from(dir).join("node.exe");
        if candidate.exists() && !candidates.contains(&candidate) {
          candidates.push(candidate);
        }
      }
    }
    candidates.push(PathBuf::from(r"C:\Program Files\nodejs\node.exe"));
    if cfg!(debug_assertions) {
      candidates.push(bundled_node.clone());
    }
    candidates
  } else if cfg!(debug_assertions) {
    vec![
      PathBuf::from("/opt/homebrew/bin/node"),
      PathBuf::from("/usr/local/bin/node"),
      PathBuf::from("/usr/bin/node"),
      bundled_node.clone(),
    ]
  } else {
    // Production (macOS/Linux): use the bundled node only — never fall back to
    // Homebrew or system Node.js.  Mixing the app's bundled JS (with its own
    // node_modules snapshot) against a foreign Node.js binary causes version /
    // ABI mismatches and is exactly what "openclaw doctor" flags when it sees
    // /opt/homebrew/... as the gateway entrypoint.  A corrupt bundle is a
    // reinstall signal, not a silent Homebrew fallback.
    vec![bundled_node.clone()]
  };

  let bundled_node_path = resource_path(
    app_handle,
    if cfg!(target_os = "windows") {
      "resources/node/node.exe"
    } else {
      "resources/node/node"
    },
  );

  let node_path = match first_existing(&node_candidates) {
    Some(p) => {
      let is_bundled = p == bundled_node_path;
      eprintln!(
        "[clawd/service] Using Node.js: {} ({})",
        p.display(),
        if is_bundled { "bundled" } else { "system" }
      );
      p
    }
    None => {
      eprintln!(
        "[clawd/service] ERROR: No Node.js found. Checked: {:?}",
        node_candidates
      );
      return Err("Node.js not found. The bundled Node.js binary is missing and no system Node.js was found. Please reinstall Knapsack or install Node.js (https://nodejs.org).".to_string());
    }
  };
  if let Err(e) = ensure_node_binary_ready(&node_path) {
    eprintln!("[clawd/service] ERROR: {}", e);
    return Err(format!("Node.js is not usable for the gateway. {}", e));
  }
  eprintln!(
    "[clawd/service] prepare_gateway_config: node ready in {}ms",
    prepare_started.elapsed().as_millis()
  );

  // ── Find clawdbot entry ────────────────────────────────────────────
  let clawdbot_entry = resolve_clawdbot_entry(app_handle);

  if !clawdbot_entry.exists() {
    eprintln!(
      "[clawd/service] ERROR: Clawdbot entry not found at {}",
      clawdbot_entry.display()
    );
    return Err(format!(
      "Clawdbot not found at {}. Please reinstall Knapsack.",
      clawdbot_entry.display()
    ));
  }
  eprintln!(
    "[clawd/service] Using Clawdbot entry: {}",
    clawdbot_entry.display()
  );
  ensure_clawdbot_runtime_self_link(&clawdbot_entry);
  eprintln!(
    "[clawd/service] prepare_gateway_config: runtime self-link checked in {}ms",
    prepare_started.elapsed().as_millis()
  );

  let clawdbot_home = app_clawdbot_home(app_handle);
  let clawdbot_home_str = clawdbot_home.to_string_lossy().to_string();

  // ── Config file setup ──────────────────────────────────────────────
  // Ensure OpenClaw config exists with gateway.mode=local for first-run.
  let config_path = clawdbot_home.join("openclaw.json");
  let legacy_config_path = clawdbot_home.join("clawdbot.json");
  let workspace_path_default = knapsack_openclaw_workspace_path(&clawdbot_home);
  let docker_sandbox_status = docker_session_sandbox_available();
  let docker_sandbox_available = docker_sandbox_status.is_ok();
  let force_docker_mode = tokens.force_docker_mode.unwrap_or(false);
  match &docker_sandbox_status {
    Ok(()) => eprintln!(
      "[clawd/service] Docker session sandbox available ({}); force_docker_mode={}",
      KNAPSACK_OPENCLAW_SANDBOX_IMAGE, force_docker_mode
    ),
    Err(reason) => eprintln!(
      "[clawd/service] WARNING: Docker session sandbox unavailable ({}); using host tools with per-peer context isolation",
      reason
    ),
  }
  let session_sandbox_mode = if docker_sandbox_available {
    "non-main"
  } else {
    "off"
  };
  let bundle_version = read_clawdbot_bundle_version(&clawdbot_bundle_dir(app_handle));
  sanitize_known_gateway_configs(
    &app_handle,
    Some(bundle_version.trim()),
    should_manage_global_cli_state(qa_direct_gateway_mode()),
  );
  if legacy_config_path.exists() && !config_path.exists() {
    match fs::rename(&legacy_config_path, &config_path) {
      Ok(_) => eprintln!("[clawd/service] Migrated config from clawdbot.json to openclaw.json"),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to migrate config: {}. Will create new.",
        e
      ),
    }
  }
  if !config_path.exists() {
    let _ = ensure_dir(&clawdbot_home);
    harden_dir_permissions(&clawdbot_home);
    // Pin agents.defaults.model based on the user's available provider keys.
    // Without this, the OpenClaw gateway falls back to its compiled default
    // (openai/gpt-5.4) and every request fails with "No API key found for
    // provider openai" for any user who doesn't have an OpenAI key.
    let agents_defaults = if any_provider_key_available() {
      serde_json::json!({
        "defaults": {
          "model": crate::clawd::gateway_client::build_model_config()
        }
      })
    } else {
      serde_json::Value::Null
    };
    let mut default_config = serde_json::json!({
      "agents": {
        "defaults": {
          "workspace": workspace_path_default,
          "skipBootstrap": true,
          "sandbox": {
            "mode": session_sandbox_mode,
            "backend": "docker",
            "scope": "session",
            "workspaceAccess": "rw"
          }
        }
      },
      "session": {
        "scope": "per-sender",
        "dmScope": "per-account-channel-peer"
      },
      "gateway": {
        "mode": "local",
        "auth": {
          "token": tokens.gateway_token.clone(),
          // Explicitly set auth.mode so the gateway's maybePersistAutoGeneratedGatewayInstallToken()
          // does not add it as a new field.  That function defaults absent auth.mode to "token",
          // which the reload diff then sees as a changed field under the "gateway" prefix and
          // triggers a full restart — deferred indefinitely if tasks are running.
          "mode": "token"
        },
        "controlUi": {
          "allowInsecureAuth": true,
          "allowedOrigins": ["tauri://localhost", "http://localhost:1420"]
        }
      },
      // Include all browser + tools fields that gateway_client::ensure_browser_config_at()
      // would otherwise add AFTER the gateway starts.  A complete initial config means
      // the post-start file write is a no-op (patched=false) → no "missing-meta-before-write"
      // anomaly and no cascading SIGUSR1 restart on first launch.
      "browser": {
        "enabled": true,
        "headless": false,           // existing-user-compatible visible browser default
        "defaultProfile": "openclaw", // managed, isolated profile
        "profiles": crate::clawd::gateway_client::knapsack_agent_browser_profiles()
      },
      "plugins": {
        "allow": KNAPSACK_REQUIRED_PLUGINS,
        "slots": {
          "memory": "none"
        }
      },
      "tools": {
        "allow": knapsack_tools_allow(),
        "deny": ["canvas", "nodes", "cron", "gateway"],
        "sessions": {"visibility": "self"},
        "elevated": {"enabled": false},
        "exec": {"applyPatch": {"enabled": true}},
        "media": {"image": {"enabled": true}},
        "sandbox": {
          "tools": {
            "deny": ["canvas", "nodes", "cron", "gateway"],
            "allow": knapsack_sandbox_tools_allow()
          }
        }
      }
    });
    if !agents_defaults.is_null() {
      if let Some(model) = agents_defaults.pointer("/defaults/model").cloned() {
        default_config
          .pointer_mut("/agents/defaults")
          .unwrap()
          .as_object_mut()
          .unwrap()
          .insert("model".to_string(), model);
      }
    }
    if tokens.active_provider.as_deref() == Some("knapsack")
      && upsert_knapsack_local_provider_config(&mut default_config, Some("default"))
    {
      eprintln!("[clawd/service] Added knapsack-local provider config to default gateway config");
    }
    match fs::write(
      &config_path,
      serde_json::to_string_pretty(&default_config).unwrap_or_default(),
    ) {
      Ok(_) => eprintln!(
        "[clawd/service] Created default config at {}",
        config_path.display()
      ),
      Err(e) => eprintln!(
        "[clawd/service] WARNING: Failed to create config at {}: {}",
        config_path.display(),
        e
      ),
    }
    harden_file_permissions(&config_path);
  } else {
    harden_file_permissions(&config_path);
    // Patch existing configs to ensure required fields are present.
    if let Ok(existing) = fs::read_to_string(&config_path) {
      if let Ok(mut cfg_val) = serde_json::from_str::<serde_json::Value>(&existing) {
        let mut patched = false;

        // Snapshot restart-sensitive fields before any mutations.
        // gateway.auth.mode and gateway.tailscale trigger a full gateway
        // restart when changed; preserve them so none of the patches below
        // can silently drop them and cause "deferring until N tasks complete".
        let saved_auth_mode = cfg_val.pointer("/gateway/auth/mode").cloned();
        let saved_tailscale = cfg_val.pointer("/gateway/tailscale").cloned();

        // Ensure gateway.auth.token matches tokens.json
        let config_token = cfg_val
          .pointer("/gateway/auth/token")
          .and_then(|v| v.as_str())
          .unwrap_or("");
        if config_token != tokens.gateway_token.trim() {
          if cfg_val.get("gateway").is_none() {
            cfg_val
              .as_object_mut()
              .unwrap()
              .insert("gateway".to_string(), serde_json::json!({}));
          }
          if cfg_val.pointer("/gateway/auth").is_none() {
            cfg_val
              .pointer_mut("/gateway")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("auth".to_string(), serde_json::json!({}));
          }
          cfg_val
            .pointer_mut("/gateway/auth")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
              "token".to_string(),
              serde_json::json!(tokens.gateway_token.trim()),
            );
          eprintln!("[clawd/service] Synced gateway.auth.token in config to match tokens.json");
          patched = true;
        }

        // Ensure gateway.auth.mode is explicitly set.
        // The gateway's maybePersistAutoGeneratedGatewayInstallToken() defaults
        // absent auth.mode to "token" and writes the config back.  The reload
        // diff then sees auth.mode as a new field under the "gateway" prefix and
        // triggers a full restart — which gets deferred indefinitely when tasks
        // are running.  Writing "token" here means the gateway's normalization
        // finds the value already present and the diff is clean.
        // Only set if absent; never overwrite "tailscale" or other auth modes.
        if cfg_val.pointer("/gateway/auth/mode").is_none() {
          if cfg_val.get("gateway").is_none() {
            cfg_val
              .as_object_mut()
              .unwrap()
              .insert("gateway".to_string(), serde_json::json!({}));
          }
          if cfg_val.pointer("/gateway/auth").is_none() {
            cfg_val
              .pointer_mut("/gateway")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("auth".to_string(), serde_json::json!({}));
          }
          cfg_val
            .pointer_mut("/gateway/auth")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("mode".to_string(), serde_json::json!("token"));
          eprintln!("[clawd/service] Set gateway.auth.mode to \"token\" (was absent — prevents spurious restart)");
          patched = true;
        }

        // Ensure plugins.slots.memory is set to "none"
        let current_memory = cfg_val
          .pointer("/plugins/slots/memory")
          .and_then(|v| v.as_str())
          .unwrap_or("");
        if current_memory != "none" {
          if cfg_val.get("plugins").is_none() {
            cfg_val
              .as_object_mut()
              .unwrap()
              .insert("plugins".to_string(), serde_json::json!({}));
          }
          if cfg_val.pointer("/plugins/slots").is_none() {
            cfg_val
              .pointer_mut("/plugins")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("slots".to_string(), serde_json::json!({}));
          }
          cfg_val
            .pointer_mut("/plugins/slots")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("memory".to_string(), serde_json::json!("none"));
          eprintln!("[clawd/service] Patched plugins.slots.memory to \"none\"");
          patched = true;
        }

        if ensure_knapsack_plugin_allowlist(&mut cfg_val) {
          patched = true;
        }
        if ensure_knapsack_session_isolation(
          &mut cfg_val,
          docker_sandbox_available,
          force_docker_mode,
        ) {
          eprintln!(
            "[clawd/service] Patched shared-channel isolation (per-peer sessions; Docker sandbox available={})",
            docker_sandbox_available
          );
          patched = true;
        }
        if ensure_knapsack_sandbox_browser_host_control(&mut cfg_val) {
          eprintln!(
            "[clawd/service] Allowed sandboxed Scout sessions to use the managed host browser"
          );
          patched = true;
        }
        if ensure_knapsack_channel_runtime_defaults(&mut cfg_val) {
          patched = true;
        }
        if ensure_knapsack_snowflake_mcp_server(&mut cfg_val, &clawdbot_home) {
          eprintln!("[clawd/service] Patched mcp.servers.snowflake");
          patched = true;
        }
        if ensure_knapsack_studio_mcp_server(&mut cfg_val, &clawdbot_home) {
          eprintln!("[clawd/service] Patched mcp.servers.studio");
          patched = true;
        }
        if ensure_knapsack_tool_allow(&mut cfg_val) {
          patched = true;
        }
        if ensure_knapsack_studio_tool_allow(&mut cfg_val) {
          patched = true;
        }
        if ensure_knapsack_agent_defaults(&mut cfg_val, &clawdbot_home) {
          patched = true;
        }
        if reconcile_default_agent_model_config(&mut cfg_val) {
          patched = true;
        }
        if tokens.active_provider.as_deref() == Some("knapsack")
          && upsert_knapsack_local_provider_config(&mut cfg_val, Some("default"))
        {
          eprintln!("[clawd/service] Patched knapsack-local provider config");
          patched = true;
        }

        // Ensure browser.enabled is true
        let browser_enabled = cfg_val
          .pointer("/browser/enabled")
          .and_then(|v| v.as_bool())
          .unwrap_or(false);
        if !browser_enabled {
          if cfg_val.get("browser").is_none() {
            cfg_val
              .as_object_mut()
              .unwrap()
              .insert("browser".to_string(), serde_json::json!({}));
          }
          cfg_val
            .pointer_mut("/browser")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("enabled".to_string(), serde_json::json!(true));
          eprintln!("[clawd/service] Patched browser.enabled to true");
          patched = true;
        }

        // Preserve an explicit Settings choice; default existing users to the
        // visible managed browser when the field is absent.
        let browser_headless = cfg_val
          .pointer("/browser/headless")
          .and_then(|v| v.as_bool());
        if browser_headless.is_none() {
          cfg_val
            .pointer_mut("/browser")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("headless".to_string(), serde_json::json!(false));
          eprintln!("[clawd/service] Defaulted browser.headless to false");
          patched = true;
        }

        // Set default profile to "openclaw"
        let current_profile = cfg_val
          .pointer("/browser/defaultProfile")
          .and_then(|v| v.as_str())
          .unwrap_or("chrome")
          .to_string();
        if current_profile == "chrome"
          || current_profile == "knapsack"
          || current_profile.is_empty()
        {
          cfg_val
            .pointer_mut("/browser")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("defaultProfile".to_string(), serde_json::json!("openclaw"));
          eprintln!(
            "[clawd/service] Patched browser.defaultProfile from {:?} to openclaw",
            current_profile
          );
          patched = true;
        }

        // Clean up browser.hideAutomationBanner
        if cfg_val.pointer("/browser/hideAutomationBanner").is_some() {
          cfg_val
            .pointer_mut("/browser")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("hideAutomationBanner");
          eprintln!("[clawd/service] Removed invalid browser.hideAutomationBanner key from config");
          patched = true;
        }

        // Migrate non-Ollama agents.defaults.model strings to object form.
        // Ollama stays as an explicit provider/model string for startup
        // stability while provider discovery is still warming up.
        if let Some(model_val) = cfg_val.pointer("/agents/defaults/model") {
          if model_val.is_string() {
            let model_str = model_val.as_str().unwrap_or("").to_string();
            if model_str.starts_with("ollama/") {
              eprintln!("[clawd/service] Preserved Ollama agents.defaults.model string form");
            } else if let Some(defaults) = cfg_val
              .pointer_mut("/agents/defaults")
              .and_then(|v| v.as_object_mut())
            {
              defaults.insert(
                "model".to_string(),
                serde_json::json!({"primary": model_str}),
              );
              eprintln!(
                "[clawd/service] Migrated agents.defaults.model from string to object form"
              );
              patched = true;
            }
          }
        }

        // Ensure agents.defaults.model.primary refers to a provider whose key
        // is actually available.  Without this, a stored model whose provider
        // key has been removed (or a missing model entry on first launch
        // after the user configured a non-OpenAI key) falls through to the
        // gateway's compiled default of openai/gpt-5.4 and every request
        // fails with "No API key found for provider openai".
        //
        // Read both string and object forms (regression guard from CLAUDE.md):
        // service.rs writes {"primary": "..."} while older code wrote a bare
        // string.  Copy to owned string so the borrow ends before we mutate.
        let current_primary: String = cfg_val
          .pointer("/agents/defaults/model")
          .and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Object(o) => o
              .get("primary")
              .and_then(|p| p.as_str())
              .map(|s| s.to_string()),
            _ => None,
          })
          .unwrap_or_default();
        let needs_model_fix =
          current_primary.trim().is_empty() || !model_ref_has_key(current_primary.trim());
        if needs_model_fix && any_provider_key_available() {
          let new_model = crate::clawd::gateway_client::resolve_default_model();
          if new_model != current_primary {
            // Ensure agents.defaults exists, in two separate borrows so each
            // mutable borrow of cfg_val is released before the next starts.
            if cfg_val.pointer("/agents").is_none() {
              cfg_val
                .as_object_mut()
                .unwrap()
                .insert("agents".to_string(), serde_json::json!({}));
            }
            if cfg_val.pointer("/agents/defaults").is_none() {
              cfg_val
                .pointer_mut("/agents")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("defaults".to_string(), serde_json::json!({}));
            }
            cfg_val
              .pointer_mut("/agents/defaults")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert(
                "model".to_string(),
                crate::clawd::gateway_client::build_model_config(),
              );
            eprintln!(
              "[clawd/service] Patched agents.defaults.model.primary: {:?} → '{}' (provider key mismatch)",
              current_primary, new_model
            );
            patched = true;
          }
        }

        // On macOS, enable Peekaboo and Codex Computer Use as bundled skills
        if cfg!(target_os = "macos") {
          let required_allowlist = ["peekaboo", "computer-use"];
          let allow_bundled = cfg_val
            .pointer("/skills/allowBundled")
            .and_then(|v| v.as_array());
          let missing = required_allowlist
            .iter()
            .filter(|skill_name| {
              allow_bundled.map_or(true, |arr| {
                !arr.iter().any(|entry| entry.as_str() == Some(*skill_name))
              })
            })
            .collect::<Vec<_>>();
          if !missing.is_empty() {
            if cfg_val.get("skills").is_none() {
              cfg_val
                .as_object_mut()
                .unwrap()
                .insert("skills".to_string(), serde_json::json!({}));
            }
            let skills = cfg_val
              .pointer_mut("/skills")
              .unwrap()
              .as_object_mut()
              .unwrap();
            if let Some(allow_bundled_arr) = skills
              .get_mut("allowBundled")
              .and_then(|v| v.as_array_mut())
            {
              for skill_name in missing {
                allow_bundled_arr.push(serde_json::json!(*skill_name));
              }
            } else {
              skills.insert(
                "allowBundled".to_string(),
                serde_json::json!(required_allowlist),
              );
            }
            eprintln!(
              "[clawd/service] Added required macOS bundled skills to skills.allowBundled (peekaboo + computer-use)"
            );
            patched = true;
          }
        }

        // On Linux, set browser.noSandbox = true
        if cfg!(target_os = "linux") {
          let no_sandbox = cfg_val
            .pointer("/browser/noSandbox")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
          if !no_sandbox {
            cfg_val
              .pointer_mut("/browser")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("noSandbox".to_string(), serde_json::json!(true));
            eprintln!("[clawd/service] Patched browser.noSandbox to true (Linux)");
            patched = true;
          }
        }

        // Ensure browser tool is allowed in normal mode
        if cfg_val.get("tools").is_none() {
          cfg_val
            .as_object_mut()
            .unwrap()
            .insert("tools".to_string(), serde_json::json!({}));
        }
        let deny_exists = cfg_val
          .pointer("/tools/deny")
          .and_then(|v| v.as_array())
          .is_some();
        if deny_exists {
          let browser_denied = cfg_val
            .pointer("/tools/deny")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|item| item.as_str() == Some("browser")))
            .unwrap_or(false);
          if browser_denied {
            if let Some(deny_arr) = cfg_val
              .pointer_mut("/tools/deny")
              .and_then(|v| v.as_array_mut())
            {
              deny_arr.retain(|item| item.as_str() != Some("browser"));
              eprintln!("[clawd/service] Removed browser from tools.deny");
              patched = true;
            }
          }
        } else {
          cfg_val
            .pointer_mut("/tools")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
              "deny".to_string(),
              serde_json::json!(["canvas", "nodes", "cron", "gateway"]),
            );
          eprintln!("[clawd/service] Created tools.deny (without browser)");
          patched = true;
        }

        // Ensure "browser" is in tools.allow
        let browser_tool_allowed = cfg_val
          .pointer("/tools/allow")
          .and_then(|v| v.as_array())
          .map(|arr| arr.iter().any(|item| item.as_str() == Some("browser")))
          .unwrap_or(false);
        if !browser_tool_allowed {
          let tools = cfg_val
            .pointer_mut("/tools")
            .unwrap()
            .as_object_mut()
            .unwrap();
          if let Some(allow) = tools.get_mut("allow").and_then(|v| v.as_array_mut()) {
            allow.push(serde_json::json!("browser"));
          } else {
            tools.insert("allow".to_string(), serde_json::json!(["browser"]));
          }
          eprintln!("[clawd/service] Added browser to tools.allow");
          patched = true;
        }

        // Enable image understanding
        let image_understanding_enabled = cfg_val
          .pointer("/tools/media/image/enabled")
          .and_then(|v| v.as_bool())
          .unwrap_or(false);
        if !image_understanding_enabled {
          if cfg_val.get("tools").is_none() {
            cfg_val
              .as_object_mut()
              .unwrap()
              .insert("tools".to_string(), serde_json::json!({}));
          }
          let tools = cfg_val
            .pointer_mut("/tools")
            .unwrap()
            .as_object_mut()
            .unwrap();
          if !tools.contains_key("media") {
            tools.insert("media".to_string(), serde_json::json!({}));
          }
          let media = cfg_val
            .pointer_mut("/tools/media")
            .unwrap()
            .as_object_mut()
            .unwrap();
          if !media.contains_key("image") {
            media.insert("image".to_string(), serde_json::json!({}));
          }
          cfg_val
            .pointer_mut("/tools/media/image")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("enabled".to_string(), serde_json::json!(true));
          eprintln!("[clawd/service] Enabled tools.media.image for photo understanding");
          patched = true;
        }

        // Ensure browser + explicit web tools are allowed.
        if let Some(allow_arr) = cfg_val.pointer("/tools/allow").and_then(|v| v.as_array()) {
          let mut missing_web_allow = Vec::new();
          for tool in ["browser", "web_fetch", "web_search", "group:web"] {
            if !allow_arr.iter().any(|item| item.as_str() == Some(tool)) {
              missing_web_allow.push(tool);
            }
          }
          if !missing_web_allow.is_empty() {
            if let Some(arr) = cfg_val
              .pointer_mut("/tools/allow")
              .and_then(|v| v.as_array_mut())
            {
              for tool in &missing_web_allow {
                arr.push(serde_json::json!(tool));
              }
            }
            eprintln!(
              "[clawd/service] Added {:?} to tools.allow",
              missing_web_allow
            );
            patched = true;
          }
        }

        // Keep the web_search provider unset when no explicit provider or
        // API-backed credential exists. DuckDuckGo remains available as an
        // explicit opt-in, but we should not silently pin fresh installs to a
        // brittle HTML-based provider that is prone to CAPTCHA challenges.
        let search_provider = cfg_val
          .pointer("/tools/web/search/provider")
          .and_then(|v| v.as_str())
          .unwrap_or("")
          .trim()
          .to_string();
        let search_api_key_present = cfg_val
          .pointer("/tools/web/search/apiKey")
          .and_then(|v| v.as_str())
          .map(|s| !s.trim().is_empty())
          .unwrap_or(false);
        let brave_plugin_key_present = cfg_val
          .pointer("/plugins/entries/brave/config/webSearch/apiKey")
          .and_then(|v| v.as_str())
          .map(|s| !s.trim().is_empty())
          .unwrap_or(false);
        let brave_env_present = std::env::var("BRAVE_API_KEY")
          .map(|s| !s.trim().is_empty())
          .unwrap_or(false);
        let has_api_search_provider =
          search_api_key_present || brave_plugin_key_present || brave_env_present;

        if search_provider.is_empty() && !has_api_search_provider {
          if cfg_val.pointer("/tools/web").is_none() {
            cfg_val
              .pointer_mut("/tools")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("web".to_string(), serde_json::json!({}));
          }
          if cfg_val.pointer("/tools/web/search").is_none() {
            cfg_val
              .pointer_mut("/tools/web")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("search".to_string(), serde_json::json!({}));
          }
          eprintln!(
            "[clawd/service] No API-backed web_search provider configured; leaving provider unset and relying on browser fallback"
          );
        }

        // Ensure exec/process/file tools are in allow. Use group:fs instead
        // of individual file tools so gateway_client does not have to clean
        // them up after the gateway is already watching the config file.
        let exec_tools = ["exec", "process", "group:fs"];
        if let Some(allow_arr) = cfg_val
          .pointer_mut("/tools/allow")
          .and_then(|v| v.as_array_mut())
        {
          let covered_by_group_fs = ["read", "write", "edit", "apply_patch"];
          let before_len = allow_arr.len();
          allow_arr.retain(|item| {
            item
              .as_str()
              .map(|s| !covered_by_group_fs.contains(&s))
              .unwrap_or(true)
          });
          if allow_arr.len() != before_len {
            eprintln!(
              "[clawd/service] Cleaned up individual file tool entries (now covered by group:fs)"
            );
            patched = true;
          }

          for tool_name in &exec_tools {
            let already = allow_arr
              .iter()
              .any(|item| item.as_str() == Some(tool_name));
            if !already {
              allow_arr.push(serde_json::json!(tool_name));
              eprintln!("[clawd/service] Added {} to tools.allow", tool_name);
              patched = true;
            }
          }
        }

        // Ensure sandbox tools path exists
        if cfg_val.get("tools").is_none() {
          cfg_val
            .as_object_mut()
            .unwrap()
            .insert("tools".to_string(), serde_json::json!({}));
        }
        if cfg_val.pointer("/tools/sandbox").is_none() {
          cfg_val
            .pointer_mut("/tools")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("sandbox".to_string(), serde_json::json!({}));
        }
        if cfg_val.pointer("/tools/sandbox/tools").is_none() {
          cfg_val
            .pointer_mut("/tools/sandbox")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("tools".to_string(), serde_json::json!({}));
        }

        // Sandbox deny list
        let sandbox_tools_to_unblock = ["browser", "web_fetch", "web_search", "group:web"];
        if let Some(deny_arr) = cfg_val
          .pointer("/tools/sandbox/tools/deny")
          .and_then(|v| v.as_array())
        {
          let has_blocked = deny_arr.iter().any(|item| {
            item
              .as_str()
              .map(|s| sandbox_tools_to_unblock.contains(&s))
              .unwrap_or(false)
          });
          if has_blocked {
            if let Some(deny_arr_mut) = cfg_val
              .pointer_mut("/tools/sandbox/tools/deny")
              .and_then(|v| v.as_array_mut())
            {
              deny_arr_mut.retain(|item| {
                item
                  .as_str()
                  .map(|s| !sandbox_tools_to_unblock.contains(&s))
                  .unwrap_or(true)
              });
              eprintln!("[clawd/service] Removed browser/web tools from tools.sandbox.tools.deny");
              patched = true;
            }
          }
        } else {
          cfg_val
            .pointer_mut("/tools/sandbox/tools")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
              "deny".to_string(),
              serde_json::json!(["canvas", "nodes", "cron", "gateway"]),
            );
          eprintln!("[clawd/service] Created tools.sandbox.tools.deny (without browser)");
          patched = true;
        }

        // Sandbox allow list
        if let Some(allow_arr) = cfg_val
          .pointer("/tools/sandbox/tools/allow")
          .and_then(|v| v.as_array())
        {
          let has_browser = allow_arr
            .iter()
            .any(|item| item.as_str() == Some("browser"));
          let has_web_fetch = allow_arr
            .iter()
            .any(|item| item.as_str() == Some("web_fetch"));
          let has_web_search = allow_arr
            .iter()
            .any(|item| item.as_str() == Some("web_search"));
          let has_group_web = allow_arr
            .iter()
            .any(|item| item.as_str() == Some("group:web"));
          let mut needs_add = Vec::new();
          if !has_browser {
            needs_add.push("browser");
          }
          if !has_web_fetch {
            needs_add.push("web_fetch");
          }
          if !has_web_search {
            needs_add.push("web_search");
          }
          if !has_group_web {
            needs_add.push("group:web");
          }
          if !needs_add.is_empty() {
            if let Some(arr) = cfg_val
              .pointer_mut("/tools/sandbox/tools/allow")
              .and_then(|v| v.as_array_mut())
            {
              for tool in &needs_add {
                arr.push(serde_json::json!(tool));
              }
              eprintln!(
                "[clawd/service] Added {:?} to tools.sandbox.tools.allow",
                needs_add
              );
              patched = true;
            }
          }
        } else {
          cfg_val
            .pointer_mut("/tools/sandbox/tools")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
              "allow".to_string(),
              serde_json::json!([
                "exec",
                "process",
                "read",
                "write",
                "edit",
                "apply_patch",
                "image",
                "sessions_list",
                "sessions_history",
                "sessions_send",
                "sessions_spawn",
                "session_status",
                "browser",
                "group:web"
              ]),
            );
          eprintln!("[clawd/service] Created tools.sandbox.tools.allow (with browser + group:web)");
          patched = true;
        }

        // Ensure gateway.controlUi.allowInsecureAuth = true so local desktop
        // control surfaces can bootstrap with operator scopes using the shared
        // token without device-pairing.
        // The gateway only applies this to loopback connections so it does not
        // weaken remote access.
        let control_ui_allow_insecure = cfg_val
          .pointer("/gateway/controlUi/allowInsecureAuth")
          .and_then(|v| v.as_bool())
          .unwrap_or(false);
        if !control_ui_allow_insecure {
          if cfg_val.get("gateway").is_none() {
            cfg_val
              .as_object_mut()
              .unwrap()
              .insert("gateway".to_string(), serde_json::json!({}));
          }
          let gw = cfg_val
            .pointer_mut("/gateway")
            .unwrap()
            .as_object_mut()
            .unwrap();
          if !gw.contains_key("controlUi") {
            gw.insert("controlUi".to_string(), serde_json::json!({}));
          }
          cfg_val
            .pointer_mut("/gateway/controlUi")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("allowInsecureAuth".to_string(), serde_json::json!(true));
          patched = true;
        }

        // Ensure the Tauri app origins are in gateway.controlUi.allowedOrigins
        // so the frontend WebSocket connects without CONTROL_UI_ORIGIN_NOT_ALLOWED.
        {
          const REQUIRED_ORIGINS: &[&str] = &["tauri://localhost", "http://localhost:1420"];
          let existing: Vec<String> = cfg_val
            .pointer("/gateway/controlUi/allowedOrigins")
            .and_then(|v| v.as_array())
            .map(|arr| {
              arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
            })
            .unwrap_or_default();
          let missing: Vec<&str> = REQUIRED_ORIGINS
            .iter()
            .filter(|&&o| !existing.iter().any(|e| e == o))
            .copied()
            .collect();
          if !missing.is_empty() {
            if cfg_val.get("gateway").is_none() {
              cfg_val
                .as_object_mut()
                .unwrap()
                .insert("gateway".to_string(), serde_json::json!({}));
            }
            let gw = cfg_val
              .pointer_mut("/gateway")
              .unwrap()
              .as_object_mut()
              .unwrap();
            if !gw.contains_key("controlUi") {
              gw.insert("controlUi".to_string(), serde_json::json!({}));
            }
            let mut merged = existing;
            merged.extend(missing.iter().map(|s| s.to_string()));
            cfg_val
              .pointer_mut("/gateway/controlUi")
              .unwrap()
              .as_object_mut()
              .unwrap()
              .insert("allowedOrigins".to_string(), serde_json::json!(merged));
            eprintln!(
              "[clawd/service] Patched gateway.controlUi.allowedOrigins to include Tauri origins"
            );
            patched = true;
          }
        }

        // Remove gateway.controlUi.dangerouslyAllowHostHeaderOriginFallback.
        // This flag was set as a break-glass workaround in older configs before
        // the proper allowedOrigins fix was in place.  It weakens origin checks
        // and is no longer needed now that allowedOrigins is managed above.
        if cfg_val
          .pointer("/gateway/controlUi/dangerouslyAllowHostHeaderOriginFallback")
          .and_then(|v| v.as_bool())
          .unwrap_or(false)
        {
          if let Some(cui) = cfg_val
            .pointer_mut("/gateway/controlUi")
            .and_then(|v| v.as_object_mut())
          {
            cui.remove("dangerouslyAllowHostHeaderOriginFallback");
            eprintln!("[clawd/service] Removed gateway.controlUi.dangerouslyAllowHostHeaderOriginFallback (replaced by allowedOrigins)");
            patched = true;
          }
        }

        // ── Auto-heal allowlist channels ──────────────────────────────
        // Must run AFTER other patches so that the in-memory cfg_val is
        // already up-to-date before we persist it.
        // Track separately: channel fixes MUST always reach disk (even while
        // the gateway is running) because an invalid channel entry causes every
        // subsequent config reload to fail — a worse outcome than the anomaly.
        let channels_sanitized = sanitize_channel_allowlist_configs(&mut cfg_val)
          | sanitize_rejected_legacy_config_keys(&mut cfg_val);
        if channels_sanitized {
          patched = true;
        }

        // Restore restart-sensitive fields before any write — these are no-ops
        // under normal operation but guard against a future patch accidentally
        // dropping them and triggering "deferring until N tasks complete".
        if let Some(auth_mode) = saved_auth_mode {
          if cfg_val.pointer("/gateway/auth/mode") != Some(&auth_mode) {
            if let Some(auth) = cfg_val
              .pointer_mut("/gateway/auth")
              .and_then(|v| v.as_object_mut())
            {
              auth.insert("mode".to_string(), auth_mode);
            }
          }
        }
        if let Some(tailscale) = saved_tailscale {
          if cfg_val.pointer("/gateway/tailscale") != Some(&tailscale) {
            if let Some(gw) = cfg_val
              .pointer_mut("/gateway")
              .and_then(|v| v.as_object_mut())
            {
              gw.insert("tailscale".to_string(), tailscale);
            }
          }
        }

        if patched {
          // Skip direct file write if the gateway is already running AND we
          // only have non-critical patches (browser settings, token sync, tools).
          // The config.patch RPC in connect_and_handshake handles those via RPC
          // without touching the file, avoiding the "Config overwrite /
          // missing-meta-before-write" anomaly and an unnecessary SIGUSR1 reload.
          //
          // Exception: channel sanitization always writes — invalid channel
          // entries cause gateway config reloads to fail entirely, so the fix
          // must reach disk even if it triggers the anomaly.
          let gateway_live = gateway_client::is_gateway_port_open().await;
          if gateway_live && !channels_sanitized {
            eprintln!(
              "[clawd/service] Config needs patching but gateway is live — \
               skipping file write to avoid anomaly; config.patch RPC will apply changes"
            );
          } else {
            match fs::write(
              &config_path,
              serde_json::to_string_pretty(&cfg_val).unwrap_or_default(),
            ) {
              Ok(_) => eprintln!("[clawd/service] Config patched successfully"),
              Err(e) => eprintln!("[clawd/service] WARNING: Failed to patch config: {}", e),
            }
            harden_file_permissions(&config_path);
          }
        }
      }
    }
  }

  sync_portable_api_key_auth_config(app_handle, &tokens)?;
  eprintln!(
    "[clawd/service] prepare_gateway_config: local config ready in {}ms",
    prepare_started.elapsed().as_millis()
  );

  if sanitize_bundled_plugin_install_state(&clawdbot_home) {
    eprintln!(
      "[clawd/service] Repaired stale bundled plugin install state before gateway launch"
    );
  }
  eprintln!(
    "[clawd/service] prepare_gateway_config: bundled plugin state checked in {}ms",
    prepare_started.elapsed().as_millis()
  );

  // Keep the startup-critical root locked down immediately, but run the
  // recursive sweep off the launch path. Large state trees can contain
  // hundreds of thousands of files, and blocking here can consume the whole
  // 10s first-launch readiness budget before the gateway is even started.
  schedule_state_subtree_hardening(&clawdbot_home, "prepare_gateway_config app state");

  if should_manage_global_cli_state(qa_direct_gateway_mode()) {
    // ── Auto-heal global ~/.openclaw/openclaw.json ──────────────────
    // The global config is used by the CLI (`openclaw logs`, `status`, etc.)
    // and is separate from the app runtime config above. Patch it too so
    // CLI commands never hit a fatal allowlist validation error.
    if let Some(home_dir) = dirs::home_dir() {
      let global_state_dir = home_dir.join(".openclaw");
      let global_config_path = global_state_dir.join("openclaw.json");
      if global_config_path.exists() {
        sanitize_config_file_allowlist(&global_config_path, None);
      }
      if global_state_dir.exists() {
        schedule_state_subtree_hardening(&global_state_dir, "prepare_gateway_config global state");
      }
    }
  }

  // ── TOOLS.md workspace setup ──────────────────────────────────────
  let workspace_path = {
    let cfg_str = fs::read_to_string(&config_path).unwrap_or_default();
    let cfg_val: serde_json::Value =
      serde_json::from_str(&cfg_str).unwrap_or(serde_json::json!({}));
    cfg_val
      .pointer("/agents/defaults/workspace")
      .and_then(|v| v.as_str())
      .map(|s| {
        if s.starts_with("~/") {
          let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
          home.join(&s[2..])
        } else {
          PathBuf::from(s)
        }
      })
      .unwrap_or_else(|| {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        home.join(".openclaw").join("workspace")
      })
  };

  if let Err(e) = ensure_dir(&workspace_path) {
    eprintln!(
      "[clawd/service] WARNING: Failed to create workspace dir: {}",
      e
    );
  }

  let tools_md_path = workspace_path.join("TOOLS.md");
  match gateway_client::ensure_tools_md_at(&tools_md_path) {
    Ok(true) => eprintln!(
      "[clawd/service] Created workspace TOOLS.md at {}",
      tools_md_path.display()
    ),
    Ok(false) => {}
    Err(e) => eprintln!("[clawd/service] WARNING: Failed to write TOOLS.md: {}", e),
  }
  eprintln!(
    "[clawd/service] prepare_gateway_config: workspace ready in {}ms",
    prepare_started.elapsed().as_millis()
  );

  // ── Build program args ────────────────────────────────────────────
  let program_args = vec![
    node_path.to_string_lossy().to_string(),
    clawdbot_entry.to_string_lossy().to_string(),
    "gateway".to_string(),
    "run".to_string(),
    "--allow-unconfigured".to_string(),
    "--bind".to_string(),
    "loopback".to_string(),
    "--auth".to_string(),
    "token".to_string(),
    "--token".to_string(),
    tokens.gateway_token.clone(),
    "--port".to_string(),
    "18789".to_string(),
  ];

  // ── Build environment variables ───────────────────────────────────
  let bundled_plugins_dir = bundled_plugins_dir(app_handle);
  let bundled_plugins_dir_str = bundled_plugins_dir.to_string_lossy().to_string();
  let configured_channel_fallback_ids = configured_channel_fallback_ids(&config_path);
  let configured_plugin_discovery_allowlist = configured_plugin_discovery_allowlist(&config_path);

  std::env::set_var(
    "OPENCLAW_BUNDLED_CHANNEL_FALLBACK_IDS",
    &configured_channel_fallback_ids,
  );
  std::env::set_var(
    "OPENCLAW_PLUGIN_DISCOVERY_ALLOWLIST",
    &configured_plugin_discovery_allowlist,
  );

  let node_dir = node_path
    .parent()
    .map(|p| p.to_string_lossy().to_string())
    .unwrap_or_default();
  let path_separator = if cfg!(target_os = "windows") {
    ";"
  } else {
    ":"
  };
  let mut path_parts: Vec<String> = Vec::new();
  if !node_dir.is_empty() {
    path_parts.push(node_dir);
  }
  if cfg!(target_os = "windows") {
    // Add common Windows paths
    if let Ok(sys_path) = std::env::var("PATH") {
      for p in sys_path.split(';') {
        let s = p.to_string();
        if !s.is_empty() && !path_parts.contains(&s) {
          path_parts.push(s);
        }
      }
    }
  } else {
    // Standard system paths first, Homebrew last.  The bundled node directory
    // was prepended above, so putting /opt/homebrew/bin at the end prevents
    // Homebrew's node / npm from shadowing the bundled binary in any subprocess
    // the gateway spawns.  Homebrew tools that have no bundled equivalent (e.g.
    // signal-cli) are still discoverable via the trailing entry.
    for p in &[
      "/usr/local/bin",
      "/usr/bin",
      "/bin",
      "/usr/sbin",
      "/sbin",
      "/opt/homebrew/bin",
    ] {
      let s = p.to_string();
      if !path_parts.contains(&s) {
        path_parts.push(s);
      }
    }
  }
  let clawdbot_path = path_parts.join(path_separator);

  let user_home = dirs::home_dir()
    .map(|p| p.to_string_lossy().to_string())
    .unwrap_or_default();
  let plugin_stage_dir = PathBuf::from(&clawdbot_home_str)
    .join("plugin-runtime-deps")
    .to_string_lossy()
    .to_string();
  let openclaw_config_path = PathBuf::from(&clawdbot_home_str)
    .join("openclaw.json")
    .to_string_lossy()
    .to_string();
  let mut env = vec![
    ("PATH".to_string(), clawdbot_path),
    ("HOME".to_string(), user_home.clone()),
    ("OPENCLAW_HOME".to_string(), clawdbot_home_str.clone()),
    ("OPENCLAW_STATE_DIR".to_string(), clawdbot_home_str),
    ("OPENCLAW_CONFIG_PATH".to_string(), openclaw_config_path),
    (
      "OPENCLAW_GATEWAY_TOKEN".to_string(),
      tokens.gateway_token.clone(),
    ),
    (
      crate::server::auth::DESKTOP_API_TOKEN_ENV.to_string(),
      tokens.desktop_api_token.clone(),
    ),
    ("OPENCLAW_GATEWAY_PORT".to_string(), "18789".to_string()),
    ("OPENCLAW_PLUGIN_STAGE_DIR".to_string(), plugin_stage_dir),
    // Jiti's env parser treats JITI_FS_CACHE as a boolean, not a cache path.
    // Leaving it enabled writes node_modules/.cache/jiti under the signed app
    // resources bundle and invalidates macOS code signing after first launch.
    ("JITI_FS_CACHE".to_string(), "false".to_string()),
    (
      "OPENCLAW_BUNDLED_PLUGINS_DIR".to_string(),
      bundled_plugins_dir_str,
    ),
    (
      "OPENCLAW_DISABLE_BUNDLED_PLUGINS".to_string(),
      "0".to_string(),
    ),
    ("OPENCLAW_QUIET_CONFIG_VERSION".to_string(), "1".to_string()),
    ("OPENCLAW_DISABLE_BONJOUR".to_string(), "1".to_string()),
    (
      "OPENCLAW_BUNDLED_CHANNEL_FALLBACK_IDS".to_string(),
      configured_channel_fallback_ids,
    ),
    (
      "OPENCLAW_PLUGIN_DISCOVERY_ALLOWLIST".to_string(),
      configured_plugin_discovery_allowlist,
    ),
    // Keep optional network warmups/providers from delaying the local gateway
    // port. Channels can continue connecting after the UI is already usable.
    (
      "OPENCLAW_GATEWAY_STARTUP_WARMUP_TIMEOUT_MS".to_string(),
      "2000".to_string(),
    ),
    (
      "OPENCLAW_CHANNEL_STARTUP_HANDOFF_TIMEOUT_MS".to_string(),
      "3000".to_string(),
    ),
    (
      "OPENCLAW_DEFER_STARTUP_SIDECARS".to_string(),
      "1".to_string(),
    ),
    (
      "OPENCLAW_PROVIDER_AUTH_PREWARM_DELAY_MS".to_string(),
      "180000".to_string(),
    ),
    (
      "OPENCLAW_DESKTOP_MANAGED_GATEWAY".to_string(),
      "1".to_string(),
    ),
    ("OPENCLAW_DESKTOP_FAST_BIND".to_string(), "1".to_string()),
    (
      "OPENCLAW_DESKTOP_AUTO_START_CHANNELS".to_string(),
      "0".to_string(),
    ),
    (
      "OPENCLAW_CHANNEL_STARTUP_CONCURRENCY".to_string(),
      "1".to_string(),
    ),
    (
      "OPENCLAW_GATEWAY_STARTUP_TRACE".to_string(),
      "1".to_string(),
    ),
    // Prevents the clawdbot gateway's doctor/inspect flow from classifying this
    // plist as a legacy "clawdbot" service and moving it to Trash.  The inspector
    // checks for these two keys to recognise a plist as a current openclaw gateway.
    (
      "OPENCLAW_SERVICE_MARKER".to_string(),
      "openclaw".to_string(),
    ),
    ("OPENCLAW_SERVICE_KIND".to_string(), "gateway".to_string()),
    // Ensure Node.js resolves packages from the bundled flat node_modules
    // directory.  Without this, stale nested node_modules can cause
    // ERR_PACKAGE_PATH_NOT_EXPORTED errors.
    ("NODE_PATH".to_string(), {
      let mut nm = clawdbot_entry.clone();
      nm.pop(); // remove entry.js
      nm.pop(); // remove dist/
      nm.push("node_modules");
      nm.to_string_lossy().to_string()
    }),
  ];

  // On Windows, propagate critical system env vars.  The gateway child process
  // receives ONLY the env vars we pass (`.envs()` replaces the environment).
  // Without these the Node.js gateway can't find Chrome, create temp files,
  // or perform TLS/crypto operations.
  if cfg!(target_os = "windows") {
    env.push(("USERPROFILE".to_string(), user_home));
    // These are required for Chrome detection, temp dirs, TLS, and subprocesses
    let windows_vars = [
      "APPDATA",
      "LOCALAPPDATA",
      "PROGRAMFILES",
      "PROGRAMFILES(X86)",
      "ProgramW6432",
      "SystemRoot",
      "SystemDrive",
      "TEMP",
      "TMP",
      "COMSPEC",
      "NUMBER_OF_PROCESSORS",
      "PROCESSOR_ARCHITECTURE",
      "PATHEXT",
      "HOMEDRIVE",
      "HOMEPATH",
    ];
    for var in &windows_vars {
      if let Ok(val) = std::env::var(var) {
        if !val.is_empty() {
          env.push((var.to_string(), val));
        }
      }
    }
  }

  // Propagate LLM keys
  if let Some(k) = tokens.groq_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("GROQ_API_KEY", &k);
      env.push(("GROQ_API_KEY".to_string(), k));
    }
  }
  if let Some(k) = tokens.xai_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("XAI_API_KEY", &k);
      env.push(("XAI_API_KEY".to_string(), k));
    }
  }
  if let Some(k) = tokens.openai_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("OPENAI_API_KEY", &k);
      env.push(("OPENAI_API_KEY".to_string(), k));
    }
  }
  if let Some(k) = tokens.anthropic_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("ANTHROPIC_API_KEY", &k);
      env.push(("ANTHROPIC_API_KEY".to_string(), k));
    }
  }
  if let Some(k) = tokens.gemini_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("GEMINI_API_KEY", &k);
      std::env::set_var("GOOGLE_API_KEY", &k);
      env.push(("GEMINI_API_KEY".to_string(), k.clone()));
      env.push(("GOOGLE_API_KEY".to_string(), k));
    }
  }
  if tokens.ollama_enabled.unwrap_or(false) {
    propagate_ollama_env(&tokens);
    if let Some(key) = ollama_runtime_key(&tokens) {
      env.push(("OLLAMA_API_KEY".to_string(), key));
    }
    if let Some(m) = tokens.ollama_model.clone() {
      let m = m.trim().to_string();
      if !m.is_empty() {
        std::env::set_var("KNAPSACK_OLLAMA_MODEL", &m);
        env.push(("KNAPSACK_OLLAMA_MODEL".to_string(), m));
      }
    }
    let base_url = ollama_runtime_base_url(&tokens);
    env.push(("OLLAMA_HOST".to_string(), base_url));
  }
  // Propagate OpenRouter key
  if let Some(k) = tokens.openrouter_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("OPENROUTER_API_KEY", &k);
      env.push(("OPENROUTER_API_KEY".to_string(), k));
    }
  }
  // Propagate TrustedRouter key
  if let Some(k) = tokens.trustedrouter_api_key.clone() {
    let k = k.trim().to_string();
    if !k.is_empty() {
      std::env::set_var("TRUSTEDROUTER_API_KEY", &k);
      env.push(("TRUSTEDROUTER_API_KEY".to_string(), k));
    }
  }

  // Propagate active provider and model overrides so the gateway uses the
  // correct provider/model the user selected in the UI.
  if let Some(p) = tokens.active_provider.clone() {
    let p = p.trim().to_string();
    if !p.is_empty() {
      std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", &p);
      env.push(("KNAPSACK_ACTIVE_PROVIDER".to_string(), p));
    }
  }
  if let Some(m) = tokens.openai_model.clone() {
    env.push(("KNAPSACK_OPENAI_MODEL".to_string(), m));
  }
  if let Some(m) = tokens.anthropic_model.clone() {
    env.push(("KNAPSACK_ANTHROPIC_MODEL".to_string(), m));
  }
  if let Some(m) = tokens.gemini_model.clone() {
    env.push(("KNAPSACK_GEMINI_MODEL".to_string(), m));
  }
  if let Some(m) = tokens.groq_model.clone() {
    env.push(("KNAPSACK_GROQ_MODEL".to_string(), m));
  }
  if let Some(m) = tokens.xai_model.clone() {
    env.push(("KNAPSACK_XAI_MODEL".to_string(), m));
  }
  if let Some(m) = tokens.openrouter_model.clone() {
    env.push(("KNAPSACK_OPENROUTER_MODEL".to_string(), m));
  }
  if let Some(m) = tokens.knapsack_model.clone() {
    let m = m.trim().to_string();
    if !m.is_empty() {
      env.push(("KNAPSACK_KNAPSACK_MODEL".to_string(), m));
    }
  }

  if let Some(email) = tokens.knapsack_email.clone() {
    let email = email.trim().to_string();
    if !email.is_empty() {
      std::env::set_var("KNAPSACK_USER_EMAIL", &email);
      env.push(("KNAPSACK_USER_EMAIL".to_string(), email));
    }
  }
  if let Some(token) = tokens.knapsack_access_token.clone() {
    let token = token.trim().to_string();
    if !token.is_empty() {
      std::env::set_var("KNAPSACK_ACCESS_TOKEN", &token);
      env.push(("KNAPSACK_ACCESS_TOKEN".to_string(), token));
    }
  }
  if let Some(token) = tokens.knapsack_refresh_token.clone() {
    let token = token.trim().to_string();
    if !token.is_empty() {
      std::env::set_var("KNAPSACK_REFRESH_TOKEN", &token);
      env.push(("KNAPSACK_REFRESH_TOKEN".to_string(), token));
    }
  }

  if let Some(extra) = &tokens.extra_provider_keys {
    for (env_var, key) in extra {
      let key = key.trim().to_string();
      if !key.is_empty() && is_allowed_extra_env_var(env_var) {
        std::env::set_var(env_var, &key);
        env.push((env_var.clone(), key));
      }
    }
  }

  // Set gateway token and state dir in current Tauri process so that
  // gateway_client (ensure_browser_config, read_token_from_config, etc.)
  // can locate the config file and resolve the auth token.
  {
    let gw = tokens.gateway_token.trim();
    if !gw.is_empty() {
      std::env::set_var("OPENCLAW_GATEWAY_TOKEN", gw);
    }
  }
  {
    let home = app_clawdbot_home(app_handle);
    let home_str = home.to_string_lossy().to_string();
    std::env::set_var("OPENCLAW_HOME", &home_str);
    std::env::set_var("OPENCLAW_STATE_DIR", &home_str);
    std::env::set_var("OPENCLAW_CONFIG_PATH", home.join("openclaw.json"));
  }

  // Point the generic Clawdbot status/config surface at the gateway.
  {
    let mut cfg_guard = cfg.write().await;
    cfg_guard.base_url = Some("http://127.0.0.1:18789".to_string());
  }

  let is_bundled_node = node_path == bundled_node_path;
  let app_version = app_handle.package_info().version.to_string();
  let os_info = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);

  // On Windows CI/release builds the main clawdbot node_modules is packed into
  // node_modules.tar to stay under WiX's 65535-file CAB limit.  Extract it now
  // so NODE_PATH points at real files and gateway modules (e.g. chalk, jiti)
  // resolve correctly.  The clawdbot root is two directories above entry.js
  // (dist/entry.js → dist/ → clawdbot/).
  if let Some(clawdbot_root) = clawdbot_entry.parent().and_then(|p| p.parent()) {
    if should_mutate_bundled_clawdbot_runtime(clawdbot_root) {
      ensure_gateway_node_modules_ready(clawdbot_root)?;
      eprintln!(
        "[clawd/service] prepare_gateway_config: gateway node_modules ready in {}ms",
        prepare_started.elapsed().as_millis()
      );
    } else {
      eprintln!(
        "[clawd/service] Skipping bundled node_modules extraction in signed app bundle: {}",
        clawdbot_root.display()
      );
    }
  }

  // Install runtime deps for bundled plugins (e.g. grammy for telegram).
  // Must happen AFTER resource files are in place (i.e. here, not in beforeDevCommand).
  if cfg!(debug_assertions) {
    if DEBUG_PLUGIN_RUNTIME_DEPS_INSTALLED_ONCE.swap(true, Ordering::Relaxed) {
      eprintln!(
        "[clawd/service] dev plugin runtime deps already installed this run — skipping to avoid a self-heal/file-watcher restart loop"
      );
    } else if let Some(plugin_filter) = configured_channel_plugin_filter(&config_path) {
      install_bundled_plugin_runtime_deps(&node_path, &bundled_plugins_dir, Some(&plugin_filter));
      ensure_plugin_runtime_deps_openclaw_links(&clawdbot_home);
    }
  } else {
    let warm_node_path = node_path.clone();
    let warm_bundled_plugins_dir = bundled_plugins_dir.clone();
    let warm_clawdbot_home = app_clawdbot_home(app_handle);
    std::thread::spawn(move || {
      std::thread::sleep(std::time::Duration::from_secs(180));
      install_bundled_plugin_runtime_deps(&warm_node_path, &warm_bundled_plugins_dir, None);
      ensure_plugin_runtime_deps_openclaw_links(&warm_clawdbot_home);
    });
    eprintln!(
      "[clawd/service] prepare_gateway_config: bundled plugin deps warmup queued in {}ms",
      prepare_started.elapsed().as_millis()
    );
  }

  eprintln!(
    "[clawd/service] Knapsack v{} on {} — starting service ({})",
    app_version, os_info, LAUNCH_AGENT_LABEL
  );
  eprintln!(
    "[clawd/service] prepare_gateway_config: complete in {}ms",
    prepare_started.elapsed().as_millis()
  );

  Ok(ServiceSetup {
    node_path,
    is_bundled_node,
    program_args,
    env,
    app_version,
    os_info,
    working_dir: workspace_path,
  })
}

/// Enable/disable the background Clawdbot LaunchAgent.
///
/// On enable:
/// - write LaunchAgent plist
/// - bootstrap + kickstart
/// - auto-set in-memory Clawdbot gateway base_url
#[post("/api/clawd/service/enable")]
pub async fn set_service_enabled(
  app_handle: web::Data<tauri::AppHandle>,
  cfg: web::Data<SharedClawdbotConfig>,
  payload: web::Json<EnableServiceRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  #[cfg(not(any(target_os = "macos", target_os = "windows")))]
  {
    return HttpResponse::NotImplemented().json(EnableServiceResponse {
      success: false,
      enabled: payload.enabled,
      message: "Service management is not implemented for this platform".to_string(),
    });
  }

  if qa_local_only_mode() {
    eprintln!("[clawd/service] service management disabled in local-only QA");
    return HttpResponse::Ok().json(EnableServiceResponse {
      success: true,
      enabled: false,
      message: "Gateway service management is disabled for local-only QA".to_string(),
    });
  }

  let _lifecycle_guard = GATEWAY_LIFECYCLE_MUTEX.lock().await;

  #[cfg(target_os = "macos")]
  if payload.enabled {
    if let Some(grace_ms) = gateway_launch_grace_active() {
      {
        let mut cfg_guard = cfg.write().await;
        cfg_guard.base_url = Some("http://127.0.0.1:18789".to_string());
      }
      eprintln!(
        "[clawd/service] Enable request: gateway launch already in progress for {}ms; preserving startup",
        grace_ms
      );
      return HttpResponse::Ok().json(EnableServiceResponse {
        success: true,
        enabled: true,
        message: "Gateway startup is already in progress".to_string(),
      });
    }
    if gateway_tcp_port_open(std::time::Duration::from_millis(150)).await {
      {
        let mut cfg_guard = cfg.write().await;
        cfg_guard.base_url = Some("http://127.0.0.1:18789".to_string());
      }
      mark_gateway_launch_started();
      eprintln!("[clawd/service] Enable request: gateway already listening");
      return HttpResponse::Ok().json(EnableServiceResponse {
        success: true,
        enabled: true,
        message: "Gateway is already running".to_string(),
      });
    }
  }

  #[cfg(target_os = "windows")]
  {
    let enabled = payload.enabled;

    if enabled {
      // If a background restart is already in progress, wait for it to
      // finish rather than spawning a second gateway process.
      if GATEWAY_RESTART_IN_PROGRESS.load(Ordering::Relaxed) {
        eprintln!(
          "[clawd/service] Enable request: background restart already in progress; preserving startup"
        );
        return HttpResponse::Ok().json(EnableServiceResponse {
          success: true,
          enabled,
          message: "Gateway startup is already in progress".to_string(),
        });
      }
      if gateway_tcp_port_open(std::time::Duration::from_millis(150)).await {
        eprintln!(
          "[clawd/service] Enable request: gateway port is already bound during startup; preserving in-flight launch"
        );
        return HttpResponse::Ok().json(EnableServiceResponse {
          success: true,
          enabled,
          message: "Gateway startup is already in progress".to_string(),
        });
      }
      if let Some(grace_ms) = gateway_launch_grace_active() {
        eprintln!(
          "[clawd/service] Enable request: gateway launch already in progress for {}ms; preserving startup",
          grace_ms
        );
        return HttpResponse::Ok().json(EnableServiceResponse {
          success: true,
          enabled,
          message: "Gateway startup is already in progress".to_string(),
        });
      }
      let tracked_pid = GATEWAY_PID.load(Ordering::Relaxed);
      if tracked_pid > 0 && process_is_alive(tracked_pid) {
        if let Some(grace_ms) = gateway_launch_grace_active() {
          eprintln!(
          "[clawd/service] Enable request: gateway launch already in progress for {}ms; preserving startup",
          grace_ms
        );
          return HttpResponse::Ok().json(EnableServiceResponse {
            success: true,
            enabled,
            message: "Gateway startup is already in progress".to_string(),
          });
        }
      }

      let setup = match prepare_gateway_config(&app_handle, &cfg).await {
        Ok(s) => s,
        Err(e) => {
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: e,
          })
        }
      };

      if gateway_tcp_port_open(std::time::Duration::from_millis(150)).await {
        eprintln!(
          "[clawd/service] Enable request: gateway port became bound during setup; preserving in-flight launch"
        );
        *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup);
        return HttpResponse::Ok().json(EnableServiceResponse {
          success: true,
          enabled,
          message: "Gateway startup is already in progress".to_string(),
        });
      }
      if let Some(grace_ms) = gateway_launch_grace_active() {
        eprintln!(
          "[clawd/service] Enable request: gateway launch began during setup for {}ms; preserving in-flight launch",
          grace_ms
        );
        *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup);
        return HttpResponse::Ok().json(EnableServiceResponse {
          success: true,
          enabled,
          message: "Gateway startup is already in progress".to_string(),
        });
      }

      // Mark restart in progress so the health-check background task
      // doesn't race us by spawning a second gateway.
      GATEWAY_RESTART_IN_PROGRESS.store(true, Ordering::Relaxed);
      mark_gateway_launch_started();

      // Kill stale Chrome processes holding the CDP port
      kill_stale_clawdbot_chromes();

      // Kill any existing gateway on port 18789
      kill_process_on_port(18789);
      // Brief pause to let ports release
      std::thread::sleep(std::time::Duration::from_millis(500));

      // Clean up stale gateway lock files left behind by terminated processes.
      // On Windows the lock dir is %TEMP%/openclaw/
      {
        let lock_dir = std::env::temp_dir().join("openclaw");
        if lock_dir.is_dir() {
          if let Ok(entries) = fs::read_dir(&lock_dir) {
            for entry in entries.flatten() {
              let name = entry.file_name();
              let name_str = name.to_string_lossy();
              if name_str.starts_with("gateway.") && name_str.ends_with(".lock") {
                match fs::remove_file(entry.path()) {
                  Ok(_) => eprintln!(
                    "[clawd/service] Removed stale lock: {}",
                    entry.path().display()
                  ),
                  Err(e) => eprintln!(
                    "[clawd/service] WARNING: Failed to remove lock {}: {}",
                    entry.path().display(),
                    e
                  ),
                }
              }
            }
          }
        }
      }

      // Remove stale plugin runtime-deps locks so the new gateway doesn't wait
      // 5 minutes for a lock left by a previous crashed/killed process.
      remove_stale_plugin_runtime_deps_locks(&app_clawdbot_home(&app_handle));
      // Remove stale versioned plugin-runtime-deps dirs to prevent WhatsApp
      // (and other plugins) from crashing the gateway with ENOENT during
      // auth-store migration from old→new version staging directories.
      {
        let ver = read_clawdbot_bundle_version(&clawdbot_bundle_dir(&app_handle));
        remove_stale_plugin_runtime_deps_versions(&app_clawdbot_home(&app_handle), &ver);
        remove_incomplete_plugin_runtime_deps_dirs(&app_clawdbot_home(&app_handle), &ver);
      }

      // Doctor mutates the same runtime deps/config tree as gateway startup.
      // Keep it opt-in so it cannot race first-run dependency staging.
      if std::env::var_os("KNAPSACK_RUN_OPENCLAW_DOCTOR_ON_ENABLE").is_some() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW_DOCTOR: u32 = 0x08000000;
        let doctor_args = setup.program_args.clone();
        let doctor_env_map: Vec<(String, String)> = setup.env.clone();
        let doctor_dir = setup.working_dir.clone();
        std::thread::spawn(move || {
          let mut doctor_cmd = std::process::Command::new(&doctor_args[0]);
          doctor_cmd
            .arg(&doctor_args[1])
            .args(["doctor", "--fix"])
            .envs(doctor_env_map.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir(&doctor_dir)
            .creation_flags(CREATE_NO_WINDOW_DOCTOR);
          match doctor_cmd.output() {
            Ok(out) => {
              if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                  "[clawd/service] openclaw doctor --fix exited with {}: {}",
                  out.status,
                  stderr.chars().take(500).collect::<String>()
                );
              } else {
                eprintln!("[clawd/service] openclaw doctor --fix completed successfully");
              }
            }
            Err(e) => eprintln!(
              "[clawd/service] WARNING: failed to run openclaw doctor --fix: {}",
              e
            ),
          }
        });
      }

      // Spawn the gateway process
      let stdout_log = windows_log_path("stdout");
      let stderr_log = windows_log_path("stderr");

      let stdout_file = match fs::File::create(&stdout_log) {
        Ok(f) => f,
        Err(e) => {
          GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: format!("Failed to create stdout log: {}", e),
          });
        }
      };
      let stderr_file = match fs::File::create(&stderr_log) {
        Ok(f) => f,
        Err(e) => {
          GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: format!("Failed to create stderr log: {}", e),
          });
        }
      };

      use std::os::windows::process::CommandExt;
      const CREATE_NO_WINDOW: u32 = 0x08000000;

      let child = std::process::Command::new(&setup.program_args[0])
        .args(&setup.program_args[1..])
        .envs(setup.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(&setup.working_dir)
        .stdout(stdout_file)
        .stderr(stderr_file)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

      match child {
        Ok(child) => {
          let pid = child.id();
          GATEWAY_PID.store(pid, Ordering::Relaxed);
          GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
          eprintln!("[clawd/service] Spawned gateway process (pid {})", pid);

          // Save the setup for background restart (Windows-only restart path).
          *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup.clone());

          // Workaround for OpenClaw #23006: patch paired.json periodically
          // during startup to ensure devices get operator.admin scope.  The
          // gateway may rewrite paired.json during auto-pairing, so we retry
          // several times over the first minute.
          let ah: tauri::AppHandle = app_handle.get_ref().clone();
          tokio::spawn(async move {
            for delay_s in [2u64, 5, 10, 20, 40] {
              tokio::time::sleep(std::time::Duration::from_secs(delay_s)).await;
              patch_paired_json_scopes(&ah);
            }
          });
        }
        Err(e) => {
          GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: format!("Failed to spawn gateway process: {}", e),
          });
        }
      }

      return HttpResponse::Ok().json(EnableServiceResponse {
        success: true,
        enabled,
        message: format!(
          "Enabled background service ({}) using {} Node.js — Knapsack v{} on {}",
          LAUNCH_AGENT_LABEL,
          if setup.is_bundled_node {
            "bundled"
          } else {
            "system"
          },
          setup.app_version,
          setup.os_info
        ),
      });
    } else {
      // Disable: kill the gateway process
      let pid = GATEWAY_PID.load(Ordering::Relaxed);
      if pid > 0 {
        eprintln!("[clawd/service] Killing gateway process (pid {})", pid);
        {
          use std::os::windows::process::CommandExt;
          const CREATE_NO_WINDOW: u32 = 0x08000000;
          let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        }
        GATEWAY_PID.store(0, Ordering::Relaxed);
      }
      // Also kill by port as fallback
      kill_process_on_port(18789);

      return HttpResponse::Ok().json(EnableServiceResponse {
        success: true,
        enabled,
        message: format!("Disabled background service ({})", LAUNCH_AGENT_LABEL),
      });
    }
  }

  #[cfg(target_os = "macos")]
  {
    let enabled = payload.enabled;

    let plist_path = match launch_agent_plist_path() {
      Ok(p) => p,
      Err(e) => {
        return HttpResponse::InternalServerError().json(EnableServiceResponse {
          success: false,
          enabled,
          message: e,
        })
      }
    };

    if enabled {
      if qa_direct_gateway_mode() {
        {
          let mut cfg_guard = cfg.write().await;
          cfg_guard.base_url = Some("http://127.0.0.1:18789".to_string());
        }
        eprintln!(
          "[clawd/service] QA direct gateway is managed by qa-dev-run; leaving service plist unchanged"
        );
        return HttpResponse::Ok().json(EnableServiceResponse {
          success: true,
          enabled,
          message: "QA direct gateway is managed by qa-dev-run; left service plist unchanged"
            .to_string(),
        });
      }

      // Ensure dirs
      if let Some(parent) = plist_path.parent() {
        if let Err(e) = ensure_dir(parent) {
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: e,
          });
        }
      }

      let tokens = match load_or_create_tokens(&app_handle) {
        Ok(t) => t,
        Err(e) => {
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: e,
          })
        }
      };

      // Expected bundle layout:
      //   resources/node/node
      //   resources/clawdbot/ (packaged JS)
      //
      // DEV MODE NOTE:
      // In `tauri dev`, resolve_resource() may point at target/debug/resources, but those files
      // are not always present/updated. Also, the embedded node binary often fails due to missing
      // @rpath libnode dylib. So in debug builds, prefer system node + workspace clawdbot dist.

      fn first_existing(paths: &[PathBuf]) -> Option<PathBuf> {
        for pb in paths {
          if pb.exists() {
            return Some(pb.clone());
          }
        }
        None
      }

      // The bundled node binary is the official Node.js release which is self-contained
      // (only depends on system libraries). In production, prefer bundled node.
      // In dev, prefer system node for faster iteration.
      let bundled_node = resource_path(&app_handle, "resources/node/node");

      let node_candidates: Vec<PathBuf> = if cfg!(debug_assertions) {
        // Dev: prefer system node, fall back to bundled
        vec![
          PathBuf::from("/opt/homebrew/bin/node"),
          PathBuf::from("/usr/local/bin/node"),
          PathBuf::from("/usr/bin/node"),
          bundled_node,
        ]
      } else {
        // Production (macOS/Linux): bundled node only — no Homebrew / system
        // fallback.  See comment in the synchronous path above for rationale.
        vec![bundled_node]
      };

      let bundled_node_path = resource_path(&app_handle, "resources/node/node");
      let node_path = match first_existing(&node_candidates) {
        Some(p) => {
          // Log which Node.js binary we're using
          let is_bundled = p == bundled_node_path;
          eprintln!(
            "[clawd/service] Using Node.js: {} ({})",
            p.display(),
            if is_bundled { "bundled" } else { "system" }
          );
          p
        }
        None => {
          eprintln!(
            "[clawd/service] ERROR: No Node.js found. Checked: {:?}",
            node_candidates
          );
          return HttpResponse::InternalServerError().json(EnableServiceResponse {
            success: false,
            enabled,
            message: "Node.js not found. The bundled Node.js binary is missing and no system Node.js was found. Please reinstall Knapsack or install Node.js (https://nodejs.org).".to_string(),
          });
        }
      };

      // For clawdbot entry, prefer bundled version in production, workspace version in dev
      let clawdbot_entry = if cfg!(debug_assertions) {
        let sys_entry = PathBuf::from("/opt/homebrew/lib/node_modules/clawdbot/dist/entry.js");
        let ws_entry = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
          .join("resources")
          .join("clawdbot")
          .join("dist")
          .join("entry.js");

        if sys_entry.exists() {
          sys_entry
        } else {
          ws_entry
        }
      } else {
        // Production: use bundled clawdbot JS inside the .app
        resource_path(&app_handle, "resources/clawdbot/dist/entry.js")
      };

      // Verify clawdbot entry exists
      if !clawdbot_entry.exists() {
        eprintln!(
          "[clawd/service] ERROR: Clawdbot entry not found at {}",
          clawdbot_entry.display()
        );
        return HttpResponse::InternalServerError().json(EnableServiceResponse {
          success: false,
          enabled,
          message: format!(
            "Clawdbot not found at {}. Please reinstall Knapsack.",
            clawdbot_entry.display()
          ),
        });
      }
      eprintln!(
        "[clawd/service] Using Clawdbot entry: {}",
        clawdbot_entry.display()
      );
      ensure_clawdbot_runtime_self_link(&clawdbot_entry);

      let clawdbot_home = app_clawdbot_home(&app_handle);
      let clawdbot_home_str = clawdbot_home.to_string_lossy().to_string();

      // Resolve bundled plugins directory early — needed for the
      // OPENCLAW_BUNDLED_PLUGINS_DIR env var and for cleaning up stale
      // plugins.load.paths entries from older configs.
      let bundled_plugins_dir = bundled_plugins_dir(&app_handle);

      // Extract node_modules.tar if present (Windows CI/release builds only).
      if let Some(clawdbot_root) = clawdbot_entry.parent().and_then(|p| p.parent()) {
        if should_mutate_bundled_clawdbot_runtime(clawdbot_root) {
          if let Err(error) = ensure_gateway_node_modules_ready(clawdbot_root) {
            eprintln!(
              "[clawd/service] ERROR: Failed to prepare gateway node_modules: {}",
              error
            );
            return HttpResponse::InternalServerError().json(EnableServiceResponse {
              success: false,
              enabled,
              message: format!("Failed to prepare gateway runtime: {}", error),
            });
          }
        } else {
          eprintln!(
            "[clawd/service] Skipping bundled node_modules extraction in signed app bundle: {}",
            clawdbot_root.display()
          );
        }
      }

      if !cfg!(debug_assertions) {
        let warm_node_path = node_path.clone();
        let warm_bundled_plugins_dir = bundled_plugins_dir.clone();
        let warm_clawdbot_home = clawdbot_home.clone();
        std::thread::spawn(move || {
          std::thread::sleep(std::time::Duration::from_secs(180));
          install_bundled_plugin_runtime_deps(&warm_node_path, &warm_bundled_plugins_dir, None);
          ensure_plugin_runtime_deps_openclaw_links(&warm_clawdbot_home);
        });
      }

      // Ensure OpenClaw config exists with gateway.mode=local for first-run.
      // Without this, OpenClaw refuses to start on a fresh machine.
      // NOTE: plugins.slots.memory must be set to "none" explicitly — if omitted,
      // OpenClaw's config normalizer defaults it to "memory-core" which then fails
      // validation because the config validator runs before plugin discovery.
      // Use openclaw.json (preferred in 2026.2+); also check for legacy clawdbot.json.
      let config_path = clawdbot_home.join("openclaw.json");
      let legacy_config_path = clawdbot_home.join("clawdbot.json");
      let workspace_path_default = knapsack_openclaw_workspace_path(&clawdbot_home);
      // If the legacy config exists but the new one doesn't, rename it.
      if legacy_config_path.exists() && !config_path.exists() {
        match fs::rename(&legacy_config_path, &config_path) {
          Ok(_) => eprintln!("[clawd/service] Migrated config from clawdbot.json to openclaw.json"),
          Err(e) => eprintln!(
            "[clawd/service] WARNING: Failed to migrate config: {}. Will create new.",
            e
          ),
        }
      }
      if !config_path.exists() {
        let _ = ensure_dir(&clawdbot_home);
        harden_dir_permissions(&clawdbot_home);
        // Include all browser + tools fields that ensure_browser_config_at() would
        // add post-start.  Complete initial config → no post-start file write → no
        // "missing-meta-before-write" anomaly and no cascade restart on first launch.
        let default_config = serde_json::json!({
          "agents": {
            "defaults": {
              "workspace": workspace_path_default,
              "skipBootstrap": true
            }
          },
          "gateway": {
            "mode": "local",
            "auth": {
              "token": tokens.gateway_token.clone(),
              "mode": "token"
            },
            "controlUi": {
              "allowInsecureAuth": true,
              "allowedOrigins": ["tauri://localhost", "http://localhost:1420"]
            }
          },
          "browser": {
            "enabled": true,
            "headless": false,
            "defaultProfile": "openclaw",
            "profiles": crate::clawd::gateway_client::knapsack_agent_browser_profiles()
          },
          "plugins": {
            "allow": KNAPSACK_REQUIRED_PLUGINS,
            "slots": {
              "memory": "none"
            }
          },
          "tools": {
            "allow": knapsack_tools_allow(),
            "deny": ["canvas", "nodes", "cron", "gateway"],
            "exec": {"applyPatch": {"enabled": true}},
            "media": {"image": {"enabled": true}},
            "sandbox": {
              "tools": {
                "deny": ["canvas", "nodes", "cron", "gateway"],
                "allow": knapsack_sandbox_tools_allow()
              }
            }
          }
        });
        match fs::write(
          &config_path,
          serde_json::to_string_pretty(&default_config).unwrap_or_default(),
        ) {
          Ok(_) => eprintln!(
            "[clawd/service] Created default config at {}",
            config_path.display()
          ),
          Err(e) => eprintln!(
            "[clawd/service] WARNING: Failed to create config at {}: {}",
            config_path.display(),
            e
          ),
        }
        harden_file_permissions(&config_path);
      } else {
        harden_file_permissions(&config_path);
        // Patch existing configs to ensure required fields are present.
        if let Ok(existing) = fs::read_to_string(&config_path) {
          if let Ok(mut cfg) = serde_json::from_str::<serde_json::Value>(&existing) {
            let mut patched = false;

            // Ensure gateway.auth.token matches tokens.json so the
            // WebSocket handshake succeeds.  Without this, a stale or
            // missing token in the config file causes "gateway token
            // mismatch" errors on every RPC call.
            let config_token = cfg
              .pointer("/gateway/auth/token")
              .and_then(|v| v.as_str())
              .unwrap_or("");
            if config_token != tokens.gateway_token.trim() {
              if cfg.get("gateway").is_none() {
                cfg
                  .as_object_mut()
                  .unwrap()
                  .insert("gateway".to_string(), serde_json::json!({}));
              }
              if cfg.pointer("/gateway/auth").is_none() {
                cfg
                  .pointer_mut("/gateway")
                  .unwrap()
                  .as_object_mut()
                  .unwrap()
                  .insert("auth".to_string(), serde_json::json!({}));
              }
              cfg
                .pointer_mut("/gateway/auth")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(
                  "token".to_string(),
                  serde_json::json!(tokens.gateway_token.trim()),
                );
              eprintln!("[clawd/service] Synced gateway.auth.token in config to match tokens.json");
              patched = true;
            }

            // Ensure gateway.controlUi.allowInsecureAuth = true
            let control_ui_allow_insecure = cfg
              .pointer("/gateway/controlUi/allowInsecureAuth")
              .and_then(|v| v.as_bool())
              .unwrap_or(false);
            if !control_ui_allow_insecure {
              if cfg.get("gateway").is_none() {
                cfg
                  .as_object_mut()
                  .unwrap()
                  .insert("gateway".to_string(), serde_json::json!({}));
              }
              let gw = cfg
                .pointer_mut("/gateway")
                .unwrap()
                .as_object_mut()
                .unwrap();
              if !gw.contains_key("controlUi") {
                gw.insert("controlUi".to_string(), serde_json::json!({}));
              }
              cfg
                .pointer_mut("/gateway/controlUi")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("allowInsecureAuth".to_string(), serde_json::json!(true));
              eprintln!("[clawd/service] Patched gateway.controlUi.allowInsecureAuth to true");
              patched = true;
            }

            // Ensure the Tauri app origins are in gateway.controlUi.allowedOrigins.
            {
              const REQUIRED_ORIGINS: &[&str] = &["tauri://localhost", "http://localhost:1420"];
              let existing: Vec<String> = cfg
                .pointer("/gateway/controlUi/allowedOrigins")
                .and_then(|v| v.as_array())
                .map(|arr| {
                  arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
                })
                .unwrap_or_default();
              let missing: Vec<&str> = REQUIRED_ORIGINS
                .iter()
                .filter(|&&o| !existing.iter().any(|e| e == o))
                .copied()
                .collect();
              if !missing.is_empty() {
                if cfg.get("gateway").is_none() {
                  cfg
                    .as_object_mut()
                    .unwrap()
                    .insert("gateway".to_string(), serde_json::json!({}));
                }
                let gw = cfg
                  .pointer_mut("/gateway")
                  .unwrap()
                  .as_object_mut()
                  .unwrap();
                if !gw.contains_key("controlUi") {
                  gw.insert("controlUi".to_string(), serde_json::json!({}));
                }
                let mut merged = existing;
                merged.extend(missing.iter().map(|s| s.to_string()));
                cfg
                  .pointer_mut("/gateway/controlUi")
                  .unwrap()
                  .as_object_mut()
                  .unwrap()
                  .insert("allowedOrigins".to_string(), serde_json::json!(merged));
                eprintln!("[clawd/service] Patched gateway.controlUi.allowedOrigins to include Tauri origins");
                patched = true;
              }
            }

            // Remove gateway.controlUi.dangerouslyAllowHostHeaderOriginFallback.
            if cfg
              .pointer("/gateway/controlUi/dangerouslyAllowHostHeaderOriginFallback")
              .and_then(|v| v.as_bool())
              .unwrap_or(false)
            {
              if let Some(cui) = cfg
                .pointer_mut("/gateway/controlUi")
                .and_then(|v| v.as_object_mut())
              {
                cui.remove("dangerouslyAllowHostHeaderOriginFallback");
                eprintln!("[clawd/service] Removed gateway.controlUi.dangerouslyAllowHostHeaderOriginFallback (replaced by allowedOrigins)");
                patched = true;
              }
            }

            // Ensure plugins.slots.memory is set to "none".
            // Clawdbot's config normalizer defaults an absent memory slot to "memory-core",
            // which triggers a validation error because the config validator runs before
            // plugin discovery picks up the bundled extensions directory.
            let current_memory = cfg
              .pointer("/plugins/slots/memory")
              .and_then(|v| v.as_str())
              .unwrap_or("");
            if current_memory != "none" {
              if cfg.get("plugins").is_none() {
                cfg
                  .as_object_mut()
                  .unwrap()
                  .insert("plugins".to_string(), serde_json::json!({}));
              }
              if cfg.pointer("/plugins/slots").is_none() {
                cfg
                  .pointer_mut("/plugins")
                  .unwrap()
                  .as_object_mut()
                  .unwrap()
                  .insert("slots".to_string(), serde_json::json!({}));
              }
              cfg
                .pointer_mut("/plugins/slots")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("memory".to_string(), serde_json::json!("none"));
              eprintln!("[clawd/service] Patched plugins.slots.memory to \"none\"");
              patched = true;
            }

            if ensure_knapsack_plugin_allowlist(&mut cfg) {
              patched = true;
            }
            let docker_sandbox_status = docker_session_sandbox_available();
            let docker_sandbox_available = docker_sandbox_status.is_ok();
            let force_docker_mode = tokens.force_docker_mode.unwrap_or(false);
            if let Err(reason) = &docker_sandbox_status {
              eprintln!(
                "[clawd/service] WARNING: Docker session sandbox unavailable ({}); using host tools with per-peer context isolation",
                reason
              );
            }
            if ensure_knapsack_session_isolation(
              &mut cfg,
              docker_sandbox_available,
              force_docker_mode,
            ) {
              eprintln!(
                "[clawd/service] Patched shared-channel isolation (per-peer sessions; Docker sandbox available={})",
                docker_sandbox_available
              );
              patched = true;
            }
            if ensure_knapsack_sandbox_browser_host_control(&mut cfg) {
              eprintln!(
                "[clawd/service] Allowed sandboxed Scout sessions to use the managed host browser"
              );
              patched = true;
            }
            if ensure_knapsack_channel_runtime_defaults(&mut cfg) {
              patched = true;
            }
            if ensure_knapsack_snowflake_mcp_server(&mut cfg, &clawdbot_home) {
              eprintln!("[clawd/service] Patched mcp.servers.snowflake");
              patched = true;
            }
            if ensure_knapsack_studio_mcp_server(&mut cfg, &clawdbot_home) {
              eprintln!("[clawd/service] Patched mcp.servers.studio");
              patched = true;
            }
            if ensure_knapsack_tool_allow(&mut cfg) {
              patched = true;
            }
            if ensure_knapsack_studio_tool_allow(&mut cfg) {
              patched = true;
            }
            if ensure_knapsack_agent_defaults(&mut cfg, &clawdbot_home) {
              patched = true;
            }

            // Remove bundled extensions directory from plugins.load.paths.
            //
            // The OPENCLAW_BUNDLED_PLUGINS_DIR env var (always set) already
            // tells the gateway where to find bundled plugins.  Having the
            // same path in plugins.load.paths causes double plugin discovery:
            // the gateway scans the directory once as "config" origin and
            // again as "bundled" origin, producing dozens of "duplicate
            // plugin id detected" warnings and doubling startup time.
            //
            // Also clean up stale paths from previous app installs.
            {
              let bundled_dir = bundled_plugins_dir.to_string_lossy().to_string();
              if let Some(load_paths) = cfg
                .pointer("/plugins/load/paths")
                .and_then(|v| v.as_array())
              {
                let cleaned: Vec<serde_json::Value> = load_paths
                  .iter()
                  .filter(|v| match v.as_str() {
                    Some(s) if s == bundled_dir => false,
                    Some(s)
                      if s.contains("clawdbot/extensions")
                        || s.contains("clawdbot\\extensions") =>
                    {
                      false
                    }
                    _ => true,
                  })
                  .cloned()
                  .collect();
                if cleaned.len() != load_paths.len() {
                  if cfg.pointer("/plugins/load").is_some() {
                    cfg
                      .pointer_mut("/plugins/load")
                      .unwrap()
                      .as_object_mut()
                      .unwrap()
                      .insert("paths".to_string(), serde_json::json!(cleaned));
                  }
                  eprintln!("[clawd/service] Removed bundled extensions from plugins.load.paths (using OPENCLAW_BUNDLED_PLUGINS_DIR env var instead)");
                  patched = true;
                }
              }
            }

            // Ensure browser.enabled is true so the browser control HTTP server
            // starts on port 18791 (gateway port + 2).
            let browser_enabled = cfg
              .pointer("/browser/enabled")
              .and_then(|v| v.as_bool())
              .unwrap_or(false);
            if !browser_enabled {
              if cfg.get("browser").is_none() {
                cfg
                  .as_object_mut()
                  .unwrap()
                  .insert("browser".to_string(), serde_json::json!({}));
              }
              cfg
                .pointer_mut("/browser")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("enabled".to_string(), serde_json::json!(true));
              eprintln!("[clawd/service] Patched browser.enabled to true");
              patched = true;
            }

            // Preserve an explicit Settings choice; default to the established
            // visible managed browser when the field is absent.
            let browser_headless = cfg.pointer("/browser/headless").and_then(|v| v.as_bool());
            if browser_headless.is_none() {
              cfg
                .pointer_mut("/browser")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("headless".to_string(), serde_json::json!(false));
              eprintln!("[clawd/service] Defaulted browser.headless to false");
              patched = true;
            }

            // Set default profile to "openclaw" (managed, isolated) so the
            // browser tool works for channel automations.  The "chrome"
            // profile is an extension-relay that requires a human to manually
            // attach the Chrome extension to a tab — it will never work from
            // a background channel context (Telegram/Signal/etc.).
            let current_profile = cfg
              .pointer("/browser/defaultProfile")
              .and_then(|v| v.as_str())
              .unwrap_or("chrome")
              .to_string();
            if current_profile == "chrome"
              || current_profile == "knapsack"
              || current_profile.is_empty()
            {
              cfg
                .pointer_mut("/browser")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("defaultProfile".to_string(), serde_json::json!("openclaw"));
              eprintln!(
                "[clawd/service] Patched browser.defaultProfile from {:?} to openclaw",
                current_profile
              );
              patched = true;
            }

            // Clean up browser.hideAutomationBanner — the gateway's config
            // validator rejects this unrecognized key, causing a crash loop.
            if cfg.pointer("/browser/hideAutomationBanner").is_some() {
              cfg
                .pointer_mut("/browser")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("hideAutomationBanner");
              eprintln!(
                "[clawd/service] Removed invalid browser.hideAutomationBanner key from config"
              );
              patched = true;
            }

            // On Linux, Chrome/Chromium requires --no-sandbox when running
            // headless (no display server).  Set browser.noSandbox = true.
            // On macOS this is unnecessary and causes a visible warning bar.
            if cfg!(target_os = "linux") {
              let no_sandbox = cfg
                .pointer("/browser/noSandbox")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
              if !no_sandbox {
                cfg
                  .pointer_mut("/browser")
                  .unwrap()
                  .as_object_mut()
                  .unwrap()
                  .insert("noSandbox".to_string(), serde_json::json!(true));
                eprintln!("[clawd/service] Patched browser.noSandbox to true (Linux)");
                patched = true;
              }
            }

            // ── Ensure browser tool is allowed in NORMAL mode (webchat/desktop) ──
            //
            // The gateway's internal DEFAULT_TOOL_DENY includes "browser".
            // If tools.deny is ABSENT from the config, the gateway uses that
            // default, which BLOCKS browser for normal-mode requests (desktop
            // webchat).  We must explicitly set tools.deny WITHOUT "browser".

            // Ensure tools object exists
            if cfg.get("tools").is_none() {
              cfg
                .as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::json!({}));
            }

            let deny_exists = cfg
              .pointer("/tools/deny")
              .and_then(|v| v.as_array())
              .is_some();
            if deny_exists {
              // Remove "browser" from existing deny list
              let browser_denied = cfg
                .pointer("/tools/deny")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|item| item.as_str() == Some("browser")))
                .unwrap_or(false);
              if browser_denied {
                if let Some(deny_arr) = cfg
                  .pointer_mut("/tools/deny")
                  .and_then(|v| v.as_array_mut())
                {
                  deny_arr.retain(|item| item.as_str() != Some("browser"));
                  eprintln!("[clawd/service] Removed browser from tools.deny");
                  patched = true;
                }
              }
            } else {
              // tools.deny is ABSENT — create it from gateway defaults WITHOUT "browser"
              // Gateway defaults: ["browser","canvas","nodes","cron","gateway",...channelIds]
              cfg
                .pointer_mut("/tools")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(
                  "deny".to_string(),
                  serde_json::json!(["canvas", "nodes", "cron", "gateway"]),
                );
              eprintln!("[clawd/service] Created tools.deny (without browser)");
              patched = true;
            }

            // Ensure "browser" is in tools.allow — the gateway's DEFAULT_TOOL_ALLOW
            // does NOT include "browser", so even with "full" profile the deny list
            // takes precedence unless we explicitly allow it.
            let browser_tool_allowed = cfg
              .pointer("/tools/allow")
              .and_then(|v| v.as_array())
              .map(|arr| arr.iter().any(|item| item.as_str() == Some("browser")))
              .unwrap_or(false);
            if !browser_tool_allowed {
              let tools = cfg.pointer_mut("/tools").unwrap().as_object_mut().unwrap();
              if let Some(allow) = tools.get_mut("allow").and_then(|v| v.as_array_mut()) {
                allow.push(serde_json::json!("browser"));
              } else {
                tools.insert("allow".to_string(), serde_json::json!(["browser"]));
              }
              eprintln!("[clawd/service] Added browser to tools.allow");
              patched = true;
            }

            // ── Enable image understanding (tools.media.image) ──────────
            // When the primary model doesn't support vision, the gateway can
            // describe images using a separate vision model.  Without this,
            // photo attachments from Telegram/Signal are passed as file paths
            // and the model can't see them.
            let image_understanding_enabled = cfg
              .pointer("/tools/media/image/enabled")
              .and_then(|v| v.as_bool())
              .unwrap_or(false);
            if !image_understanding_enabled {
              // Ensure tools.media.image exists
              if cfg.get("tools").is_none() {
                cfg
                  .as_object_mut()
                  .unwrap()
                  .insert("tools".to_string(), serde_json::json!({}));
              }
              let tools = cfg.pointer_mut("/tools").unwrap().as_object_mut().unwrap();
              if !tools.contains_key("media") {
                tools.insert("media".to_string(), serde_json::json!({}));
              }
              let media = cfg
                .pointer_mut("/tools/media")
                .unwrap()
                .as_object_mut()
                .unwrap();
              if !media.contains_key("image") {
                media.insert("image".to_string(), serde_json::json!({}));
              }
              cfg
                .pointer_mut("/tools/media/image")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("enabled".to_string(), serde_json::json!(true));
              eprintln!("[clawd/service] Enabled tools.media.image for photo understanding");
              patched = true;
            }

            // ── Ensure browser + explicit web tools are allowed ──────────
            if let Some(allow_arr) = cfg.pointer("/tools/allow").and_then(|v| v.as_array()) {
              let mut missing_web_allow = Vec::new();
              for tool in ["browser", "web_fetch", "web_search", "group:web"] {
                if !allow_arr.iter().any(|item| item.as_str() == Some(tool)) {
                  missing_web_allow.push(tool);
                }
              }
              if !missing_web_allow.is_empty() {
                if let Some(arr) = cfg
                  .pointer_mut("/tools/allow")
                  .and_then(|v| v.as_array_mut())
                {
                  for tool in &missing_web_allow {
                    arr.push(serde_json::json!(tool));
                  }
                }
                eprintln!(
                  "[clawd/service] Added {:?} to tools.allow",
                  missing_web_allow
                );
                patched = true;
              }
            }

            // ── Ensure exec/process/file tools are in normal-mode allow ─────
            // These are the same tools granted in sandbox mode (Telegram/etc.)
            // but desktop webchat also needs them for Advanced Mode shell access.
            // Use group:fs instead of individual file tool names to avoid
            // "unknown entries (apply_patch)" warnings from the gateway validator.
            let exec_tools = ["exec", "process", "group:fs"];
            if let Some(allow_arr) = cfg
              .pointer_mut("/tools/allow")
              .and_then(|v| v.as_array_mut())
            {
              // Remove legacy individual entries now covered by group:fs
              let covered_by_group_fs = ["read", "write", "edit", "apply_patch"];
              let before_len = allow_arr.len();
              allow_arr.retain(|item| {
                item
                  .as_str()
                  .map(|s| !covered_by_group_fs.contains(&s))
                  .unwrap_or(true)
              });
              if allow_arr.len() != before_len {
                eprintln!("[clawd/service] Cleaned up individual file tool entries (now covered by group:fs)");
                patched = true;
              }

              for tool_name in &exec_tools {
                let already = allow_arr
                  .iter()
                  .any(|item| item.as_str() == Some(tool_name));
                if !already {
                  allow_arr.push(serde_json::json!(tool_name));
                  eprintln!("[clawd/service] Added {} to tools.allow", tool_name);
                  patched = true;
                }
              }
            }

            // Enable apply_patch tool (gated behind tools.exec.applyPatch.enabled)
            if cfg.pointer("/tools/exec").is_none() {
              cfg
                .pointer_mut("/tools")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("exec".into(), serde_json::json!({}));
            }
            if cfg.pointer("/tools/exec/applyPatch").is_none() {
              cfg
                .pointer_mut("/tools/exec")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("applyPatch".into(), serde_json::json!({}));
            }
            if !cfg
              .pointer("/tools/exec/applyPatch/enabled")
              .and_then(|v| v.as_bool())
              .unwrap_or(false)
            {
              cfg
                .pointer_mut("/tools/exec/applyPatch")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("enabled".into(), serde_json::json!(true));
              eprintln!("[clawd/service] Enabled tools.exec.applyPatch");
              patched = true;
            }

            // ── Ensure browser + web tools are allowed in sandbox mode ─────
            // Channel messages (Telegram, Signal, etc.) run in sandbox mode,
            // which has a separate tools policy.  The gateway's built-in
            // DEFAULT_TOOL_ALLOW does NOT include web_fetch, web_search, or
            // browser — and DEFAULT_TOOL_DENY explicitly blocks browser.
            // We must create/patch both lists so channel messages can trigger
            // web retrieval and browser automation.

            // Ensure the tools.sandbox.tools path exists in the config
            if cfg.get("tools").is_none() {
              cfg
                .as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::json!({}));
            }
            if cfg.pointer("/tools/sandbox").is_none() {
              cfg
                .pointer_mut("/tools")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("sandbox".to_string(), serde_json::json!({}));
            }
            if cfg.pointer("/tools/sandbox/tools").is_none() {
              cfg
                .pointer_mut("/tools/sandbox")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::json!({}));
            }

            // --- sandbox deny list ---
            // Remove browser/web tools from deny if present; create the deny
            // list from gateway defaults (minus browser) if it doesn't exist.
            let sandbox_tools_to_unblock = ["browser", "web_fetch", "web_search", "group:web"];
            if let Some(deny_arr) = cfg
              .pointer("/tools/sandbox/tools/deny")
              .and_then(|v| v.as_array())
            {
              let has_blocked = deny_arr.iter().any(|item| {
                item
                  .as_str()
                  .map(|s| sandbox_tools_to_unblock.contains(&s))
                  .unwrap_or(false)
              });
              if has_blocked {
                if let Some(deny_arr_mut) = cfg
                  .pointer_mut("/tools/sandbox/tools/deny")
                  .and_then(|v| v.as_array_mut())
                {
                  deny_arr_mut.retain(|item| {
                    item
                      .as_str()
                      .map(|s| !sandbox_tools_to_unblock.contains(&s))
                      .unwrap_or(true)
                  });
                  eprintln!(
                    "[clawd/service] Removed browser/web tools from tools.sandbox.tools.deny"
                  );
                  patched = true;
                }
              }
            } else {
              // Deny list doesn't exist — create it from gateway defaults but
              // WITHOUT "browser" so the agent can use browser from channels.
              // Gateway defaults: ["browser","canvas","nodes","cron","gateway",...channelIds]
              cfg
                .pointer_mut("/tools/sandbox/tools")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(
                  "deny".to_string(),
                  serde_json::json!(["canvas", "nodes", "cron", "gateway"]),
                );
              eprintln!("[clawd/service] Created tools.sandbox.tools.deny (without browser)");
              patched = true;
            }

            // --- sandbox allow list ---
            // Add browser + group:web to the allow list.  If the allow list
            // doesn't exist yet, create it from the gateway's defaults plus
            // browser and group:web so that web_fetch/web_search work from
            // channel messages (Telegram, WhatsApp, Signal, etc.).
            if let Some(allow_arr) = cfg
              .pointer("/tools/sandbox/tools/allow")
              .and_then(|v| v.as_array())
            {
              let has_browser = allow_arr
                .iter()
                .any(|item| item.as_str() == Some("browser"));
              let has_web_fetch = allow_arr
                .iter()
                .any(|item| item.as_str() == Some("web_fetch"));
              let has_web_search = allow_arr
                .iter()
                .any(|item| item.as_str() == Some("web_search"));
              let has_group_web = allow_arr
                .iter()
                .any(|item| item.as_str() == Some("group:web"));
              let mut needs_add = Vec::new();
              if !has_browser {
                needs_add.push("browser");
              }
              if !has_web_fetch {
                needs_add.push("web_fetch");
              }
              if !has_web_search {
                needs_add.push("web_search");
              }
              if !has_group_web {
                needs_add.push("group:web");
              }
              if !needs_add.is_empty() {
                if let Some(arr) = cfg
                  .pointer_mut("/tools/sandbox/tools/allow")
                  .and_then(|v| v.as_array_mut())
                {
                  for tool in &needs_add {
                    arr.push(serde_json::json!(tool));
                  }
                  eprintln!(
                    "[clawd/service] Added {:?} to tools.sandbox.tools.allow",
                    needs_add
                  );
                  patched = true;
                }
              }
            } else {
              // Allow list doesn't exist — create it from gateway defaults
              // plus browser and group:web.
              // Use group:fs instead of individual file tool names to avoid
              // "unknown entries" warnings from the gateway validator.
              cfg
                .pointer_mut("/tools/sandbox/tools")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(
                  "allow".to_string(),
                  serde_json::json!([
                    "exec",
                    "process",
                    "group:fs",
                    "image",
                    "sessions_list",
                    "sessions_history",
                    "sessions_send",
                    "sessions_spawn",
                    "session_status",
                    "browser",
                    "web_fetch",
                    "web_search",
                    "group:web"
                  ]),
                );
              eprintln!(
                "[clawd/service] Created tools.sandbox.tools.allow (with browser + group:web)"
              );
              patched = true;
            }

            // ── Auto-heal allowlist channels ──────────────────────────
            if sanitize_channel_allowlist_configs(&mut cfg)
              | sanitize_rejected_legacy_config_keys(&mut cfg)
            {
              patched = true;
            }

            if patched {
              match fs::write(
                &config_path,
                serde_json::to_string_pretty(&cfg).unwrap_or_default(),
              ) {
                Ok(_) => eprintln!("[clawd/service] Config patched successfully"),
                Err(e) => eprintln!("[clawd/service] WARNING: Failed to patch config: {}", e),
              }
              harden_file_permissions(&config_path);
            }
          }
        }
      }

      if sanitize_bundled_plugin_install_state(&clawdbot_home) {
        eprintln!(
          "[clawd/service] Repaired stale bundled plugin install state before gateway launch"
        );
      }

      // Keep the startup-critical root locked down immediately, but run the
      // recursive sweep off the launch path. Large state trees can contain
      // hundreds of thousands of files, and blocking here can consume the whole
      // 10s first-launch readiness budget before the gateway is even started.
      schedule_state_subtree_hardening(&clawdbot_home, "prepare_gateway_config app state");

      if should_manage_global_cli_state(qa_direct_gateway_mode()) {
        // ── Auto-heal global ~/.openclaw/openclaw.json ────────────────
        // CLI commands read the global config independently of OPENCLAW_HOME.
        // Patch it here so `openclaw logs`, `openclaw status`, etc. don't
        // hit a fatal allowlist validation error even when no app config exists.
        if let Some(home_dir) = dirs::home_dir() {
          let global_state_dir = home_dir.join(".openclaw");
          let global_config_path = global_state_dir.join("openclaw.json");
          if global_config_path.exists() {
            sanitize_config_file_allowlist(&global_config_path, None);
          }
          if global_state_dir.exists() {
            schedule_state_subtree_hardening(
              &global_state_dir,
              "prepare_gateway_config global state",
            );
          }
        }
      }

      // Ensure the workspace has a TOOLS.md that tells the auto-reply agent
      // about browser automation capabilities.  The workspace is at
      // agents.defaults.workspace (default: ~/.openclaw/workspace).
      // Read the workspace path from the config, falling back to default.
      let workspace_path = {
        let cfg_str = fs::read_to_string(&config_path).unwrap_or_default();
        let cfg_val: serde_json::Value =
          serde_json::from_str(&cfg_str).unwrap_or(serde_json::json!({}));
        cfg_val
          .pointer("/agents/defaults/workspace")
          .and_then(|v| v.as_str())
          .map(|s| {
            if s.starts_with("~/") {
              let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
              home.join(&s[2..])
            } else {
              PathBuf::from(s)
            }
          })
          .unwrap_or_else(|| {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
            home.join(".openclaw").join("workspace")
          })
      };

      if let Err(e) = ensure_dir(&workspace_path) {
        eprintln!(
          "[clawd/service] WARNING: Failed to create workspace dir: {}",
          e
        );
      }

      let tools_md_path = workspace_path.join("TOOLS.md");
      // Write TOOLS.md if it doesn't exist or if it's missing key sections.
      match gateway_client::ensure_tools_md_at(&tools_md_path) {
        Ok(true) => eprintln!(
          "[clawd/service] Created workspace TOOLS.md at {}",
          tools_md_path.display()
        ),
        Ok(false) => {}
        Err(e) => eprintln!("[clawd/service] WARNING: Failed to write TOOLS.md: {}", e),
      }

      // Run in local mode with explicit tokens/ports.
      let program_args = vec![
        node_path.to_string_lossy().to_string(),
        clawdbot_entry.to_string_lossy().to_string(),
        "gateway".to_string(),
        "run".to_string(),
        "--allow-unconfigured".to_string(),
        "--bind".to_string(),
        "loopback".to_string(),
        "--auth".to_string(),
        "token".to_string(),
        "--token".to_string(),
        tokens.gateway_token.clone(),
        "--port".to_string(),
        "18789".to_string(),
      ];

      // bundled_plugins_dir was resolved earlier (before config patching)
      let bundled_plugins_dir_str = bundled_plugins_dir.to_string_lossy().to_string();
      let configured_channel_fallback_ids = configured_channel_fallback_ids(&config_path);
      let configured_plugin_discovery_allowlist =
        configured_plugin_discovery_allowlist(&config_path);
      std::env::set_var(
        "OPENCLAW_BUNDLED_CHANNEL_FALLBACK_IDS",
        &configured_channel_fallback_ids,
      );
      std::env::set_var(
        "OPENCLAW_PLUGIN_DISCOVERY_ALLOWLIST",
        &configured_plugin_discovery_allowlist,
      );
      eprintln!(
        "[clawd/service] Skipping blocking OpenClaw doctor --fix during startup config preparation"
      );

      // Build a PATH that includes the directory where we found node (so npm
      // is also discoverable), plus common macOS paths.  LaunchAgents get a
      // minimal PATH by default which typically excludes /opt/homebrew/bin.
      let node_dir = node_path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
      let mut path_parts: Vec<String> = Vec::new();
      if !node_dir.is_empty() {
        path_parts.push(node_dir);
      }
      // Standard system paths first, Homebrew last — same rationale as the
      // synchronous PATH builder above.
      for p in &[
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
        "/opt/homebrew/bin",
      ] {
        let s = p.to_string();
        if !path_parts.contains(&s) {
          path_parts.push(s);
        }
      }
      let clawdbot_path = path_parts.join(":");

      // Resolve user HOME dir — LaunchAgents on macOS *usually* inherit it
      // from the user session, but some contexts (especially after reboot before
      // first interactive login) may not have it set.  Node.js and many npm
      // packages assume HOME is available.
      let user_home = dirs::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
      let plugin_stage_dir = PathBuf::from(&clawdbot_home_str)
        .join("plugin-runtime-deps")
        .to_string_lossy()
        .to_string();
      let mut env = vec![
        ("PATH".to_string(), clawdbot_path),
        ("HOME".to_string(), user_home),
        ("OPENCLAW_HOME".to_string(), clawdbot_home_str.clone()),
        // Point state dir (config, sessions, logs) to the app data dir so
        // OpenClaw finds our config file instead of looking in ~/.openclaw/
        ("OPENCLAW_STATE_DIR".to_string(), clawdbot_home_str),
        (
          "OPENCLAW_GATEWAY_TOKEN".to_string(),
          tokens.gateway_token.clone(),
        ),
        (
          crate::server::auth::DESKTOP_API_TOKEN_ENV.to_string(),
          tokens.desktop_api_token.clone(),
        ),
        // Ensure control server family ports remain default.
        ("OPENCLAW_GATEWAY_PORT".to_string(), "18789".to_string()),
        ("OPENCLAW_PLUGIN_STAGE_DIR".to_string(), plugin_stage_dir),
        // Jiti's env parser treats JITI_FS_CACHE as a boolean, not a cache path.
        // Leaving it enabled writes node_modules/.cache/jiti under the signed app
        // resources bundle and invalidates macOS code signing after first launch.
        ("JITI_FS_CACHE".to_string(), "false".to_string()),
        // Point to bundled plugins/extensions directory so OpenClaw can find memory-core etc.
        // Point to bundled plugins/extensions directory so OpenClaw can find memory-core etc.
        (
          "OPENCLAW_BUNDLED_PLUGINS_DIR".to_string(),
          bundled_plugins_dir_str,
        ),
        (
          "OPENCLAW_DISABLE_BUNDLED_PLUGINS".to_string(),
          "0".to_string(),
        ),
        // Suppress the repetitive "Config was last written by a newer OpenClaw" warning.
        // The gateway logs this on every config read; setting this env var tells it to
        // log the warning only once on startup instead of on every read cycle.
        ("OPENCLAW_QUIET_CONFIG_VERSION".to_string(), "1".to_string()),
        ("OPENCLAW_DISABLE_BONJOUR".to_string(), "1".to_string()),
        (
          "OPENCLAW_BUNDLED_CHANNEL_FALLBACK_IDS".to_string(),
          configured_channel_fallback_ids,
        ),
        (
          "OPENCLAW_PLUGIN_DISCOVERY_ALLOWLIST".to_string(),
          configured_plugin_discovery_allowlist,
        ),
        // Keep optional network warmups/providers from delaying the local gateway
        // port. Channels can continue connecting after the UI is already usable.
        (
          "OPENCLAW_GATEWAY_STARTUP_WARMUP_TIMEOUT_MS".to_string(),
          "2000".to_string(),
        ),
        (
          "OPENCLAW_CHANNEL_STARTUP_HANDOFF_TIMEOUT_MS".to_string(),
          "3000".to_string(),
        ),
        (
          "OPENCLAW_DEFER_STARTUP_SIDECARS".to_string(),
          "1".to_string(),
        ),
        (
          "OPENCLAW_PROVIDER_AUTH_PREWARM_DELAY_MS".to_string(),
          "180000".to_string(),
        ),
        (
          "OPENCLAW_DESKTOP_MANAGED_GATEWAY".to_string(),
          "1".to_string(),
        ),
        ("OPENCLAW_DESKTOP_FAST_BIND".to_string(), "1".to_string()),
        (
          "OPENCLAW_DESKTOP_AUTO_START_CHANNELS".to_string(),
          "0".to_string(),
        ),
        (
          "OPENCLAW_CHANNEL_STARTUP_CONCURRENCY".to_string(),
          "1".to_string(),
        ),
        // Prevents the clawdbot gateway's doctor/inspect flow from classifying this
        // plist as a legacy "clawdbot" service and moving it to Trash.  The inspector
        // checks for these two keys to recognise a plist as a current openclaw gateway.
        (
          "OPENCLAW_SERVICE_MARKER".to_string(),
          "openclaw".to_string(),
        ),
        ("OPENCLAW_SERVICE_KIND".to_string(), "gateway".to_string()),
        // Ensure Node.js resolves packages from the bundled flat node_modules
        // directory. Without this, stale nested node_modules (e.g. created by
        // a local pnpm install) can cause ERR_PACKAGE_PATH_NOT_EXPORTED errors
        // because Node finds a broken copy before reaching the correct one.
        ("NODE_PATH".to_string(), {
          let mut nm = clawdbot_entry.clone();
          nm.pop(); // remove entry.js
          nm.pop(); // remove dist/
          nm.push("node_modules");
          nm.to_string_lossy().to_string()
        }),
      ];

      // Propagate LLM keys to clawdbot subprocess AND to the current Tauri process
      // (so the notetaker/transcription can also use GROQ_API_KEY via std::env::var).
      if let Some(k) = tokens.groq_api_key.clone() {
        let k = k.trim().to_string();
        if !k.is_empty() {
          std::env::set_var("GROQ_API_KEY", &k);
          env.push(("GROQ_API_KEY".to_string(), k));
        }
      }

      if let Some(k) = tokens.xai_api_key.clone() {
        let k = k.trim().to_string();
        if !k.is_empty() {
          std::env::set_var("XAI_API_KEY", &k);
          env.push(("XAI_API_KEY".to_string(), k));
        }
      }

      if let Some(k) = tokens.openai_api_key.clone() {
        let k = k.trim().to_string();
        if !k.is_empty() {
          std::env::set_var("OPENAI_API_KEY", &k);
          env.push(("OPENAI_API_KEY".to_string(), k));
        }
      }

      if let Some(k) = tokens.anthropic_api_key.clone() {
        let k = k.trim().to_string();
        if !k.is_empty() {
          std::env::set_var("ANTHROPIC_API_KEY", &k);
          env.push(("ANTHROPIC_API_KEY".to_string(), k));
        }
      }

      if let Some(k) = tokens.gemini_api_key.clone() {
        let k = k.trim().to_string();
        if !k.is_empty() {
          std::env::set_var("GEMINI_API_KEY", &k);
          std::env::set_var("GOOGLE_API_KEY", &k);
          env.push(("GEMINI_API_KEY".to_string(), k.clone()));
          env.push(("GOOGLE_API_KEY".to_string(), k));
        }
      }

      // Propagate Ollama settings to clawdbot subprocess
      if tokens.ollama_enabled.unwrap_or(false) {
        propagate_ollama_env(&tokens);
        if let Some(key) = ollama_runtime_key(&tokens) {
          env.push(("OLLAMA_API_KEY".to_string(), key));
        }
        if let Some(m) = tokens.ollama_model.clone() {
          let m = m.trim().to_string();
          if !m.is_empty() {
            std::env::set_var("KNAPSACK_OLLAMA_MODEL", &m);
            env.push(("KNAPSACK_OLLAMA_MODEL".to_string(), m));
          }
        }
        let base_url = ollama_runtime_base_url(&tokens);
        env.push(("OLLAMA_HOST".to_string(), base_url));
      }

      // Propagate OpenRouter key
      if let Some(k) = tokens.openrouter_api_key.clone() {
        let k = k.trim().to_string();
        if !k.is_empty() {
          std::env::set_var("OPENROUTER_API_KEY", &k);
          env.push(("OPENROUTER_API_KEY".to_string(), k));
        }
      }

      // Propagate active provider and model overrides so the gateway uses the
      // correct provider/model the user selected in the UI.
      if let Some(p) = tokens.active_provider.clone() {
        let p = p.trim().to_string();
        if !p.is_empty() {
          std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", &p);
          env.push(("KNAPSACK_ACTIVE_PROVIDER".to_string(), p));
        }
      }
      if let Some(m) = tokens.openai_model.clone() {
        env.push(("KNAPSACK_OPENAI_MODEL".to_string(), m));
      }
      if let Some(m) = tokens.anthropic_model.clone() {
        env.push(("KNAPSACK_ANTHROPIC_MODEL".to_string(), m));
      }
      if let Some(m) = tokens.gemini_model.clone() {
        env.push(("KNAPSACK_GEMINI_MODEL".to_string(), m));
      }
      if let Some(m) = tokens.groq_model.clone() {
        env.push(("KNAPSACK_GROQ_MODEL".to_string(), m));
      }
      if let Some(m) = tokens.xai_model.clone() {
        env.push(("KNAPSACK_XAI_MODEL".to_string(), m));
      }
      if let Some(m) = tokens.openrouter_model.clone() {
        env.push(("KNAPSACK_OPENROUTER_MODEL".to_string(), m));
      }
      if let Some(m) = tokens.knapsack_model.clone() {
        let m = m.trim().to_string();
        if !m.is_empty() {
          env.push(("KNAPSACK_KNAPSACK_MODEL".to_string(), m));
        }
      }

      if let Some(email) = tokens.knapsack_email.clone() {
        let email = email.trim().to_string();
        if !email.is_empty() {
          std::env::set_var("KNAPSACK_USER_EMAIL", &email);
          env.push(("KNAPSACK_USER_EMAIL".to_string(), email));
        }
      }
      if let Some(token) = tokens.knapsack_access_token.clone() {
        let token = token.trim().to_string();
        if !token.is_empty() {
          std::env::set_var("KNAPSACK_ACCESS_TOKEN", &token);
          env.push(("KNAPSACK_ACCESS_TOKEN".to_string(), token));
        }
      }
      if let Some(token) = tokens.knapsack_refresh_token.clone() {
        let token = token.trim().to_string();
        if !token.is_empty() {
          std::env::set_var("KNAPSACK_REFRESH_TOKEN", &token);
          env.push(("KNAPSACK_REFRESH_TOKEN".to_string(), token));
        }
      }

      // Propagate extra provider keys (MiniMax, ZAI/GLM, HuggingFace, etc.)
      if let Some(extra) = &tokens.extra_provider_keys {
        for (env_var, key) in extra {
          let key = key.trim().to_string();
          if !key.is_empty() && is_allowed_extra_env_var(env_var) {
            std::env::set_var(env_var, &key);
            env.push((env_var.clone(), key));
          }
        }
      }

      // Also set gateway token in the current Tauri process so that
      // in-process RPC callers (browser_request, etc.) can resolve
      // the token via env var without needing an explicit parameter.
      {
        let gw = tokens.gateway_token.trim();
        if !gw.is_empty() {
          std::env::set_var("OPENCLAW_GATEWAY_TOKEN", gw);
        }
      }
      // Also set OPENCLAW_HOME in Tauri process so gateway_client can find
      // the config file for token sync and browser config patching.
      {
        let home_str = clawdbot_home.to_string_lossy().to_string();
        std::env::set_var("OPENCLAW_HOME", &home_str);
        std::env::set_var("OPENCLAW_STATE_DIR", &home_str);
      }

      let plist = generate_plist(&program_args, &env);
      if let Err(e) = fs::write(&plist_path, plist) {
        return HttpResponse::InternalServerError().json(EnableServiceResponse {
          success: false,
          enabled,
          message: format!("Failed writing plist {}: {}", plist_path.display(), e),
        });
      }
      harden_file_permissions(&plist_path);

      // Save for plist regeneration when the API key changes later.
      *LAST_MACOS_PLIST_ARGS.lock().unwrap() = Some((program_args.clone(), env.clone()));

      // Doctor mutates the same runtime deps/config tree as gateway startup.
      // Keep it opt-in so it cannot race first-run dependency staging.
      if std::env::var_os("KNAPSACK_RUN_OPENCLAW_DOCTOR_ON_ENABLE").is_some() {
        let doctor_node = node_path.clone();
        let doctor_entry = clawdbot_entry.clone();
        let doctor_env: Vec<(String, String)> = env.clone();
        std::thread::spawn(move || {
          let mut doctor_cmd = std::process::Command::new(doctor_node.as_os_str());
          doctor_cmd
            .arg(doctor_entry.as_os_str())
            .args(["doctor", "--fix"]);
          for (k, v) in &doctor_env {
            doctor_cmd.env(k, v);
          }
          match doctor_cmd.output() {
            Ok(out) => {
              if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                  "[clawd/service] openclaw doctor --fix exited with {}: {}",
                  out.status,
                  stderr.chars().take(500).collect::<String>()
                );
              } else {
                eprintln!("[clawd/service] openclaw doctor --fix completed successfully");
              }
            }
            Err(e) => eprintln!(
              "[clawd/service] WARNING: failed to run openclaw doctor --fix: {}",
              e
            ),
          }
        });
      }

      // Kill any stale Chrome processes from a previous clawdbot session so
      // the new gateway can grab the CDP port (18800).
      kill_stale_clawdbot_chromes();

      // Remove the standalone OpenClaw gateway service if present — it
      // conflicts with Knapsack's own gateway on port 18789 and may use a
      // different device token, causing "device token mismatch" errors.
      remove_stale_standalone_gateway();

      // bootstrap + kickstart
      let uid = unsafe { libc::getuid() };
      let domain = format!("gui/{}", uid);

      // unload old if present (ignore errors)
      let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
        .status();

      // Wait for the old gateway process to fully terminate and release
      // its port + lock file.  Without this delay, the new gateway may
      // encounter EADDRINUSE on port 18789 or fail to acquire the lock
      // because the dying process still holds it.
      std::thread::sleep(std::time::Duration::from_millis(1000));

      // Clean up stale gateway lock files left behind by the terminated
      // process.  The lock dir is /tmp/openclaw-{uid}/ and files match
      // gateway.*.lock.  Without cleanup, the new gateway may wait up
      // to 5 seconds for the lock to become stale (30s threshold) and
      // then fail with GatewayLockError.
      {
        let lock_dir = std::path::PathBuf::from(format!("/tmp/openclaw-{}", uid));
        if lock_dir.is_dir() {
          if let Ok(entries) = fs::read_dir(&lock_dir) {
            for entry in entries.flatten() {
              let name = entry.file_name();
              let name_str = name.to_string_lossy();
              if name_str.starts_with("gateway.") && name_str.ends_with(".lock") {
                match fs::remove_file(entry.path()) {
                  Ok(_) => eprintln!(
                    "[clawd/service] Removed stale lock: {}",
                    entry.path().display()
                  ),
                  Err(e) => eprintln!(
                    "[clawd/service] WARNING: Failed to remove lock {}: {}",
                    entry.path().display(),
                    e
                  ),
                }
              }
            }
          }
        }
      }

      // Remove stale plugin runtime-deps locks so the new gateway doesn't wait
      // 5 minutes for a lock left by a previous crashed/killed process.
      remove_stale_plugin_runtime_deps_locks(&clawdbot_home);
      // Remove stale versioned plugin-runtime-deps dirs to prevent WhatsApp
      // (and other plugins) from crashing the gateway with ENOENT during
      // auth-store migration from old→new version staging directories.
      if let Some(bundle_dir) = clawdbot_entry.parent().and_then(|p| p.parent()) {
        let ver = read_clawdbot_bundle_version(bundle_dir);
        remove_stale_plugin_runtime_deps_versions(&clawdbot_home, &ver);
      }

      let boot = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
        .status();

      if let Err(e) = boot {
        return HttpResponse::InternalServerError().json(EnableServiceResponse {
          success: false,
          enabled,
          message: format!("launchctl bootstrap failed: {}", e),
        });
      }

      let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
      launchctl_kickstart_with_timeout(&service, "enable service kickstart");

      // Workaround for OpenClaw #23006: patch paired.json after the gateway
      // starts to ensure devices get operator.admin scope.  The gateway may
      // rewrite paired.json during auto-pairing, so we retry several times.
      {
        let ah: tauri::AppHandle = app_handle.get_ref().clone();
        tokio::spawn(async move {
          for delay_s in [2u64, 5, 10, 20, 40] {
            tokio::time::sleep(std::time::Duration::from_secs(delay_s)).await;
            patch_paired_json_scopes(&ah);
          }
        });
      }

      // Best-effort: auto-configure gateway URL for Knapsack (in-memory)
      {
        let mut cfg_guard = cfg.write().await;
        cfg_guard.base_url = Some("http://127.0.0.1:18789".to_string());
      }

      // Log version and OS info for diagnostics
      let app_version = app_handle.package_info().version.to_string();
      let os_info = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
      eprintln!(
        "[clawd/service] Knapsack v{} on {} — starting service ({})",
        app_version, os_info, LAUNCH_AGENT_LABEL
      );

      let is_bundled_node = node_path == bundled_node_path;
      HttpResponse::Ok().json(EnableServiceResponse {
        success: true,
        enabled,
        message: format!(
          "Enabled background service ({}) using {} Node.js — Knapsack v{} on {}",
          LAUNCH_AGENT_LABEL,
          if is_bundled_node { "bundled" } else { "system" },
          app_version,
          os_info
        ),
      })
    } else {
      // Disable
      let uid = unsafe { libc::getuid() };
      let domain = format!("gui/{}", uid);

      let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
        .status();

      let _ = fs::remove_file(&plist_path);

      HttpResponse::Ok().json(EnableServiceResponse {
        success: true,
        enabled,
        message: format!("Disabled background service ({})", LAUNCH_AGENT_LABEL),
      })
    }
  }
}

/// Cycle (restart) the LaunchAgent service.  Called from browser.rs when a
/// connection error is detected during a tool call, to auto-recover without
/// requiring the user to manually click Enable/Disable.
#[cfg(target_os = "macos")]
pub async fn cycle_service(_app_handle: &tauri::AppHandle) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] service cycle disabled in local-only QA");
    return;
  }

  let Ok(plist_path) = launch_agent_plist_path() else {
    return;
  };
  if !plist_path.exists() {
    return;
  }

  let uid = unsafe { libc::getuid() };
  let domain = format!("gui/{}", uid);
  let plist_str = plist_path.to_string_lossy().to_string();

  eprintln!("[clawd/service] Auto-cycling service to recover browser connection...");
  let _ = std::process::Command::new("launchctl")
    .args(["bootout", &domain, &plist_str])
    .status();

  // Brief pause before restarting
  tokio::time::sleep(std::time::Duration::from_millis(500)).await;

  let _ = std::process::Command::new("launchctl")
    .args(["bootstrap", &domain, &plist_str])
    .status();

  let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
  launchctl_kickstart_with_timeout(&service, "cycle service kickstart");

  eprintln!("[clawd/service] Service cycle complete — waiting for browser to start.");
}

#[cfg(target_os = "windows")]
pub async fn cycle_service(_app_handle: &tauri::AppHandle) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] service cycle disabled in local-only QA");
    return;
  }

  eprintln!("[clawd/service] Auto-cycling service on Windows...");

  // Kill the current gateway process
  let pid = GATEWAY_PID.load(Ordering::Relaxed);
  if pid > 0 {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let _ = std::process::Command::new("taskkill")
      .args(["/PID", &pid.to_string(), "/F", "/T"])
      .creation_flags(CREATE_NO_WINDOW)
      .status();
    GATEWAY_PID.store(0, Ordering::Relaxed);
  }
  kill_process_on_port(18789);

  // Brief pause before restarting
  tokio::time::sleep(std::time::Duration::from_millis(500)).await;

  // Note: We can't easily respawn the gateway here without the full config.
  // The health check loop in the frontend will call /api/clawd/service/enable
  // to restart the service if it detects the gateway is down.
  eprintln!("[clawd/service] Service killed — frontend will re-enable if needed.");
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub async fn cycle_service(_app_handle: &tauri::AppHandle) {
  // No-op on other platforms
}

/// Kill the gateway process and any child processes before the app exits.
/// Called from the quit handler so orphaned processes don't linger.
#[cfg(target_os = "windows")]
pub fn cleanup_gateway_on_exit() {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] gateway exit cleanup disabled in local-only QA");
    return;
  }

  use std::os::windows::process::CommandExt;
  use std::sync::atomic::Ordering;
  const CREATE_NO_WINDOW: u32 = 0x08000000;

  let pid = GATEWAY_PID.load(Ordering::Relaxed);
  if pid > 0 {
    eprintln!(
      "[clawd/service] Cleaning up gateway process (pid {}) on exit",
      pid
    );
    let _ = std::process::Command::new("taskkill")
      .args(["/PID", &pid.to_string(), "/F", "/T"])
      .creation_flags(CREATE_NO_WINDOW)
      .status();
    GATEWAY_PID.store(0, Ordering::Relaxed);
  }
  kill_process_on_port(18789);
}

/// Unregister only the service that Knapsack installed. Stopping a listener
/// directly keeps its KeepAlive job registered and may race with a respawn;
/// matching only by port also risks killing an independently managed gateway.
#[cfg(target_os = "macos")]
pub fn cleanup_gateway_on_exit() {
  if cfg!(debug_assertions) || qa_local_only_mode() || qa_direct_gateway_mode() {
    return;
  }
  let service = format!("gui/{}/{}", unsafe { libc::getuid() }, LAUNCH_AGENT_LABEL);
  let stopped = launchctl_status_with_timeout(
    &["bootout", &service],
    std::time::Duration::from_secs(3),
    "unload owned gateway on exit",
  );
  if stopped.is_some_and(|status| status.success()) {
    eprintln!("[clawd/service] Unregistered the Knapsack gateway on exit");
  }
  // Keep the saved preference and plist intact so the next intentional startup
  // can bootstrap the job again. No process-by-port cleanup is safe here.
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn cleanup_gateway_on_exit() {
  if !cfg!(debug_assertions) {
    kill_process_on_port(18789);
  }
}

// --- Skills API endpoint (static catalog) ---

/// Return built-in skills catalog (static JSON file, no gateway dependency)
#[get("/api/clawd/skills/status")]
pub async fn skills_status(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  let catalog: Vec<serde_json::Value> =
    serde_json::from_str(include_str!("skills_catalog.json")).unwrap_or_default();

  // Try to get live eligible state from the gateway (skills.status) and merge
  // it into the catalog as `enabled`.  Falls back to the static catalog when
  // the gateway is unavailable.  skills.status returns { skills: [{name, eligible, disabled, ...}] }.
  // 5-second timeout so a reconnecting gateway never stalls the UI.
  if let Ok(tokens) = load_or_create_tokens(&app_handle) {
    let gateway_result = tokio::time::timeout(
      std::time::Duration::from_secs(5),
      super::gateway_client::gateway_request_pooled_optional(
        "skills.status",
        Some(serde_json::json!({})),
        &tokens.gateway_token,
      ),
    )
    .await;
    if let Ok(Ok(result)) = gateway_result {
      if let Some(live_skills) = result.get("skills").and_then(|s| s.as_array()) {
        // A skill is "enabled" (usable) when eligible=true and disabled=false.
        let mut enabled_map: std::collections::HashMap<String, bool> =
          std::collections::HashMap::new();
        for skill in live_skills {
          if let Some(name) = skill.get("name").and_then(|n| n.as_str()) {
            let eligible = skill
              .get("eligible")
              .and_then(|e| e.as_bool())
              .unwrap_or(false);
            let disabled = skill
              .get("disabled")
              .and_then(|d| d.as_bool())
              .unwrap_or(false);
            enabled_map.insert(name.to_string(), eligible && !disabled);
          }
        }
        let merged: Vec<serde_json::Value> = catalog
          .into_iter()
          .map(|mut entry| {
            if let Some(name) = entry
              .get("name")
              .and_then(|n| n.as_str())
              .map(|s| s.to_string())
            {
              if let Some(&enabled) = enabled_map.get(&name) {
                entry["enabled"] = serde_json::json!(enabled);
              }
            }
            entry
          })
          .collect();
        return HttpResponse::Ok().json(serde_json::json!({"success": true, "skills": merged}));
      }
    }
  }

  HttpResponse::Ok().json(serde_json::json!({"success": true, "skills": catalog}))
}

/// Install a skill — requires the gateway (clawdbot) to be running.
/// Supports two forms matching the gateway's SkillsInstallParamsSchema:
///   - ClawHub: { source: "clawhub", slug }
///   - Named:   { name, installId }
#[derive(Debug, Deserialize)]
pub struct SkillInstallRequest {
  // ClawHub form
  pub source: Option<String>,
  pub slug: Option<String>,
  // Named form (legacy)
  pub name: Option<String>,
  #[serde(rename = "installId")]
  pub install_id: Option<String>,
}

#[post("/api/clawd/skills/install")]
pub async fn skills_install(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<SkillInstallRequest>,
) -> impl Responder {
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError()
        .json(serde_json::json!({"success": false, "error": e}))
    }
  };

  let params = match (
    &payload.source,
    &payload.slug,
    &payload.name,
    &payload.install_id,
  ) {
    (Some(source), Some(slug), _, _) => {
      serde_json::json!({"source": source, "slug": slug})
    }
    (_, _, Some(name), Some(id)) => {
      serde_json::json!({"name": name, "installId": id})
    }
    _ => {
      return HttpResponse::BadRequest()
        .json(serde_json::json!({"success": false, "error": "Provide either { source, slug } for ClawHub skills or { name, installId } for named skills."}));
    }
  };

  match super::gateway_client::gateway_request_pooled(
    "skills.install",
    Some(params),
    &tokens.gateway_token,
  )
  .await
  {
    Ok(result) => HttpResponse::Ok().json(serde_json::json!({"success": true, "result": result})),
    Err(e) => {
      eprintln!("[clawd/service] skills.install error: {}", e);
      HttpResponse::Ok()
        .json(serde_json::json!({"success": false, "error": format!("Skill installation failed: {}. Make sure the ClawdBot gateway is running — check the Activity panel.", e)}))
    }
  }
}

/// Update a skill's config (enable/disable, set API key)
#[derive(Debug, Deserialize)]
pub struct SkillUpdateRequest {
  #[serde(rename = "skillKey")]
  pub skill_key: String,
  pub enabled: Option<bool>,
  #[serde(rename = "apiKey")]
  pub api_key: Option<String>,
  pub env: Option<serde_json::Value>,
}

#[post("/api/clawd/skills/update")]
pub async fn skills_update(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<SkillUpdateRequest>,
) -> impl Responder {
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError()
        .json(serde_json::json!({"success": false, "error": e}))
    }
  };

  let mut params = serde_json::json!({"skillKey": payload.skill_key});
  if let Some(enabled) = payload.enabled {
    params["enabled"] = serde_json::json!(enabled);
  }
  if let Some(ref key) = payload.api_key {
    params["apiKey"] = serde_json::json!(key);
  }
  if let Some(ref env) = payload.env {
    params["env"] = env.clone();
  }

  match super::gateway_client::gateway_request_pooled(
    "skills.update",
    Some(params),
    &tokens.gateway_token,
  )
  .await
  {
    Ok(result) => HttpResponse::Ok().json(serde_json::json!({"success": true, "result": result})),
    Err(e) => {
      eprintln!("[clawd/service] skills.update error: {}", e);
      HttpResponse::BadGateway().json(
        serde_json::json!({"success": false, "error": format!("Failed to update skill: {}", e)}),
      )
    }
  }
}

// ── OAuth provider login ───────────────────────────────────────────────────
//
// Supports browser-based OAuth flows for providers that offer them.
// Currently: OpenRouter (PKCE, callback on our local Actix port).
//
// Flow:
//   1. Frontend POST /api/clawd/service/oauth-start → gets back a URL
//   2. Frontend opens URL in system browser (tauri shell.open)
//   3. Provider redirects to /api/clawd/oauth/callback?code=...
//   4. Callback exchanges code for API key, saves to tokens.json, restarts gateway

static PENDING_OAUTH: once_cell::sync::Lazy<std::sync::Mutex<Option<PendingOAuthState>>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));

struct PendingOAuthState {
  provider: String,
  state: String,
  created_at: std::time::Instant,
}

/// Returns `(has_gemini_cli_auth, email_or_none)` by reading auth-profiles.json.
fn read_gemini_cli_auth(app_handle: &tauri::AppHandle) -> (bool, Option<String>) {
  let path = app_clawdbot_home(app_handle)
    .join("agents")
    .join("main")
    .join("agent")
    .join("auth-profiles.json");
  let content = match std::fs::read_to_string(&path) {
    Ok(c) => c,
    Err(_) => return (false, None),
  };
  let json: serde_json::Value = match serde_json::from_str(&content) {
    Ok(v) => v,
    Err(_) => return (false, None),
  };
  if let Some(profiles) = json.get("profiles").and_then(|v| v.as_object()) {
    for (key, profile) in profiles {
      if key.starts_with("google-gemini-cli:") {
        let email = profile
          .get("email")
          .and_then(|v| v.as_str())
          .map(|s| s.to_string());
        return (true, email);
      }
    }
  }
  (false, None)
}

/// Write Google OAuth tokens to auth-profiles.json for the google-gemini-cli provider.
fn write_gemini_cli_auth(
  app_handle: &tauri::AppHandle,
  access: &str,
  refresh: &str,
  expires_at: u64,
  email: &str,
) -> Result<(), String> {
  let path = app_clawdbot_home(app_handle)
    .join("agents")
    .join("main")
    .join("agent")
    .join("auth-profiles.json");
  if let Some(parent) = path.parent() {
    std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create agent dir: {}", e))?;
  }
  let profile_id = format!("google-gemini-cli:{}", email);
  let profiles = serde_json::json!({
    "profiles": {
      profile_id: {
        "type": "oauth",
        "provider": "google-gemini-cli",
        "access": access,
        "refresh": refresh,
        "expires": expires_at,
        "email": email,
      }
    }
  });
  std::fs::write(
    &path,
    serde_json::to_string_pretty(&profiles).map_err(|e| e.to_string())?,
  )
  .map_err(|e| format!("Failed to write auth-profiles.json: {}", e))
}

async fn exchange_google_code_for_gemini(code: &str) -> Result<(String, String, u64), String> {
  let secret = std::env::var("GOOGLE_CLIENT_SECRET").unwrap_or_default();
  if !secret.is_empty() {
    return exchange_google_code_gemini_locally(code, &secret).await;
  }
  exchange_google_code_gemini_via_backend(code).await
}

async fn exchange_google_code_gemini_locally(
  code: &str,
  client_secret: &str,
) -> Result<(String, String, u64), String> {
  let client_id = option_env!("VITE_GOOGLE_CLIENT_ID").unwrap_or("");
  if client_id.is_empty() {
    return Err("Google OAuth client not configured (VITE_GOOGLE_CLIENT_ID missing)".to_string());
  }
  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(30))
    .build()
    .map_err(|e| e.to_string())?;
  let params = [
    ("code", code),
    ("client_id", client_id),
    ("client_secret", client_secret),
    (
      "redirect_uri",
      "http://localhost:8897/api/knapsack/google/signin",
    ),
    ("grant_type", "authorization_code"),
  ];
  let resp = client
    .post("https://oauth2.googleapis.com/token")
    .form(&params)
    .send()
    .await
    .map_err(|e| format!("Network error: {}", e))?;
  if !resp.status().is_success() {
    let body = resp.text().await.unwrap_or_default();
    return Err(format!("Token exchange failed: {}", body));
  }
  let json: serde_json::Value = resp
    .json()
    .await
    .map_err(|e| format!("Parse error: {}", e))?;
  let access = json
    .get("access_token")
    .and_then(|v| v.as_str())
    .ok_or("Missing access_token")?
    .to_string();
  let refresh = json
    .get("refresh_token")
    .and_then(|v| v.as_str())
    .ok_or("Missing refresh_token — use prompt=consent&access_type=offline")?
    .to_string();
  let expires_in = json
    .get("expires_in")
    .and_then(|v| v.as_u64())
    .unwrap_or(3600);
  Ok((access, refresh, expires_in))
}

async fn exchange_google_code_gemini_via_backend(
  code: &str,
) -> Result<(String, String, u64), String> {
  let api_server = option_env!("VITE_KN_API_SERVER").unwrap_or("");
  if api_server.is_empty() {
    return Err("No backend server configured and GOOGLE_CLIENT_SECRET is not set".to_string());
  }
  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(30))
    .build()
    .map_err(|e| e.to_string())?;
  let resp = client
    .get(format!(
      "{}/api/authentication/google/signin/app?code={}",
      api_server,
      urlencoding::encode(code)
    ))
    .send()
    .await
    .map_err(|e| format!("Network error: {}", e))?;
  if !resp.status().is_success() {
    let body = resp.text().await.unwrap_or_default();
    return Err(format!("Backend token exchange failed: {}", body));
  }
  #[derive(serde::Deserialize)]
  struct BackendResp {
    access_token: String,
    refresh_token: String,
  }
  let data: BackendResp = resp
    .json()
    .await
    .map_err(|e| format!("Parse error: {}", e))?;
  Ok((data.access_token, data.refresh_token, 3600))
}

async fn get_google_email_from_token(access_token: &str) -> Result<String, String> {
  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(10))
    .build()
    .map_err(|e| e.to_string())?;
  let resp = client
    .get("https://www.googleapis.com/oauth2/v1/userinfo?alt=json")
    .header("Authorization", format!("Bearer {}", access_token))
    .send()
    .await
    .map_err(|e| format!("Network error: {}", e))?;
  let json: serde_json::Value = resp
    .json()
    .await
    .map_err(|e| format!("Parse error: {}", e))?;
  json
    .get("email")
    .and_then(|v| v.as_str())
    .map(|s| s.to_string())
    .ok_or_else(|| "No email in userinfo response".to_string())
}

#[derive(Deserialize)]
pub struct GeminiConnectRequest {
  pub code: String,
}

#[derive(Serialize)]
struct GeminiConnectResponse {
  success: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  email: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  error: Option<String>,
}

#[post("/api/clawd/service/gemini-connect")]
pub async fn gemini_connect(
  app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<GeminiConnectRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  match do_gemini_connect(&app_handle, &payload.code).await {
    Ok(email) => HttpResponse::Ok().json(GeminiConnectResponse {
      success: true,
      email: Some(email),
      error: None,
    }),
    Err(e) => {
      eprintln!("[clawd/service] Gemini OAuth connect failed: {}", e);
      HttpResponse::InternalServerError().json(GeminiConnectResponse {
        success: false,
        email: None,
        error: Some(e),
      })
    }
  }
}

async fn do_gemini_connect(app_handle: &tauri::AppHandle, code: &str) -> Result<String, String> {
  let (access, refresh, expires_in) = exchange_google_code_for_gemini(code).await?;
  let email = get_google_email_from_token(&access).await?;

  // millis since epoch with 5-min safety buffer
  let expires_at = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis() as u64)
    .unwrap_or(0)
    + expires_in * 1000
    - 300_000;

  write_gemini_cli_auth(app_handle, &access, &refresh, expires_at, &email)?;

  let mut tokens =
    load_or_create_tokens(app_handle).map_err(|e| format!("Failed to load tokens: {}", e))?;
  tokens.active_provider = Some("google-gemini-cli".to_string());
  save_tokens(app_handle, &tokens).map_err(|e| format!("Failed to save tokens: {}", e))?;

  std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", "google-gemini-cli");

  // Sync openclaw.json model to the Gemini CLI provider so the gateway starts
  // with the correct model (and fallbacks) instead of a stale one from before.
  {
    let config_path = app_clawdbot_home(app_handle).join("openclaw.json");
    if let Ok(cfg_str) = fs::read_to_string(&config_path) {
      if let Ok(mut cfg_val) = serde_json::from_str::<serde_json::Value>(&cfg_str) {
        let model_cfg = crate::clawd::gateway_client::build_model_config();
        let model_str = crate::clawd::gateway_client::resolve_default_model();
        if cfg_val.get("agents").is_none() {
          cfg_val
            .as_object_mut()
            .unwrap()
            .insert("agents".to_string(), serde_json::json!({}));
        }
        if cfg_val.pointer("/agents/defaults").is_none() {
          cfg_val
            .pointer_mut("/agents")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("defaults".to_string(), serde_json::json!({}));
        }
        cfg_val
          .pointer_mut("/agents/defaults")
          .unwrap()
          .as_object_mut()
          .unwrap()
          .insert("model".to_string(), model_cfg);
        if let Ok(json) = serde_json::to_string_pretty(&cfg_val) {
          let _ = fs::write(&config_path, json);
          harden_file_permissions(&config_path);
          eprintln!(
            "[clawd/service] Gemini CLI OAuth: updated agents.defaults.model to '{}'",
            model_str
          );
        }
      }
    }
  }

  if qa_local_only_mode() {
    eprintln!("[clawd/service] Gemini CLI OAuth saved; gateway disabled in local-only QA");
    return Ok(email);
  }

  crate::clawd::gateway_client::invalidate();

  #[cfg(target_os = "windows")]
  {
    kill_process_on_port(18789);
  }

  #[cfg(target_os = "macos")]
  {
    if let Ok(plist_path) = launch_agent_plist_path() {
      regenerate_macos_plist_with_current_env(&plist_path);
      let uid = unsafe { libc::getuid() };
      let domain = format!("gui/{}", uid);
      let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
        .status();
      std::thread::sleep(std::time::Duration::from_millis(500));
      let _ = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
        .status();
      let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
      launchctl_kickstart_with_timeout(&service, "gemini oauth kickstart");
    }
  }

  eprintln!("[clawd/service] Gemini CLI OAuth: auth written, gateway restarting");
  Ok(email)
}

fn generate_oauth_random(len: usize) -> String {
  use rand::Rng;
  rand::thread_rng()
    .sample_iter(&rand::distributions::Alphanumeric)
    .take(len)
    .map(char::from)
    .collect()
}

fn pkce_challenge(verifier: &str) -> String {
  use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
  use sha2::Digest;
  let hash = sha2::Sha256::digest(verifier.as_bytes());
  URL_SAFE_NO_PAD.encode(hash)
}

const OAUTH_CALLBACK_URL: &str = "http://127.0.0.1:8897/api/clawd/oauth/callback";

#[derive(Debug, Deserialize)]
pub struct StartOAuthLoginRequest {
  pub provider: String,
}

#[derive(Serialize)]
struct StartOAuthLoginResponse {
  url: String,
}

#[post("/api/clawd/service/oauth-start")]
pub async fn start_oauth_login(
  _app_handle: web::Data<tauri::AppHandle>,
  payload: web::Json<StartOAuthLoginRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  match payload.provider.as_str() {
    "openrouter" => {
      let verifier = generate_oauth_random(64);
      let challenge = pkce_challenge(&verifier);
      let state = generate_oauth_random(32);

      *PENDING_OAUTH.lock().unwrap() = Some(PendingOAuthState {
        provider: "openrouter".to_string(),
        state: state.clone(),
        created_at: std::time::Instant::now(),
      });

      let callback_encoded = urlencoding::encode(OAUTH_CALLBACK_URL);
      let url = format!(
        "https://openrouter.ai/auth?callback_url={}&code_challenge={}&code_challenge_method=S256&state={}",
        callback_encoded, challenge, state
      );

      HttpResponse::Ok().json(StartOAuthLoginResponse { url })
    }
    "google-gemini" => {
      let client_id = option_env!("VITE_GOOGLE_CLIENT_ID").unwrap_or("");
      if client_id.is_empty() {
        return HttpResponse::BadRequest().json(serde_json::json!({
          "error": "Google OAuth not configured for this build"
        }));
      }
      let state = generate_oauth_random(32);
      *PENDING_OAUTH.lock().unwrap() = Some(PendingOAuthState {
        provider: "google-gemini".to_string(),
        state: state.clone(),
        created_at: std::time::Instant::now(),
      });
      let scope = "openid email profile https://www.googleapis.com/auth/cloud-platform";
      let redirect_uri = "http://localhost:8897/api/knapsack/google/signin";
      let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={}",
        urlencoding::encode(client_id),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(scope),
        urlencoding::encode(&state),
      );
      HttpResponse::Ok().json(StartOAuthLoginResponse { url })
    }
    _ => HttpResponse::BadRequest().json(serde_json::json!({
      "error": format!("Provider '{}' does not support OAuth login", payload.provider)
    })),
  }
}

#[derive(Deserialize)]
pub struct OAuthCallbackQuery {
  pub code: Option<String>,
  pub state: Option<String>,
  pub error: Option<String>,
}

#[get("/api/clawd/oauth/callback")]
pub async fn oauth_callback(
  app_handle: web::Data<tauri::AppHandle>,
  query: web::Query<OAuthCallbackQuery>,
) -> impl Responder {
  if let Some(ref err) = query.error {
    return oauth_html_page(false, &format!("Authorization denied: {}", err));
  }

  let code = match query.code.as_deref().filter(|c| !c.is_empty()) {
    Some(c) => c.to_string(),
    None => return oauth_html_page(false, "Missing authorization code."),
  };

  let pending = PENDING_OAUTH.lock().unwrap().take();
  let pending = match pending {
    Some(p) => p,
    None => {
      return oauth_html_page(
        false,
        "No pending OAuth request — please try again from Knapsack.",
      )
    }
  };

  if pending.created_at.elapsed().as_secs() > 300 {
    return oauth_html_page(false, "OAuth request timed out. Please try again.");
  }

  if query.state.as_deref() != Some(pending.state.as_str()) {
    return oauth_html_page(false, "Invalid OAuth state. Please try again.");
  }

  let provider = pending.provider.clone();

  match provider.as_str() {
    "openrouter" => {
      let key = match exchange_openrouter_code(&code).await {
        Ok(k) => k,
        Err(e) => return oauth_html_page(false, &format!("Failed to get API key: {}", e)),
      };

      match save_and_restart_for_oauth(app_handle.as_ref(), "openrouter", &key) {
        Ok(_) => {
          eprintln!("[clawd/service] OpenRouter OAuth: key saved, gateway restarting");
          oauth_html_page(true, "OpenRouter")
        }
        Err(e) => oauth_html_page(false, &format!("Failed to save key: {}", e)),
      }
    }
    _ => oauth_html_page(false, "Unknown OAuth provider."),
  }
}

/// Parse a single query parameter value from a URL string.
fn parse_deep_link_param(url: &str, key: &str) -> Option<String> {
  let query_start = url.find('?')?;
  let query = &url[query_start + 1..];
  for pair in query.split('&') {
    if let Some((k, v)) = pair.split_once('=') {
      if k == key {
        let decoded = v
          .replace("%40", "@")
          .replace("%2B", "+")
          .replace("%20", " ")
          .replace("+", " ");
        return Some(decoded);
      }
    }
  }
  None
}

#[derive(Debug, Deserialize)]
struct DesktopSignInApiResponse {
  access_token: String,
  refresh_token: String,
  email: String,
}

/// Account authentication must not change the user's inference route. Provider
/// selection remains the explicit Settings/Use Knapsack action, including BYOK
/// and on-device Privacy Mode users who sign in only for account recovery.
fn apply_knapsack_account_sign_in(tokens: &mut StoredTokens, sign_in: &DesktopSignInApiResponse) {
  tokens.knapsack_access_token = Some(sign_in.access_token.clone());
  tokens.knapsack_refresh_token = Some(sign_in.refresh_token.clone());
  tokens.knapsack_email = Some(sign_in.email.clone());
  let normalized_knapsack_model = tokens
    .knapsack_model
    .take()
    .map(|model| normalize_provider_model("knapsack", &model))
    .filter(|model| !model.trim().is_empty())
    .unwrap_or_else(|| "auto".to_string());
  tokens.knapsack_model = Some(normalized_knapsack_model);
}

async fn exchange_knapsack_code(
  client: &reqwest::Client,
  api_base: &str,
  code: &str,
) -> Result<DesktopSignInApiResponse, String> {
  if crate::qa_launch::is_synthetic_build() { return Err(crate::qa_api::ISOLATED_MESSAGE.to_string()); }
  let resp = client
    .post(format!("{}/api/authentication/desktop-sign-in", api_base))
    .json(&serde_json::json!({ "code": code }))
    .send()
    .await
    .map_err(|_| {
      log::warn!("[knapsack_auth] exchange request failed");
      "Could not reach the Knapsack sign-in service.".to_string()
    })?;

  let status = resp.status();
  if !status.is_success() {
    // Sign-in errors can carry credential material. Retain only the status;
    // never read/log the raw response body or include it in a user message.
    log::warn!("[knapsack_auth] exchange endpoint returned {}", status);
    return Err(format!("Sign-in failed ({})", status));
  }

  resp.json::<DesktopSignInApiResponse>().await.map_err(|_| {
    log::warn!("[knapsack_auth] invalid exchange response");
    "Invalid server response".to_string()
  })
}

async fn exchange_and_store_knapsack_code(
  app_handle: &tauri::AppHandle,
  code: &str,
) -> Result<String, String> {
  if crate::qa_launch::is_synthetic_build() { return Err(crate::qa_api::ISOLATED_MESSAGE.to_string()); }
  let api_base = option_env!("VITE_KN_API_SERVER").unwrap_or("https://api.knapsack.ai");
  let client = reqwest::Client::new();
  // Invalidate pending People work before a native sign-in can change the account.
  // A legacy response (including success) does not establish People authority.
  let _people_transition = crate::connections::people_session_fence::begin_transition();
  let sign_in = exchange_knapsack_code(&client, api_base, code).await?;

  let mut tokens = load_or_create_tokens(app_handle).map_err(|e| {
    log::error!("[knapsack_auth] failed to load tokens for storage: {}", e);
    "Failed to save credentials".to_string()
  })?;

  crate::state_backup::suspend_on_account_change();
  apply_knapsack_account_sign_in(&mut tokens, &sign_in);
  save_tokens(app_handle, &tokens).map_err(|_| "Failed to save Knapsack account credentials".to_string())?;

  std::env::set_var("KNAPSACK_ACCESS_TOKEN", &sign_in.access_token);
  std::env::set_var("KNAPSACK_REFRESH_TOKEN", &sign_in.refresh_token);
  std::env::set_var("KNAPSACK_USER_EMAIL", &sign_in.email);
  if let Some(m) = &tokens.knapsack_model {
    std::env::set_var("KNAPSACK_KNAPSACK_MODEL", m);
  }

  let recovery_owner = sign_in.email.clone();
  tauri::async_runtime::spawn(async move {
    if let Err(error) = crate::audio::transcribe::resume_pending_transcription(recovery_owner).await {
      log::warn!("Pending transcription needs attention: {}", error);
    }
  });
  log::info!("[knapsack_auth] connected as {}", sign_in.email);
  let _ = app_handle.emit_all(
    "knapsack-connected",
    serde_json::json!({
      "email": sign_in.email,
      "model": tokens.knapsack_model.clone().unwrap_or_default(),
    }),
  );

  Ok(sign_in.email)
}

#[derive(Deserialize)]
pub struct KnapsackCallbackQuery {
  pub code: Option<String>,
}


#[derive(Deserialize)]
pub struct BrokerRestoreStart {
  pub owner_email: String,
}

struct PendingBrokerRestore {
  state: uuid::Uuid,
  snapshot: crate::connections::utils::BrokerSessionSnapshot,
  created: std::time::Instant,
  generation: u64,
}

#[derive(Default)]
struct BrokerRestoreState {
  generation: u64,
  pending: Option<PendingBrokerRestore>,
}

impl BrokerRestoreState {
  fn start(&mut self, snapshot: crate::connections::utils::BrokerSessionSnapshot) -> Option<uuid::Uuid> {
    self.generation = self.generation.checked_add(1)?;
    let state = uuid::Uuid::new_v4();
    self.pending = Some(PendingBrokerRestore {
      state, snapshot, created: std::time::Instant::now(), generation: self.generation,
    });
    Some(state)
  }

  fn take(&mut self, state: uuid::Uuid, now: std::time::Instant) -> Option<PendingBrokerRestore> {
    if self.pending.as_ref()?.state != state { return None; }
    let pending = self.pending.take()?;
    if now.saturating_duration_since(pending.created).as_secs() >= 300 { return None; }
    Some(pending)
  }

  fn current(&self, pending: &PendingBrokerRestore) -> bool {
    self.generation == pending.generation && pending.created.elapsed().as_secs() < 300
  }
}

#[cfg(test)]
mod broker_restore_state_tests {
  use super::*;
  use crate::connections::utils::synthetic_broker_snapshot;

  #[test]
  fn state_is_one_use_and_a_new_start_fences_old_completion() {
    let mut flow = BrokerRestoreState::default();
    let old = flow.start(synthetic_broker_snapshot()).unwrap();
    assert!(flow.take(uuid::Uuid::new_v4(), std::time::Instant::now()).is_none());
    let pending = flow.take(old, std::time::Instant::now()).unwrap();
    assert!(flow.take(old, std::time::Instant::now()).is_none());
    assert!(flow.current(&pending));
    let next = flow.start(synthetic_broker_snapshot()).unwrap();
    assert!(!flow.current(&pending));
    assert!(flow.take(next, std::time::Instant::now()).is_some());
  }

  #[test]
  fn expired_callback_does_not_restore() {
    let mut flow = BrokerRestoreState::default();
    let state = flow.start(synthetic_broker_snapshot()).unwrap();
    let after_expiry = flow.pending.as_ref().unwrap().created + std::time::Duration::from_secs(301);
    assert!(flow.take(state, after_expiry).is_none());
  }
}

static BROKER_RESTORE: once_cell::sync::Lazy<std::sync::Mutex<BrokerRestoreState>> =
  once_cell::sync::Lazy::new(|| std::sync::Mutex::new(BrokerRestoreState::default()));

/// Return only a local Google-broker expiry hint, not bearer credentials or
/// proof that an upstream provider grant is healthy. Direct Google OAuth
/// may still work when a self-hosted client has an independent credential.
#[get("/api/clawd/service/native-broker-status")]
pub async fn native_broker_status() -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  // A self-hosted Google OAuth client may refresh without the first-party broker.
  if std::env::var("GOOGLE_CLIENT_SECRET").ok().is_some_and(|secret| !secret.trim().is_empty()) {
    return HttpResponse::Ok().json(serde_json::json!({"success":true,"owners_needing_sign_in":[]}));
  }
  let Ok(users) = crate::db::models::user::User::find_all_with_email() else {
    return HttpResponse::ServiceUnavailable().json(serde_json::json!({"success":false}));
  };
  let owners = users.into_iter().map(|user| user.email)
    .filter(|email| crate::connections::utils::broker_session_needs_sign_in(email))
    .collect::<Vec<_>>();
  HttpResponse::Ok().json(serde_json::json!({"success":true,"owners_needing_sign_in":owners}))
}

/// Start a narrowly scoped sign-in for a previously linked local account.
/// The native API token protects this endpoint; the callback carries a
/// single-use random path state, since Studio appends its own code query.
#[post("/api/clawd/service/restore-broker-session")]
pub async fn restore_broker_session_start(payload: web::Json<BrokerRestoreStart>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let Some(snapshot) = crate::connections::utils::broker_session_snapshot(payload.owner_email.as_str()) else {
    return HttpResponse::BadRequest().json(serde_json::json!({"success":false,
      "message":"No saved Knapsack account sign-in was found for this connection."}));
  };
  let state = BROKER_RESTORE.lock().ok().and_then(|mut pending| pending.start(snapshot));
  match state {
    Some(state) => HttpResponse::Ok().json(serde_json::json!({"success":true,"state":state.to_string()})),
    None => HttpResponse::ServiceUnavailable().json(serde_json::json!({"success":false,
      "message":"Could not start account sign-in. Try again."})),
  }
}

#[get("/api/auth/knapsack-broker-callback/{state}")]
pub async fn restore_broker_session_callback(
  app_handle: web::Data<tauri::AppHandle>,
  state: web::Path<String>,
  query: web::Query<KnapsackCallbackQuery>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let Ok(state) = uuid::Uuid::parse_str(&state) else {
    return oauth_html_page(false, "Invalid account sign-in state. Open Settings and try again.");
  };
  let pending = BROKER_RESTORE.lock().ok().and_then(|mut current| current.take(state, std::time::Instant::now()));
  let Some(pending) = pending else {
    return oauth_html_page(false, "This account sign-in expired or was already used. Open Settings and try again.");
  };
  let Some(code) = query.code.as_deref().filter(|code| !code.is_empty()) else {
    return oauth_html_page(false, "Missing account sign-in code. Open Settings and try again.");
  };
  let api_base = option_env!("VITE_KN_API_SERVER").unwrap_or("https://api.knapsack.ai");
  let Ok(client) = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15))
    .redirect(reqwest::redirect::Policy::none()).build() else {
    return oauth_html_page(false, "Could not restore account sign-in. Try again.");
  };
  let Ok(sign_in) = exchange_knapsack_code(&client, api_base, code).await else {
    return oauth_html_page(false, "Could not verify account sign-in. Try again.");
  };
  // Hold the state lock just across the synchronous fenced DB update, never
  // across network I/O. The server-returned authenticated owner must match
  // the pending account and JWT subject. No Scout or provider token changes.
  let restored = BROKER_RESTORE.lock().map_err(|_| "Could not restore account sign-in.".to_string())
    .and_then(|current| {
      if !current.current(&pending) { return Err("This account sign-in is no longer current.".into()); }
      crate::connections::utils::restore_existing_broker_session(
        &pending.snapshot, &sign_in.email, &sign_in.refresh_token)
    });
  match restored {
    Ok(()) => {
      let _ = app_handle.emit_all("native-broker-restored", serde_json::json!({}));
      oauth_html_page(true, "Knapsack account sign-in")
    }
    Err(message) => oauth_html_page(false, &message),
  }
}

#[get("/api/auth/knapsack-callback")]
pub async fn knapsack_auth_callback(
  app_handle: web::Data<tauri::AppHandle>,
  query: web::Query<KnapsackCallbackQuery>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let code = match query.code.as_deref().filter(|c| !c.is_empty()) {
    Some(c) => c.to_string(),
    None => return oauth_html_page(false, "Missing authorization code."),
  };

  match exchange_and_store_knapsack_code(&app_handle, &code).await {
    Ok(_) => oauth_html_page(true, "Knapsack"),
    Err(msg) => {
      let _ = app_handle.emit_all("knapsack-auth-error", serde_json::json!({"error": msg}));
      oauth_html_page(false, &msg)
    }
  }
}

#[post("/api/clawd/service/knapsack-disconnect")]
pub async fn knapsack_disconnect(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let mut tokens = match load_or_create_tokens(&app_handle) {
    Ok(t) => t,
    Err(e) => {
      return HttpResponse::InternalServerError()
        .json(serde_json::json!({"ok": false, "message": e}));
    }
  };

  let _people_transition = crate::connections::people_session_fence::begin_transition();
  crate::state_backup::suspend_on_account_change();
  tokens.knapsack_access_token = None;
  tokens.knapsack_refresh_token = None;
  tokens.knapsack_email = None;

  let provider_changed = tokens.active_provider.as_deref() == Some("knapsack");
  let cloud_fallback = if tokens
    .anthropic_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false)
  {
    "anthropic"
  } else if tokens
    .gemini_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false)
  {
    "gemini"
  } else if tokens
    .groq_api_key
    .as_ref()
    .map(|k| !k.trim().is_empty())
    .unwrap_or(false)
  {
    "groq"
  } else {
    "openai"
  };

  let fallback = if provider_changed { Some(cloud_fallback.to_string()) } else { tokens.active_provider.clone() };
  tokens.active_provider = fallback.clone();
  if let Err(e) = save_tokens(&app_handle, &tokens) {
    return HttpResponse::InternalServerError()
      .json(serde_json::json!({"ok": false, "message": e}));
  }

  std::env::remove_var("KNAPSACK_ACCESS_TOKEN");
  std::env::remove_var("KNAPSACK_REFRESH_TOKEN");
  std::env::remove_var("KNAPSACK_USER_EMAIL");
  if provider_changed {
    if let Some(provider) = &fallback { std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", provider); }
  }
  std::env::remove_var("KNAPSACK_KNAPSACK_MODEL");
  let _ = app_handle.emit_all(
    "knapsack-disconnected",
    serde_json::json!({"fallback_provider": fallback,"provider_changed":provider_changed}),
  );
  log::info!(
    "[knapsack_disconnect] disconnected, inference provider changed = {}",
    provider_changed
  );

  HttpResponse::Ok().json(serde_json::json!({"ok": true, "fallback_provider": fallback,"provider_changed":provider_changed}))
}

#[derive(Debug, Serialize)]
pub struct StudioConnectionsResponse {
  pub success: bool,
  pub connected: Vec<String>,
  pub available: Vec<serde_json::Value>,
  pub message: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct StudioConnectorOauthResponse {
  pub success: bool,
  pub url: Option<String>,
  pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MeetingBriefSlackSearchRequest {
  pub queries: Vec<String>,
}

/// A deliberately narrow, read-only Slack retrieval route for meeting briefs.
/// The implementation only permits exact search action names and never gives
/// a model access to message, filesystem, process, or connector mutation tools.
#[post("/api/clawd/service/meeting-brief/slack-search")]
pub async fn meeting_brief_slack_search(
  body: web::Json<MeetingBriefSlackSearchRequest>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let queries = body
    .queries
    .iter()
    .map(|query| query.trim())
    .filter(|query| !query.is_empty())
    .take(4)
    .map(|query| query.chars().take(200).collect::<String>())
    .collect::<Vec<_>>();
  if queries.is_empty() {
    return HttpResponse::BadRequest().json(serde_json::json!({
      "success": false,
      "message": "At least one Slack search query is required."
    }));
  }

  match tokio::time::timeout(
    std::time::Duration::from_secs(8),
    crate::clawd::studio_mcp::search_slack_for_meeting_brief(&queries),
  )
  .await
  {
    Ok(Ok(value)) => HttpResponse::Ok().json(serde_json::json!({
      "success": true,
      "data": value,
    })),
    Ok(Err(message)) => HttpResponse::BadGateway().json(serde_json::json!({
      "success": false,
      "message": message,
    })),
    Err(_) => HttpResponse::GatewayTimeout().json(serde_json::json!({
      "success": false,
      "message": "Slack meeting context timed out."
    })),
  }
}

pub(crate) async fn studio_access_token(app_handle: &tauri::AppHandle) -> Result<String, String> {
  let tokens = load_or_create_tokens(app_handle)?;
  if !has_knapsack_runtime_auth(&tokens) {
    return Err(if knapsack_auth_is_expired(&tokens) {
      "Knapsack Studio sign-in expired. Please reconnect.".to_string()
    } else {
      "Connect a Knapsack Studio account first.".to_string()
    });
  }
  if has_usable_knapsack_token(tokens.knapsack_access_token.as_ref()) {
    if let Some(token) = tokens.knapsack_access_token.as_deref() {
      return Ok(token.trim().to_string());
    }
  }
  crate::clawd::browser::refresh_knapsack_access_token(Some(app_handle))
    .await
    .ok_or_else(|| "Knapsack Studio sign-in expired. Please reconnect.".to_string())
}

/// Start a first-party connector OAuth flow without exposing the Studio bearer
/// token to the webview. Slack uses this for every additional workspace.
#[post("/api/clawd/service/studio-connectors/{connector}/oauth-start")]
pub async fn start_studio_connector_oauth(
  app_handle: web::Data<tauri::AppHandle>,
  connector: web::Path<String>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let connector = connector.into_inner().trim().to_ascii_lowercase();
  if connector != "slack" {
    return HttpResponse::BadRequest().json(StudioConnectorOauthResponse {
      success: false,
      url: None,
      message: Some("This connector does not support account OAuth in Desktop yet.".to_string()),
    });
  }
  let token = match studio_access_token(app_handle.get_ref()).await {
    Ok(token) => token,
    Err(message) => {
      return HttpResponse::Unauthorized().json(StudioConnectorOauthResponse {
        success: false,
        url: None,
        message: Some(message),
      })
    }
  };
  let api_base = std::env::var("KNAPSACK_STUDIO_API_BASE")
    .ok()
    .filter(|value| !value.trim().is_empty())
    .unwrap_or_else(|| {
      option_env!("VITE_KN_API_SERVER")
        .unwrap_or("https://api.knapsack.ai")
        .to_string()
    });
  let client = match reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(20))
    .build()
  {
    Ok(client) => client,
    Err(error) => {
      return HttpResponse::InternalServerError().json(StudioConnectorOauthResponse {
        success: false,
        url: None,
        message: Some(format!(
          "Could not initialize the Studio connection: {error}"
        )),
      })
    }
  };
  let response = client
    .post(format!(
      "{}/api/composio/auth/connect-link",
      api_base.trim_end_matches('/')
    ))
    .bearer_auth(token)
    .json(&serde_json::json!({ "app": connector }))
    .send()
    .await;
  match response {
    Ok(response) if response.status().is_success() => {
      let body: serde_json::Value = response.json().await.unwrap_or_default();
      let url = body
        .get("connect_link_url")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
      match url {
        Some(url) => HttpResponse::Ok().json(StudioConnectorOauthResponse {
          success: true,
          url: Some(url),
          message: None,
        }),
        None => HttpResponse::BadGateway().json(StudioConnectorOauthResponse {
          success: false,
          url: None,
          message: Some("Studio did not return an OAuth link.".to_string()),
        }),
      }
    }
    Ok(response) => HttpResponse::BadGateway().json(StudioConnectorOauthResponse {
      success: false,
      url: None,
      message: Some(format!("Studio returned {}", response.status())),
    }),
    Err(error) => HttpResponse::BadGateway().json(StudioConnectorOauthResponse {
      success: false,
      url: None,
      message: Some(format!("Unable to reach Knapsack Studio: {error}")),
    }),
  }
}

/// Remove exactly one Studio OAuth account and preserve sibling workspaces.
#[delete("/api/clawd/service/studio-connectors/accounts/{connection_id}")]
pub async fn remove_studio_connector_account(
  app_handle: web::Data<tauri::AppHandle>,
  connection_id: web::Path<i64>,
) -> impl Responder {
  if crate::qa_launch::is_synthetic_build() { return crate::qa_api::denied(); }
  let token = match studio_access_token(app_handle.get_ref()).await {
    Ok(token) => token,
    Err(message) => {
      return HttpResponse::Unauthorized()
        .json(serde_json::json!({ "success": false, "message": message }))
    }
  };
  let api_base = std::env::var("KNAPSACK_STUDIO_API_BASE")
    .ok()
    .filter(|value| !value.trim().is_empty())
    .unwrap_or_else(|| {
      option_env!("VITE_KN_API_SERVER")
        .unwrap_or("https://api.knapsack.ai")
        .to_string()
    });
  let client = match reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(20))
    .build()
  {
    Ok(client) => client,
    Err(error) => {
      return HttpResponse::InternalServerError().json(serde_json::json!({
        "success": false,
        "message": format!("Could not initialize the Studio connection: {error}")
      }))
    }
  };
  match client
    .delete(format!(
      "{}/api/composio/auth/accounts/{}",
      api_base.trim_end_matches('/'),
      connection_id.into_inner()
    ))
    .bearer_auth(token)
    .send()
    .await
  {
    Ok(response) if response.status().is_success() => {
      HttpResponse::Ok().json(serde_json::json!({ "success": true }))
    }
    Ok(response) => HttpResponse::BadGateway().json(serde_json::json!({
      "success": false,
      "message": format!("Studio returned {}", response.status())
    })),
    Err(error) => HttpResponse::BadGateway().json(serde_json::json!({
      "success": false,
      "message": format!("Unable to reach Knapsack Studio: {error}")
    })),
  }
}

fn parse_studio_connector_catalog(
  body: &serde_json::Value,
) -> (Vec<String>, Vec<serde_json::Value>) {
  let mut available = body
    .get("connectors")
    .and_then(|value| value.as_array())
    .cloned()
    .unwrap_or_default();
  available.retain(|connector| {
    connector
      .get("id")
      .and_then(|value| value.as_str())
      .is_some()
      && connector
        .get("name")
        .and_then(|value| value.as_str())
        .is_some()
  });
  let mut connected = available
    .iter()
    .filter(|connector| connector.get("connected").and_then(|value| value.as_bool()) == Some(true))
    .filter_map(|connector| connector.get("scope").and_then(|value| value.as_str()))
    .map(ToOwned::to_owned)
    .collect::<Vec<_>>();
  connected.sort();
  connected.dedup();
  (connected, available)
}

async fn fetch_studio_connector_catalog(
  token: &str,
) -> Result<(Vec<String>, Vec<serde_json::Value>), String> {
  let api_base = std::env::var("KNAPSACK_STUDIO_API_BASE")
    .ok()
    .filter(|value| !value.trim().is_empty())
    .unwrap_or_else(|| {
      option_env!("VITE_KN_API_SERVER")
        .unwrap_or("https://api.knapsack.ai")
        .to_string()
    });
  let response = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(15))
    .build()
    .map_err(|error| error.to_string())?
    .get(format!(
      "{}/api/composio/auth/catalog",
      api_base.trim_end_matches('/')
    ))
    .bearer_auth(token)
    .send()
    .await
    .map_err(|error| error.to_string())?;
  if response.status() == reqwest::StatusCode::NOT_FOUND {
    let legacy = reqwest::Client::builder()
      .timeout(std::time::Duration::from_secs(15))
      .build()
      .map_err(|error| error.to_string())?
      .get(format!(
        "{}/api/connections/available_connections",
        api_base.trim_end_matches('/')
      ))
      .bearer_auth(token)
      .send()
      .await
      .map_err(|error| error.to_string())?;
    if !legacy.status().is_success() {
      return Err(format!("Studio returned {}", legacy.status()));
    }
    let body: serde_json::Value = legacy.json().await.map_err(|error| error.to_string())?;
    let mut connected = body
      .get("scopes")
      .and_then(|value| value.as_array())
      .into_iter()
      .flatten()
      .filter_map(|value| value.as_str())
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .map(ToOwned::to_owned)
      .collect::<Vec<_>>();
    connected.sort();
    connected.dedup();
    return Ok((connected, Vec::new()));
  }
  if !response.status().is_success() {
    return Err(format!("Studio returned {}", response.status()));
  }
  let body: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
  Ok(parse_studio_connector_catalog(&body))
}

/// Return the Studio integrations available to the account connected to the
/// desktop app without exposing the stored Studio bearer token to the webview.
#[get("/api/clawd/service/studio-connections")]
pub async fn studio_connections(app_handle: web::Data<tauri::AppHandle>) -> impl Responder {
  let tokens = match load_or_create_tokens(&app_handle) {
    Ok(tokens) => tokens,
    Err(error) => {
      return HttpResponse::InternalServerError().json(StudioConnectionsResponse {
        success: false,
        connected: Vec::new(),
        available: Vec::new(),
        message: Some(error),
      });
    }
  };

  if !has_knapsack_runtime_auth(&tokens) {
    let expired = knapsack_auth_is_expired(&tokens);
    return HttpResponse::Unauthorized().json(StudioConnectionsResponse {
      success: false,
      connected: Vec::new(),
      available: Vec::new(),
      message: Some(if expired {
        "Knapsack Studio sign-in expired. Please reconnect.".to_string()
      } else {
        "Connect a Knapsack Studio account first.".to_string()
      }),
    });
  }

  let mut token = tokens
    .knapsack_access_token
    .as_deref()
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(ToOwned::to_owned);

  if token.is_none() {
    token = crate::clawd::browser::refresh_knapsack_access_token(Some(&app_handle)).await;
  }

  if let Some(current_token) = token {
    match fetch_studio_connector_catalog(&current_token).await {
      Ok((connected, available)) => {
        return HttpResponse::Ok().json(StudioConnectionsResponse {
          success: true,
          connected,
          available,
          message: None,
        });
      }
      Err(first_error) => {
        if let Some(refreshed) =
          crate::clawd::browser::refresh_knapsack_access_token(Some(&app_handle)).await
        {
          if refreshed != current_token {
            if let Ok((connected, available)) = fetch_studio_connector_catalog(&refreshed).await {
              return HttpResponse::Ok().json(StudioConnectionsResponse {
                success: true,
                connected,
                available,
                message: None,
              });
            }
          }
        }
        return HttpResponse::BadGateway().json(StudioConnectionsResponse {
          success: false,
          connected: Vec::new(),
          available: Vec::new(),
          message: Some(first_error),
        });
      }
    }
  }

  HttpResponse::Unauthorized().json(StudioConnectionsResponse {
    success: false,
    connected: Vec::new(),
    available: Vec::new(),
    message: Some("Knapsack Studio sign-in expired. Please reconnect.".to_string()),
  })
}

async fn exchange_openrouter_code(code: &str) -> Result<String, String> {
  let client = reqwest::Client::builder()
    .timeout(std::time::Duration::from_secs(30))
    .build()
    .map_err(|e| e.to_string())?;

  let resp = client
    .post("https://openrouter.ai/api/v1/auth/keys")
    .header("Content-Type", "application/json")
    .json(&serde_json::json!({ "code": code }))
    .send()
    .await
    .map_err(|e| format!("Network error: {}", e))?;

  if !resp.status().is_success() {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    return Err(format!("OpenRouter returned {}: {}", status, body));
  }

  let json: serde_json::Value = resp
    .json()
    .await
    .map_err(|e| format!("Parse error: {}", e))?;
  json
    .get("key")
    .and_then(|v| v.as_str())
    .map(|s| s.to_string())
    .ok_or_else(|| "Missing 'key' in OpenRouter response".to_string())
}

fn save_and_restart_for_oauth(
  app_handle: &tauri::AppHandle,
  provider: &str,
  key: &str,
) -> Result<(), String> {
  let mut tokens = load_or_create_tokens(app_handle)?;

  match provider {
    "openrouter" => {
      tokens.openrouter_api_key = Some(key.to_string());
    }
    _ => return Err(format!("Unsupported OAuth provider: {}", provider)),
  }
  tokens.active_provider = Some(provider.to_string());
  save_tokens(app_handle, &tokens)?;

  // Propagate to environment immediately
  std::env::set_var("OPENROUTER_API_KEY", key);
  std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", provider);
  std::env::remove_var("OLLAMA_API_KEY");

  // Restart gateway (same logic as set_api_key)
  if qa_local_only_mode() {
    eprintln!("[clawd/service] provider OAuth saved; gateway disabled in local-only QA");
    return Ok(());
  }

  crate::clawd::gateway_client::invalidate();

  #[cfg(target_os = "windows")]
  {
    kill_process_on_port(18789);
  }

  #[cfg(target_os = "macos")]
  {
    if let Ok(plist_path) = launch_agent_plist_path() {
      regenerate_macos_plist_with_current_env(&plist_path);
      let uid = unsafe { libc::getuid() };
      let domain = format!("gui/{}", uid);
      let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
        .status();
      std::thread::sleep(std::time::Duration::from_millis(500));
      let _ = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
        .status();
      let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
      launchctl_kickstart_with_timeout(&service, "provider oauth kickstart");
    }
  }

  Ok(())
}

fn oauth_html_page(success: bool, message: &str) -> HttpResponse {
  let (title, icon, color, body) = if success {
    (
      format!("Connected to {} — Knapsack", message),
      "✓",
      "#16a34a",
      format!(
        "<strong>{}</strong> connected to Knapsack.<br><br>You can close this tab and return to Knapsack.",
        message
      ),
    )
  } else {
    (
      "Authentication Failed — Knapsack".to_string(),
      "✗",
      "#dc2626",
      format!(
        "{}<br><br>You can close this tab and try again in Knapsack.",
        message
      ),
    )
  };

  let html = format!(
    r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>{title}</title>
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
           display: flex; align-items: center; justify-content: center;
           min-height: 100vh; margin: 0; background: #f8fafc; color: #1e293b; }}
    .card {{ text-align: center; padding: 48px 40px; background: white;
             border-radius: 16px; box-shadow: 0 4px 24px rgba(0,0,0,.08);
             max-width: 400px; width: 90%; }}
    .icon {{ font-size: 48px; color: {color}; margin-bottom: 16px; line-height: 1; }}
    h1 {{ font-size: 20px; font-weight: 700; margin: 0 0 12px; color: #1e293b; }}
    p {{ font-size: 15px; line-height: 1.6; color: #64748b; margin: 0; }}
  </style>
</head>
<body>
  <div class="card">
    <div class="icon">{icon}</div>
    <h1>{title}</h1>
    <p>{body}</p>
  </div>
</body>
</html>"#,
    title = title,
    icon = icon,
    color = color,
    body = body,
  );

  HttpResponse::Ok()
    .insert_header(("Cache-Control", "no-store"))
    .insert_header(("Referrer-Policy", "no-referrer"))
    .content_type("text/html; charset=utf-8")
    .body(html)
}

// ── End OAuth provider login ───────────────────────────────────────────────

/// On macOS, automatically register the LaunchAgent on first launch so the
/// user never sees "LaunchAgent plist not found — try toggling Enable in Settings."
///
/// This is intentionally best-effort: any failure is logged but never surfaced
/// to the user.  The toggle in Settings remains the authoritative control.
#[cfg(target_os = "macos")]
pub async fn auto_enable_if_needed(app_handle: &tauri::AppHandle) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] auto_enable: gateway disabled in local-only QA");
    return;
  }

  let plist_path = match launch_agent_plist_path() {
    Ok(p) => p,
    Err(e) => {
      eprintln!(
        "[clawd/service] auto_enable: cannot resolve plist path: {}",
        e
      );
      return;
    }
  };

  let _lifecycle_guard = GATEWAY_LIFECYCLE_MUTEX.lock().await;
  let _progress_guard = GatewayRestartProgressGuard::set();

  if qa_direct_gateway_mode() {
    let config_path = app_clawdbot_home(app_handle).join("openclaw.json");
    sanitize_config_file_allowlist(&config_path, None);
    patch_paired_json_scopes(app_handle);
    remove_stale_standalone_gateway();

    let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
      tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
    );
    let setup = match prepare_gateway_config(app_handle, &cfg).await {
      Ok(s) => s,
      Err(e) => {
        eprintln!(
          "[clawd/service] auto_enable: prepare_gateway_config failed in QA direct mode: {}",
          e
        );
        return;
      }
    };

    if let Some(parent) = plist_path.parent() {
      if let Err(e) = fs::create_dir_all(parent) {
        eprintln!(
          "[clawd/service] auto_enable: failed to create LaunchAgents dir in QA direct mode: {}",
          e
        );
        return;
      }
    }

    let plist_content = generate_plist(&setup.program_args, &setup.env);
    if let Err(e) = fs::write(&plist_path, &plist_content) {
      eprintln!(
        "[clawd/service] auto_enable: failed to write QA direct plist: {}",
        e
      );
      return;
    }
    harden_file_permissions(&plist_path);
    *LAST_MACOS_PLIST_ARGS.lock().unwrap() = Some((setup.program_args.clone(), setup.env));

    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{}", uid);
    let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
    let _ = std::process::Command::new("launchctl")
      .args(["bootout", &service])
      .status();
    let _ = std::process::Command::new("launchctl")
      .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
      .status();
    mark_gateway_launch_started();
    eprintln!(
      "[clawd/service] auto_enable: wrote plist and skipped launchd bootstrap in QA direct mode"
    );
    return;
  }

  if plist_path.exists() {
    // Plist exists — check if the service is actually loaded.  If it is,
    // there's nothing to do.  If it isn't (e.g. bootstrap failed on a prior
    // launch, the service was manually unregistered, or the app was reinstalled
    // without deleting the plist), fall through and re-bootstrap so the gateway
    // starts without the user having to toggle Enable in Settings.
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{}/{}", uid, LAUNCH_AGENT_LABEL);
    let is_loaded = launchctl_service_loaded(&domain, std::time::Duration::from_millis(800));
    if is_loaded {
      // Gateway is already running — still apply the allowlist auto-heal so
      // that a bad config (e.g. WhatsApp dmPolicy="allowlist" with no senders)
      // is fixed on disk before the *next* gateway restart.
      let config_path = app_clawdbot_home(app_handle).join("openclaw.json");
      sanitize_config_file_allowlist(&config_path, None);
      // Also remove any stale standalone OpenClaw plist — it could be competing
      // on port 18789 and causing the connect/disconnect instability even though
      // our own service is "loaded."
      remove_stale_standalone_gateway();
      if !gateway_tcp_port_open(std::time::Duration::from_millis(150)).await {
        eprintln!(
          "[clawd/service] auto_enable: LaunchAgent loaded but gateway is not listening — kickstarting"
        );
        write_current_launch_agent_plist(app_handle, "auto-enable loaded service").await;
        bootstrap_current_launch_agent_detached("auto-enable loaded service bootstrap");
      }

      // Detect stale plugin-runtime-deps dirs from a prior gateway version
      // (e.g. `openclaw-unknown-{hash}` left by a previous standalone openclaw
      // install, or an older Knapsack bundle).  The gateway happily loads
      // staged plugin code from these dirs, but the slack/telegram/whatsapp
      // channel setups inside them import `openclaw/plugin-sdk/...` against a
      // different package layout — every channel fails with "Cannot find
      // module .../root-alias.cjs/channel-config-schema-legacy" or "Cannot
      // find package 'openclaw'".  HTTP /health still responds, so the
      // auto-restart path never fires; we have to clean + restart here at
      // startup, before the user notices.
      let bundle_dir = clawdbot_bundle_dir(app_handle);
      let bundle_ver = read_clawdbot_bundle_version(&bundle_dir);
      let clawdbot_home = app_clawdbot_home(app_handle);
      let stale = count_stale_plugin_runtime_deps_versions(&clawdbot_home, &bundle_ver);
      let incomplete = count_incomplete_plugin_runtime_deps_dirs(&clawdbot_home, &bundle_ver);
      if stale == 0 && incomplete > 0 {
        eprintln!(
          "[clawd/service] auto_enable: detected {} incomplete plugin-runtime-deps dir(s) for current bundle — cleaning and forcing gateway restart",
          incomplete
        );
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{}", uid);
        let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
        let _ = std::process::Command::new("launchctl")
          .args(["bootout", &service])
          .status();
        std::thread::sleep(std::time::Duration::from_millis(800));
        kill_process_on_port(18789);
        remove_stale_plugin_runtime_deps_locks(&clawdbot_home);
        remove_incomplete_plugin_runtime_deps_dirs(&clawdbot_home, &bundle_ver);
        if let Ok(plist_path) = launch_agent_plist_path() {
          let _ = std::process::Command::new("launchctl")
            .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
            .status();
          launchctl_kickstart_with_timeout(&service, "auto-enable incomplete deps kickstart");
        }
      } else if stale > 0 {
        eprintln!(
          "[clawd/service] auto_enable: detected {} stale and {} incomplete plugin-runtime-deps dir(s) (bundle ver={}) — cleaning and forcing gateway restart",
          stale, incomplete, bundle_ver
        );
        // Bootout first so the gateway isn't holding files we're about to delete.
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{}", uid);
        let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
        let _ = std::process::Command::new("launchctl")
          .args(["bootout", &service])
          .status();
        // Brief wait so the gateway releases file handles + port.
        std::thread::sleep(std::time::Duration::from_millis(800));
        kill_process_on_port(18789);
        remove_stale_plugin_runtime_deps_locks(&clawdbot_home);
        remove_stale_plugin_runtime_deps_versions(&clawdbot_home, &bundle_ver);
        remove_incomplete_plugin_runtime_deps_dirs(&clawdbot_home, &bundle_ver);
        // Re-bootstrap so the gateway is registered + started fresh.  The
        // gateway will re-stage plugin runtime deps under the correct
        // `openclaw-{bundle_ver}-{hash}` dir on first startup.
        if let Ok(plist_path) = launch_agent_plist_path() {
          let _ = std::process::Command::new("launchctl")
            .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
            .status();
          launchctl_kickstart_with_timeout(&service, "auto-enable stale deps kickstart");
        }
        sentry::with_scope(
          |scope| {
            scope.set_tag("stale_count", &stale.to_string());
            scope.set_tag("bundle_ver", &bundle_ver);
          },
          || {
            sentry::capture_message(
              "[gateway] auto_enable: cleaned stale plugin-runtime-deps + restarted",
              sentry::Level::Warning,
            )
          },
        );
      }

      // Detect when the app bundle dist content changed but the staged
      // plugin-runtime-deps dir was NOT invalidated (because the JS staging
      // key is based on package path, not content).  Wipe and restart so the
      // gateway re-stages fresh dist files on next start.
      let bundle_dist_dir = bundle_dir.join("dist");
      if check_and_refresh_bundle_content_key(&clawdbot_home, &bundle_dist_dir) {
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{}", uid);
        let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
        let _ = std::process::Command::new("launchctl")
          .args(["bootout", &service])
          .status();
        std::thread::sleep(std::time::Duration::from_millis(800));
        kill_process_on_port(18789);
        remove_stale_plugin_runtime_deps_locks(&clawdbot_home);
        if let Ok(plist_path) = launch_agent_plist_path() {
          let _ = std::process::Command::new("launchctl")
            .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
            .status();
          launchctl_kickstart_with_timeout(&service, "auto-enable content refresh kickstart");
        }
        sentry::capture_message(
          "[gateway] auto_enable: bundle content changed — wiped stale plugin-runtime-deps + restarted",
          sentry::Level::Warning,
        );
      }

      // Cache plist args so regenerate_macos_plist_with_current_env() can update
      // the plist when the user saves an API key on subsequent launches. Without
      // this, LAST_MACOS_PLIST_ARGS stays None (it's only set in the new-plist
      // path below) and set_api_key silently skips the plist update, leaving the
      // gateway running with stale or missing env vars.
      {
        let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
          tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
        );
        if let Ok(setup) = prepare_gateway_config(app_handle, &cfg).await {
          let expected_plist = generate_plist(&setup.program_args, &setup.env);
          let existing_plist = fs::read_to_string(&plist_path).unwrap_or_default();
          if existing_plist != expected_plist {
            eprintln!(
              "[clawd/service] auto_enable: LaunchAgent plist is stale - rewriting and restarting gateway"
            );
            if let Err(e) = fs::write(&plist_path, &expected_plist) {
              eprintln!(
                "[clawd/service] auto_enable: failed to rewrite stale plist: {}",
                e
              );
            } else {
              harden_file_permissions(&plist_path);
              *LAST_MACOS_PLIST_ARGS.lock().unwrap() =
                Some((setup.program_args.clone(), setup.env.clone()));
              let uid = unsafe { libc::getuid() };
              let domain = format!("gui/{}", uid);
              let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
              let _ = std::process::Command::new("launchctl")
                .args(["bootout", &service])
                .status();
              std::thread::sleep(std::time::Duration::from_millis(800));
              kill_process_on_port(18789);
              let _ = std::process::Command::new("launchctl")
                .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
                .status();
              let _ = std::process::Command::new("launchctl")
                .args(["kickstart", "-k", &service])
                .status();
              sentry::capture_message(
                "[gateway] auto_enable: rewrote stale LaunchAgent plist + restarted",
                sentry::Level::Warning,
              );
              return;
            }
          }
          *LAST_MACOS_PLIST_ARGS.lock().unwrap() = Some((setup.program_args, setup.env));
          eprintln!("[clawd/service] auto_enable: cached plist args for future API key updates");
        }
      }
      return;
    }
    eprintln!(
      "[clawd/service] auto_enable: plist exists but service not loaded — re-bootstrapping"
    );
    if gateway_tcp_port_open(std::time::Duration::from_millis(150)).await {
      mark_gateway_launch_started();
      eprintln!(
        "[clawd/service] auto_enable: gateway is already listening; preserving direct startup"
      );
      return;
    }
  }

  // Signal to the health endpoint that setup is in progress so it can show a
  // cleaner message rather than "service is registering — please retry".
  AUTO_ENABLE_STARTED.store(true, Ordering::Relaxed);
  mark_gateway_launch_started();
  eprintln!("[clawd/service] auto_enable: registering LaunchAgent");

  // Build a default config (base_url is set inside prepare_gateway_config's
  // return value; we only need the Arc wrapper to satisfy the signature).
  let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
    tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
  );

  let setup = match prepare_gateway_config(app_handle, &cfg).await {
    Ok(s) => s,
    Err(e) => {
      eprintln!(
        "[clawd/service] auto_enable: prepare_gateway_config failed: {}",
        e
      );
      return;
    }
  };

  // Ensure the LaunchAgents directory exists.
  if let Some(parent) = plist_path.parent() {
    if let Err(e) = fs::create_dir_all(parent) {
      eprintln!(
        "[clawd/service] auto_enable: failed to create LaunchAgents dir: {}",
        e
      );
      return;
    }
  }

  // If the user previously installed standalone OpenClaw, its
  // `ai.openclaw.gateway` LaunchAgent holds port 18789 and causes every
  // start attempt of our `ai.knap.knapsack.clawdbot` to fail with
  // "Port 18789 is already in use.  Gateway service appears loaded."
  // Remove it before we write our own plist.  (enable_service already
  // does this when the user toggles Enable manually.)
  remove_stale_standalone_gateway();

  let uid = unsafe { libc::getuid() };
  let domain = format!("gui/{}", uid);

  // Unload any stale registration (ignore errors — may not exist).
  let _ = std::process::Command::new("launchctl")
    .args(["bootout", &domain, plist_path.to_string_lossy().as_ref()])
    .status();

  // Clean up stale gateway lock files left by a previous standalone gateway
  // or a crashed instance.  Without this, the new gateway may wait up to 30s
  // for the lock to go stale and then fail with GatewayLockError.
  {
    let lock_dir = std::path::PathBuf::from(format!("/tmp/openclaw-{}", uid));
    if lock_dir.is_dir() {
      if let Ok(entries) = fs::read_dir(&lock_dir) {
        for entry in entries.flatten() {
          let name = entry.file_name();
          let name_str = name.to_string_lossy();
          if name_str.starts_with("gateway.") && name_str.ends_with(".lock") {
            let _ = fs::remove_file(entry.path());
          }
        }
      }
    }
  }

  // Remove stale plugin runtime-deps locks so the new gateway doesn't wait
  // 5 minutes for a lock left by a previous crashed/killed process.
  remove_stale_plugin_runtime_deps_locks(&app_clawdbot_home(app_handle));
  // Remove stale versioned plugin-runtime-deps dirs to prevent WhatsApp
  // (and other plugins) from crashing the gateway with ENOENT during
  // auth-store migration from old→new version staging directories.
  {
    let ver = read_clawdbot_bundle_version(&clawdbot_bundle_dir(app_handle));
    remove_stale_plugin_runtime_deps_versions(&app_clawdbot_home(app_handle), &ver);
    remove_incomplete_plugin_runtime_deps_dirs(&app_clawdbot_home(app_handle), &ver);
  }

  let direct_started = if gateway_tcp_port_open(std::time::Duration::from_millis(150)).await {
    mark_gateway_launch_started();
    true
  } else {
    spawn_gateway_process_detached(&setup, "auto-enable direct startup")
  };

  let plist_content = generate_plist(&setup.program_args, &setup.env);
  if let Err(e) = fs::write(&plist_path, &plist_content) {
    eprintln!("[clawd/service] auto_enable: failed to write plist: {}", e);
    return;
  }
  harden_file_permissions(&plist_path);
  eprintln!(
    "[clawd/service] auto_enable: wrote plist to {}",
    plist_path.display()
  );

  // Save args so regenerate_macos_plist_with_current_env() can update the plist
  // later when the user saves or changes an API key (e.g. GOOGLE_API_KEY).
  // Without this, the regeneration call from set_api_key() finds LAST_MACOS_PLIST_ARGS=None
  // and silently skips the update, leaving the gateway subprocess running without the key.
  *LAST_MACOS_PLIST_ARGS.lock().unwrap() = Some((setup.program_args.clone(), setup.env.clone()));

  if direct_started {
    eprintln!(
      "[clawd/service] auto_enable: direct gateway startup launched; plist saved for next supervised start"
    );
    let ah = app_handle.clone();
    tokio::spawn(async move {
      for delay_s in [2u64, 5, 10, 20, 40] {
        tokio::time::sleep(std::time::Duration::from_secs(delay_s)).await;
        patch_paired_json_scopes(&ah);
      }
    });
    return;
  }

  let boot = std::process::Command::new("launchctl")
    .args(["bootstrap", &domain, plist_path.to_string_lossy().as_ref()])
    .status();

  match boot {
    Ok(s) if s.success() => {
      let service = format!("{}/{}", domain, LAUNCH_AGENT_LABEL);
      launchctl_kickstart_with_timeout(&service, "auto-enable initial kickstart");
      eprintln!("[clawd/service] auto_enable: LaunchAgent registered and started");

      // Workaround for OpenClaw #23006: patch paired.json after the gateway
      // starts to ensure devices get operator.admin scope.  The gateway may
      // rewrite paired.json during auto-pairing, so we retry several times.
      let ah = app_handle.clone();
      tokio::spawn(async move {
        for delay_s in [2u64, 5, 10, 20, 40] {
          tokio::time::sleep(std::time::Duration::from_secs(delay_s)).await;
          patch_paired_json_scopes(&ah);
        }
      });
    }
    Ok(s) => eprintln!(
      "[clawd/service] auto_enable: launchctl bootstrap exited {}",
      s
    ),
    Err(e) => eprintln!(
      "[clawd/service] auto_enable: launchctl bootstrap failed: {}",
      e
    ),
  }
}

#[cfg(target_os = "windows")]
pub async fn auto_enable_if_needed(app_handle: &tauri::AppHandle) {
  if qa_local_only_mode() {
    eprintln!("[clawd/service] auto_enable (Windows): gateway disabled in local-only QA");
    return;
  }

  use std::os::windows::process::CommandExt;
  const CREATE_NO_WINDOW: u32 = 0x08000000;

  // Fast path: if the gateway is already healthy, save setup for future
  // background restarts. A legacy process must still restart once when this
  // upgrade first creates the desktop API token so Node inherits the new env.
  let already_healthy = crate::clawd::gateway_supervisor::is_gateway_healthy("").await;
  let mut prepared_setup = None;
  let mut restart_for_api_auth_migration = false;
  if already_healthy {
    eprintln!("[clawd/service] auto_enable (Windows): gateway already running, caching setup");
    let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
      tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
    );
    if let Ok(setup) = prepare_gateway_config(app_handle, &cfg).await {
      *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup.clone());
      prepared_setup = Some(setup);
    }
    restart_for_api_auth_migration = API_AUTH_TOKENS_MIGRATED.swap(false, Ordering::AcqRel);
    if !restart_for_api_auth_migration {
      return;
    }
    eprintln!(
      "[clawd/service] auto_enable (Windows): restarting healthy legacy gateway for desktop API authentication"
    );
  }

  // Gateway is not running — start it.
  if GATEWAY_RESTART_IN_PROGRESS.swap(true, Ordering::Relaxed) {
    eprintln!("[clawd/service] auto_enable (Windows): gateway start already in progress");
    return;
  }
  AUTO_ENABLE_STARTED.store(true, Ordering::Relaxed);
  mark_gateway_launch_started();
  eprintln!("[clawd/service] auto_enable (Windows): starting gateway");

  let cfg: crate::clawd::sidecar::SharedClawdbotConfig = std::sync::Arc::new(
    tokio::sync::RwLock::new(crate::clawd::sidecar::ClawdbotConfig::default()),
  );

  let setup = match prepared_setup {
    Some(setup) => setup,
    None => match prepare_gateway_config(app_handle, &cfg).await {
      Ok(s) => s,
      Err(e) => {
        eprintln!(
          "[clawd/service] auto_enable (Windows): prepare_gateway_config failed: {}",
          e
        );
        GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
        return;
      }
    },
  };

  if !restart_for_api_auth_migration
    && gateway_tcp_port_open(std::time::Duration::from_millis(150)).await
  {
    eprintln!(
      "[clawd/service] auto_enable (Windows): gateway port became bound during setup; preserving in-flight launch"
    );
    *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup);
    GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
    return;
  }

  // Prevent the background health-check task from racing us.
  kill_stale_clawdbot_chromes();
  kill_process_on_port(18789);
  std::thread::sleep(std::time::Duration::from_millis(500));

  // Remove stale gateway lock files so the new process starts without waiting.
  {
    let lock_dir = std::env::temp_dir().join("openclaw");
    if lock_dir.is_dir() {
      if let Ok(entries) = fs::read_dir(&lock_dir) {
        for entry in entries.flatten() {
          let name = entry.file_name();
          let s = name.to_string_lossy();
          if s.starts_with("gateway.") && s.ends_with(".lock") {
            let _ = fs::remove_file(entry.path());
          }
        }
      }
    }
  }

  remove_stale_plugin_runtime_deps_locks(&app_clawdbot_home(app_handle));
  {
    let ver = read_clawdbot_bundle_version(&clawdbot_bundle_dir(app_handle));
    remove_stale_plugin_runtime_deps_versions(&app_clawdbot_home(app_handle), &ver);
    remove_incomplete_plugin_runtime_deps_dirs(&app_clawdbot_home(app_handle), &ver);
  }

  let stdout_log = windows_log_path("stdout");
  let stderr_log = windows_log_path("stderr");

  let (out_f, err_f) = match (fs::File::create(&stdout_log), fs::File::create(&stderr_log)) {
    (Ok(o), Ok(e)) => (o, e),
    (Err(e), _) | (_, Err(e)) => {
      eprintln!(
        "[clawd/service] auto_enable (Windows): failed to create log files: {}",
        e
      );
      GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
      return;
    }
  };

  match std::process::Command::new(&setup.program_args[0])
    .args(&setup.program_args[1..])
    .envs(setup.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
    .current_dir(&setup.working_dir)
    .stdout(out_f)
    .stderr(err_f)
    .creation_flags(CREATE_NO_WINDOW)
    .spawn()
  {
    Ok(child) => {
      let pid = child.id();
      GATEWAY_PID.store(pid, Ordering::Relaxed);
      *LAST_GATEWAY_SETUP.lock().unwrap() = Some(setup.clone());
      GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
      eprintln!(
        "[clawd/service] auto_enable (Windows): gateway spawned (pid {})",
        pid
      );

      // Workaround for OpenClaw #23006: patch paired.json scopes after startup.
      let ah = app_handle.clone();
      tokio::spawn(async move {
        for delay_s in [2u64, 5, 10, 20, 40] {
          tokio::time::sleep(std::time::Duration::from_secs(delay_s)).await;
          patch_paired_json_scopes(&ah);
        }
      });
    }
    Err(e) => {
      GATEWAY_RESTART_IN_PROGRESS.store(false, Ordering::Relaxed);
      eprintln!("[clawd/service] auto_enable (Windows): spawn failed: {}", e);
    }
  }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub async fn auto_enable_if_needed(_app_handle: &tauri::AppHandle) {
  // No-op on non-macOS/Windows platforms.
}

#[cfg(test)]
mod crash_classifier_tests {
  use super::*;

  #[test]
  fn npm_cache_enoent_is_plugin_install_fail() {
    let log_tail = "npm error code ENOENT\nnpm error syscall open\nnpm error path /Users/test/Library/Application Support/ai.knap.knapsack.clawdbot/plugin-runtime-deps/openclaw-1.2.3-abcd/.openclaw-npm-cache/_cacache/content-v2/sha512/aa/bb";
    assert_eq!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn slack_runtime_deps_enoent_is_plugin_install_fail() {
    let log_tail = "Error: ENOENT: no such file or directory, open '/Users/test/Library/Application Support/ai.knap.knapsack.clawdbot/plugin-runtime-deps/openclaw-1.2.3-abcd/dist/extensions/slack/runtime-api.js'";
    assert_eq!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn slack_runtime_deps_missing_module_is_plugin_install_fail() {
    let log_tail = "Error: Cannot find module '@slack/logger'\nRequire stack:\n- /Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-1.2.3-abcd/node_modules/@slack/web-api/dist/logger.js";
    assert_eq!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn missing_staged_extension_bundle_is_plugin_install_fail() {
    let log_tail = "Cannot find module '../../channel-entry-contract-CXwWQle7.js'\nRequire stack:\n- /Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-2026.4.26-abc/dist/extensions/synology-chat/index.js";
    assert_eq!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn missing_module_is_node_modules_missing() {
    let log_tail = "Error: Cannot find module 'jiti'\nRequire stack:\n- /Applications/Knapsack.app/Contents/Resources/resources/clawdbot/dist/entry.js";
    assert_eq!(classify_gateway_crash(log_tail), "node_modules_missing");
  }

  #[test]
  fn missing_node_binary_is_node_unavailable() {
    let log_tail = "launchctl: node: No such file or directory";
    assert_eq!(classify_gateway_crash(log_tail), "node_unavailable");
  }

  #[test]
  fn tar_entry_error_enoent_is_not_corruption() {
    // npm `warn tar TAR_ENTRY_ERROR ENOENT` lines are non-fatal extraction
    // warnings (e.g. from @buape/carbon → discord-api-types deep nesting).
    // They must NOT trigger the self-heal wipe or we get an infinite restart loop.
    let log_tail = "npm warn tar TAR_ENTRY_ERROR ENOENT: no such file or directory, lstat '/Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-2026.4.26-5b9d7b421f2e/node_modules/@buape/carbon/node_modules/discord-api-types/rest'";
    assert!(
      !is_plugin_runtime_deps_corruption(&log_tail.to_lowercase()),
      "TAR_ENTRY_ERROR warnings should not be classified as corruption"
    );
    assert_ne!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn tar_entry_error_with_module_fail_is_still_corruption() {
    // If the log also contains a real module-resolution failure alongside
    // TAR_ENTRY_ERROR warnings, it should still be classified as corruption.
    let log_tail = "npm warn tar TAR_ENTRY_ERROR ENOENT: no such file or directory, lstat '/Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-2026.4.26-5b9d7b421f2e/node_modules/@buape/carbon/node_modules/discord-api-types/rest'\nError: Cannot find module '@slack/logger'\nRequire stack:\n- /Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-2026.4.26-5b9d7b421f2e/node_modules/@slack/web-api/dist/logger.js";
    assert_eq!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn missing_openclaw_package_in_staging_dir_is_corruption() {
    // ESM `import 'openclaw'` fails with "Cannot find package" when the
    // node_modules/openclaw -> .. self-link is absent from the staging dir.
    // This must be detected as corruption so the self-heal wipe+restart fires.
    let log_tail = "[health] initial refresh failed: Cannot find package 'openclaw' imported from /Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-2026.4.26-5b9d7b421f2e/dist/extensions/slack/channel-6sCxriZW.js";
    assert!(
      is_plugin_runtime_deps_corruption(&log_tail.to_lowercase()),
      "missing openclaw self-link should be classified as corruption"
    );
    assert_eq!(classify_gateway_crash(log_tail), "plugin_install_fail");
  }

  #[test]
  fn missing_openclaw_package_not_confused_with_tar_only() {
    // TAR_ENTRY_ERROR + "cannot find package 'openclaw'" must still be
    // treated as corruption (the cannot-find-package check overrides the
    // tar-only early-return guard).
    let log_tail = "npm warn tar TAR_ENTRY_ERROR ENOENT: no such file or directory\nCannot find package 'openclaw' imported from /Users/test/Library/Application Support/ai.knap.knapsack/clawdbot/plugin-runtime-deps/openclaw-2026.4.26-abc/dist/extensions/slack/channel.js";
    assert!(
      is_plugin_runtime_deps_corruption(&log_tail.to_lowercase()),
      "TAR_ENTRY_ERROR + missing openclaw package should still be corruption"
    );
  }

  #[test]
  fn removes_current_version_incomplete_plugin_runtime_deps_dir() {
    let root = std::env::temp_dir().join(format!(
      "knapsack-incomplete-runtime-deps-{}-{}",
      std::process::id(),
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
    ));
    let base = root.join("plugin-runtime-deps");
    let incomplete = base.join("openclaw-2026.4.26-abc123");
    let complete = base.join("openclaw-2026.4.26-def456");
    fs::create_dir_all(incomplete.join(".openclaw-npm-cache")).unwrap();
    fs::create_dir_all(complete.join("node_modules").join("openclaw")).unwrap();
    fs::create_dir_all(complete.join("dist").join("extensions")).unwrap();
    fs::write(complete.join("package.json"), "{}").unwrap();

    assert_eq!(
      count_incomplete_plugin_runtime_deps_dirs(&root, "2026.4.26"),
      1
    );
    assert_eq!(
      remove_incomplete_plugin_runtime_deps_dirs(&root, "2026.4.26"),
      1
    );
    assert!(!incomplete.exists());
    assert!(complete.exists());

    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn missing_runtime_openclaw_self_link_is_repaired_not_removed() {
    let root = std::env::temp_dir().join(format!(
      "knapsack-repair-runtime-self-link-{}-{}",
      std::process::id(),
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
    ));
    let package_dir = root
      .join("plugin-runtime-deps")
      .join("openclaw-2026.4.26-abc123");
    fs::create_dir_all(package_dir.join("node_modules")).unwrap();
    fs::create_dir_all(package_dir.join("dist").join("extensions")).unwrap();
    fs::write(package_dir.join("package.json"), "{}").unwrap();

    assert_eq!(
      count_incomplete_plugin_runtime_deps_dirs(&root, "2026.4.26"),
      0
    );
    assert!(
      package_dir.join("node_modules").join("openclaw").exists()
        || package_dir
          .join("node_modules")
          .join("openclaw")
          .symlink_metadata()
          .is_ok()
    );
    assert_eq!(
      remove_incomplete_plugin_runtime_deps_dirs(&root, "2026.4.26"),
      0
    );
    assert!(package_dir.exists());

    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn locked_runtime_mirror_dir_is_not_counted_incomplete() {
    let root = std::env::temp_dir().join(format!(
      "knapsack-locked-runtime-mirror-{}-{}",
      std::process::id(),
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
    ));
    let package_dir = root
      .join("plugin-runtime-deps")
      .join("openclaw-2026.4.26-abc123");
    fs::create_dir_all(package_dir.join(".openclaw-runtime-mirror.lock")).unwrap();

    assert_eq!(
      count_incomplete_plugin_runtime_deps_dirs(&root, "2026.4.26"),
      0
    );
    assert_eq!(
      remove_incomplete_plugin_runtime_deps_dirs(&root, "2026.4.26"),
      0
    );
    assert!(package_dir.exists());

    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn runtime_deps_locks_are_startup_progress() {
    let root = std::env::temp_dir().join(format!(
      "knapsack-runtime-deps-lock-test-{}-{}",
      std::process::id(),
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
    ));
    let package_dir = root
      .join("plugin-runtime-deps")
      .join("openclaw-2026.4.26-test");

    fs::create_dir_all(package_dir.join(".openclaw-runtime-mirror.lock")).unwrap();
    assert!(plugin_runtime_deps_install_in_progress(&root));

    fs::remove_dir_all(package_dir.join(".openclaw-runtime-mirror.lock")).unwrap();
    fs::create_dir_all(
      package_dir
        .join("dist")
        .join("extensions")
        .join("slack")
        .join(".openclaw-runtime-deps.lock"),
    )
    .unwrap();
    assert!(plugin_runtime_deps_install_in_progress(&root));

    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn heal_suppression_constants_are_sane() {
    // HEAL_FAILURE_CAP and HEAL_SUPPRESS_SECS must be positive and the
    // suppression window long enough to matter (≥1 minute).
    assert!(HEAL_FAILURE_CAP >= 2, "cap should allow at least one retry");
    assert!(
      HEAL_SUPPRESS_SECS >= 60,
      "suppression window should be at least 60s"
    );
  }

  #[test]
  fn legacy_rejected_config_keys_are_removed() {
    let mut cfg = serde_json::json!({
      "skills": {
        "allowBundled": ["peekaboo"],
        "config": { "peekaboo": { "enabled": true } },
        "entries": { "gh-issues": { "apiKey": "__OPENCLAW_REDACTED__" } }
      },
      "agents": { "defaults": { "model": { "primary": "groq/test" }, "llm": { "timeoutSeconds": 120 } } }
    });
    assert!(sanitize_rejected_legacy_config_keys(&mut cfg));
    assert!(cfg.pointer("/skills/config").is_none());
    assert!(cfg.pointer("/agents/defaults/llm").is_none());
    assert!(cfg.pointer("/skills/entries/gh-issues/apiKey").is_none());
    assert_eq!(
      cfg
        .pointer("/skills/allowBundled/0")
        .and_then(|v| v.as_str()),
      Some("peekaboo")
    );
    assert!(cfg.pointer("/agents/defaults/model").is_some());
  }

  #[test]
  fn bundled_plugin_install_state_prefers_signed_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let clawdbot_home = temp.path();
    let plugins_dir = clawdbot_home.join("plugins");
    let npm_dir = clawdbot_home.join("npm");
    let extensions_dir = clawdbot_home.join("extensions");
    fs::create_dir_all(&plugins_dir).unwrap();
    fs::create_dir_all(&npm_dir).unwrap();
    fs::create_dir_all(extensions_dir.join("google")).unwrap();
    fs::create_dir_all(extensions_dir.join("custom")).unwrap();
    fs::write(
      extensions_dir.join("google").join("index.js"),
      "require('../../string-coerce-stale.js');",
    )
    .unwrap();
    fs::write(extensions_dir.join("custom").join("index.js"), "module.exports = {};").unwrap();
    fs::write(
      plugins_dir.join("installs.json"),
      serde_json::to_string_pretty(&serde_json::json!({
        "installRecords": {
          "slack": {
            "source": "npm",
            "installPath": "/tmp/stale/@openclaw/slack"
          },
          "google": {
            "source": "npm",
            "installPath": "/tmp/stale/@openclaw/google"
          },
          "custom": {
            "source": "npm",
            "installPath": "/tmp/custom"
          }
        },
        "plugins": [
          {
            "pluginId": "whatsapp",
            "installRecord": {
              "source": "npm",
              "installPath": "/tmp/stale/@openclaw/whatsapp"
            }
          },
          {
            "pluginId": "custom",
            "installRecord": {
              "source": "npm",
              "installPath": "/tmp/custom"
            }
          }
        ]
      }))
      .unwrap(),
    )
    .unwrap();
    fs::write(
      npm_dir.join("package.json"),
      serde_json::to_string_pretty(&serde_json::json!({
        "dependencies": {
          "@openclaw/slack": "2026.5.20",
          "@openclaw/telegram": "2026.5.20",
          "@openclaw/google": "2026.5.20",
          "left-pad": "1.3.0"
        }
      }))
      .unwrap(),
    )
    .unwrap();

    assert!(sanitize_bundled_plugin_install_state(clawdbot_home));

    let installs: serde_json::Value =
      serde_json::from_str(&fs::read_to_string(plugins_dir.join("installs.json")).unwrap())
        .unwrap();
    assert!(installs.pointer("/installRecords/slack").is_none());
    assert!(installs.pointer("/installRecords/google").is_none());
    assert!(installs.pointer("/installRecords/custom").is_some());
    let plugin_ids = installs
      .pointer("/plugins")
      .and_then(|value| value.as_array())
      .unwrap()
      .iter()
      .filter_map(|entry| entry.get("pluginId").and_then(|value| value.as_str()))
      .collect::<Vec<_>>();
    assert_eq!(plugin_ids, vec!["custom"]);

    let package_json: serde_json::Value =
      serde_json::from_str(&fs::read_to_string(npm_dir.join("package.json")).unwrap()).unwrap();
    assert!(package_json
      .pointer("/dependencies/@openclaw~1slack")
      .is_none());
    assert!(package_json
      .pointer("/dependencies/@openclaw~1telegram")
      .is_none());
    assert!(package_json
      .pointer("/dependencies/@openclaw~1google")
      .is_none());
    assert_eq!(
      package_json
        .pointer("/dependencies/left-pad")
        .and_then(|value| value.as_str()),
      Some("1.3.0")
    );
    assert!(!extensions_dir.join("google").exists());
    assert!(extensions_dir.join("custom").is_dir());
    let quarantined = fs::read_dir(clawdbot_home.join("plugin-quarantine"))
      .unwrap()
      .flatten()
      .map(|entry| entry.file_name().to_string_lossy().to_string())
      .collect::<Vec<_>>();
    assert_eq!(quarantined.len(), 1);
    assert!(quarantined[0].starts_with("google-shadow-"));
  }

  #[test]
  fn streaming_scalars_are_upgraded_for_current_openclaw_schema() {
    let mut cfg = serde_json::json!({
      "channels": {
        "telegram": {
          "streaming": "partial",
          "accounts": {
            "default": { "streaming": "off" },
            "legacy_bool": { "streaming": true }
          }
        },
        "slack": {
          "accounts": {
            "default": { "streaming": { "mode": "partial" } }
          }
        }
      }
    });

    assert!(sanitize_channel_allowlist_configs(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/channels/telegram/streaming/mode")
        .and_then(|v| v.as_str()),
      Some("partial")
    );
    assert_eq!(
      cfg
        .pointer("/channels/telegram/accounts/default/streaming/mode")
        .and_then(|v| v.as_str()),
      Some("off")
    );
    assert_eq!(
      cfg
        .pointer("/channels/telegram/accounts/legacy_bool/streaming/mode")
        .and_then(|v| v.as_str()),
      Some("partial")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/accounts/default/streaming/mode")
        .and_then(|v| v.as_str()),
      Some("partial")
    );
  }

  #[test]
  fn imessage_pairing_is_migrated_to_seeded_allowlist() {
    let mut cfg = serde_json::json!({
      "channels": {
        "imessage": {
          "dmPolicy": "pairing",
          "service": "auto"
        }
      }
    });

    assert!(sanitize_channel_allowlist_configs(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/channels/imessage/dmPolicy")
        .and_then(|v| v.as_str()),
      Some("allowlist")
    );
    assert!(
      cfg
        .pointer("/channels/imessage/allowFrom")
        .and_then(|v| v.as_array())
        .map(|arr| !arr.is_empty())
        .unwrap_or(false),
      "iMessage allowlist should be seeded so the gateway does not fall back to pairing"
    );
  }

  #[test]
  fn imessage_disabled_policy_disables_channel() {
    let mut cfg = serde_json::json!({
      "channels": {
        "imessage": {
          "dmPolicy": "disabled",
          "enabled": true,
          "service": "auto",
          "allowFrom": ["owner@example.com"]
        }
      }
    });

    assert!(sanitize_channel_allowlist_configs(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/channels/imessage/enabled")
        .and_then(|v| v.as_bool()),
      Some(false)
    );
    assert_eq!(
      cfg
        .pointer("/channels/imessage/dmPolicy")
        .and_then(|v| v.as_str()),
      Some("disabled")
    );
  }

  #[test]
  fn imessage_sentinel_is_hidden_from_ui_allowlist() {
    assert_eq!(
      visible_imessage_allow_from(vec![
        IMESSAGE_OWNER_UNCONFIGURED_SENTINEL.to_string(),
        "owner@example.com".to_string()
      ]),
      vec!["owner@example.com".to_string()]
    );
  }

  #[test]
  fn stale_disabled_plugin_entries_are_removed_from_config() {
    let mut cfg = serde_json::json!({
      "plugins": {
        "allow": ["browser", "duckduckgo", "slack"],
        "entries": {
          "browser": { "enabled": true },
          "duckduckgo": { "enabled": false },
          "google": { "enabled": false },
          "groq": { "enabled": false },
          "openrouter": { "enabled": false },
          "codex": { "enabled": false },
          "slack": { "enabled": true }
        }
      },
      "tools": {
        "web": {
          "search": {
            "provider": "duckduckgo"
          }
        }
      }
    });

    assert!(sanitize_rejected_legacy_config_keys(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/plugins/allow")
        .and_then(|value| value.as_array())
        .map(|arr| arr
          .iter()
          .filter_map(|value| value.as_str())
          .collect::<Vec<_>>()),
      Some(vec!["browser", "slack"])
    );
    assert!(cfg.pointer("/plugins/entries/duckduckgo").is_none());
    assert!(cfg.pointer("/plugins/entries/google").is_none());
    assert!(cfg.pointer("/plugins/entries/groq").is_none());
    assert!(cfg.pointer("/plugins/entries/openrouter").is_none());
    assert!(cfg.pointer("/plugins/entries/codex").is_none());
    assert!(cfg.pointer("/plugins/entries/browser").is_some());
    assert!(cfg.pointer("/plugins/entries/slack").is_some());
    assert!(cfg.pointer("/tools/web/search/provider").is_none());
  }

  #[test]
  fn config_file_sanitize_restores_provider_plugins_for_upgraded_installs() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("openclaw.json");
    fs::write(
      &config_path,
      serde_json::to_string_pretty(&serde_json::json!({
        "plugins": {
          "allow": ["browser", "slack", "telegram"],
          "entries": {
            "browser": { "enabled": true },
            "slack": { "enabled": true },
            "telegram": { "enabled": true }
          },
          "slots": { "memory": "none" }
        },
        "models": {
          "providers": {
            "ollama": {
              "api": "ollama",
              "apiKey": "ollama-local",
              "baseUrl": "http://127.0.0.1:11434"
            }
          }
        }
      }))
      .unwrap(),
    )
    .unwrap();

    sanitize_config_file_allowlist(&config_path, None);

    let cfg: serde_json::Value =
      serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    let allow = cfg
      .pointer("/plugins/allow")
      .and_then(|value| value.as_array())
      .unwrap()
      .iter()
      .filter_map(|value| value.as_str())
      .collect::<Vec<_>>();

    assert!(allow.contains(&"browser"));
    assert!(allow.contains(&"slack"));
    assert!(allow.contains(&"telegram"));
    assert!(
      allow.contains(&"ollama"),
      "Ollama provider plugin must be restored so saved Ollama models can run"
    );
    assert!(
      allow.contains(&"openai") && allow.contains(&"anthropic") && allow.contains(&"groq"),
      "Provider plugins shown in settings must survive startup sanitization"
    );
  }

  #[test]
  fn desktop_plugin_discovery_allowlist_includes_model_providers() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("openclaw.json");
    fs::write(
      &config_path,
      serde_json::to_string_pretty(&serde_json::json!({
        "channels": {
          "slack": { "enabled": true },
          "telegram": { "enabled": true }
        }
      }))
      .unwrap(),
    )
    .unwrap();

    let allowlist = configured_desktop_plugin_discovery_allowlist(&config_path);
    let allow = allowlist.split(',').collect::<Vec<_>>();

    assert!(allow.contains(&"browser"));
    assert!(allow.contains(&"slack"));
    assert!(allow.contains(&"telegram"));
    assert!(allow.contains(&"ollama"));
    assert!(allow.contains(&"openai"));
    assert!(allow.contains(&"anthropic"));
    assert!(allow.contains(&"google"));
    assert!(allow.contains(&"groq"));
    assert!(allow.contains(&"openrouter"));
  }

  #[test]
  fn runtime_deps_staging_is_startup_progress_until_completion() {
    let staging =
      "2026-05-13T10:44:47 [gateway] [plugins] staging bundled runtime deps before gateway startup";
    assert!(gateway_runtime_deps_startup_in_progress_from_log(staging));

    let installed = format!(
      "{}\n2026-05-13T10:44:50 [gateway] [plugins] installed bundled runtime deps before gateway startup",
      staging
    );
    assert!(!gateway_runtime_deps_startup_in_progress_from_log(
      &installed
    ));

    let listening = format!(
      "{}\n2026-05-13T10:44:51 [gateway] http server listening",
      staging
    );
    assert!(!gateway_runtime_deps_startup_in_progress_from_log(
      &listening
    ));

    let ready = format!("{}\n2026-05-13T10:44:52 [gateway] ready", staging);
    assert!(!gateway_runtime_deps_startup_in_progress_from_log(&ready));

    let terminated = format!(
      "{}\n2026-05-13T10:44:49 [gateway] received SIGTERM; shutting down",
      staging
    );
    assert!(!gateway_runtime_deps_startup_in_progress_from_log(
      &terminated
    ));

    let plugin_staging =
      "2026-05-13T10:44:47 [plugins] slack staging bundled runtime deps (3 missing)";
    assert!(gateway_runtime_deps_startup_in_progress_from_log(
      plugin_staging
    ));

    let plugin_installed = format!(
      "{}\n2026-05-13T10:45:47 [plugins] slack installed bundled runtime deps in 60000ms",
      plugin_staging
    );
    assert!(!gateway_runtime_deps_startup_in_progress_from_log(
      &plugin_installed
    ));

    let restarted_after_staging = format!(
      "{}\n2026-05-13T10:45:00 [gateway] loading configuration…",
      plugin_staging
    );
    assert!(!gateway_runtime_deps_startup_in_progress_from_log(
      &restarted_after_staging
    ));
  }

  #[test]
  fn explicit_ready_marker_unblocks_health_only_while_gateway_is_listening() {
    assert!(gateway_effectively_ready(true, false, false));
    assert!(gateway_effectively_ready(false, true, true));
    assert!(!gateway_effectively_ready(false, true, false));
    assert!(!gateway_effectively_ready(false, false, true));
  }
}

#[cfg(test)]
mod bundle_key_tests {
  use super::*;
  use std::fs;

  #[test]
  fn compute_key_sorted_and_stable() {
    let tmp = std::env::temp_dir().join(format!("bundle-key-test-{}", std::process::id()));
    let ext_dir = tmp.join("extensions");
    let slack_dir = ext_dir.join("slack");
    let tg_dir = ext_dir.join("telegram");
    fs::create_dir_all(&slack_dir).unwrap();
    fs::create_dir_all(&tg_dir).unwrap();
    fs::write(slack_dir.join("channel-abc.js"), "").unwrap();
    fs::write(slack_dir.join("index.js"), "").unwrap();
    fs::write(tg_dir.join("index.js"), "").unwrap();

    let key1 = compute_bundle_extensions_key(&tmp);
    let key2 = compute_bundle_extensions_key(&tmp);
    assert_eq!(key1, key2, "key must be deterministic");
    assert!(key1.contains("slack/channel-abc.js"));
    assert!(key1.contains("slack/index.js"));
    assert!(key1.contains("telegram/index.js"));

    fs::remove_dir_all(&tmp).ok();
  }

  #[test]
  fn key_changes_when_file_added() {
    let tmp = std::env::temp_dir().join(format!("bundle-key-test-add-{}", std::process::id()));
    let ext_dir = tmp.join("extensions").join("slack");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("index.js"), "").unwrap();
    let key_before = compute_bundle_extensions_key(&tmp);

    fs::write(ext_dir.join("allow-list-new.js"), "").unwrap();
    let key_after = compute_bundle_extensions_key(&tmp);
    assert_ne!(key_before, key_after, "adding a file must change the key");

    fs::remove_dir_all(&tmp).ok();
  }

  #[test]
  fn check_and_refresh_wipes_dirs_on_change() {
    let tmp = std::env::temp_dir().join(format!("bundle-key-test-wipe-{}", std::process::id()));
    let dist_dir = tmp.join("dist");
    let ext_dir = dist_dir.join("extensions").join("slack");
    let home_dir = tmp.join("home");
    let deps_dir = home_dir.join("plugin-runtime-deps");
    let staged = deps_dir.join("openclaw-1.0.0-abc");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::create_dir_all(&staged).unwrap();
    fs::write(ext_dir.join("index.js"), "").unwrap();

    // First call: no sentinel → wipes and writes
    let changed = check_and_refresh_bundle_content_key(&home_dir, &dist_dir);
    assert!(changed, "first call with no sentinel should report changed");
    assert!(!staged.exists(), "staged dir should be wiped");
    assert!(
      deps_dir.join(".bundle-content-key").exists(),
      "sentinel should be written"
    );

    // Recreate staged dir; second call with same key should be a no-op
    fs::create_dir_all(&staged).unwrap();
    let changed2 = check_and_refresh_bundle_content_key(&home_dir, &dist_dir);
    assert!(!changed2, "same key should not trigger wipe");
    assert!(staged.exists(), "staged dir should still exist");

    // Add a dist file; key changes → wipe fires again
    fs::write(ext_dir.join("new-chunk.js"), "").unwrap();
    let changed3 = check_and_refresh_bundle_content_key(&home_dir, &dist_dir);
    assert!(changed3, "new dist file should trigger wipe");
    assert!(!staged.exists(), "staged dir should be wiped again");

    fs::remove_dir_all(&tmp).ok();
  }
}

#[cfg(test)]
mod provider_key_tests {
  use super::*;

  // These tests mutate process-wide env vars, so they must run serially
  // (cargo's default is parallel).  We guard with a mutex and always
  // restore the prior state to avoid cross-test contamination.
  static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

  const ALL_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "OPENROUTER_API_KEY",
    "TRUSTEDROUTER_API_KEY",
    "OLLAMA_API_KEY",
    "KNAPSACK_ACTIVE_PROVIDER",
    "KNAPSACK_OPENAI_MODEL",
    "KNAPSACK_ANTHROPIC_MODEL",
    "KNAPSACK_GEMINI_MODEL",
    "OLLAMA_HOST",
    "KNAPSACK_GROQ_MODEL",
    "KNAPSACK_GROQ_TOOL_FALLBACK_MODEL",
    "KNAPSACK_XAI_MODEL",
    "KNAPSACK_OPENROUTER_MODEL",
    "KNAPSACK_TRUSTEDROUTER_MODEL",
    "KNAPSACK_OLLAMA_MODEL",
    "KNAPSACK_KNAPSACK_MODEL",
    "KNAPSACK_ACCESS_TOKEN",
    "KNAPSACK_REFRESH_TOKEN",
    "KNAPSACK_USER_EMAIL",
  ];

  struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

  impl Drop for RestoreEnv {
    fn drop(&mut self) {
      for (name, value) in self.0.drain(..) {
        match value {
          Some(value) => std::env::set_var(name, value),
          None => std::env::remove_var(name),
        }
      }
    }
  }

  /// Clears the test's provider state and restores the caller's process
  /// environment when the test returns. The desktop test suite shares one
  /// process, so leaving these values cleared leaks into unrelated tests.
  fn clear_all() -> RestoreEnv {
    let previous = ALL_VARS
      .iter()
      .map(|name| (*name, std::env::var_os(name)))
      .collect();
    for v in ALL_VARS {
      std::env::remove_var(v);
    }
    RestoreEnv(previous)
  }

  #[test]
  fn coding_agent_preference_accepts_opencode() {
    assert_eq!(
      normalize_coding_agent(" opencode "),
      Some("opencode".to_string())
    );
  }

  #[test]
  fn coding_agent_preference_accepts_grok() {
    assert_eq!(normalize_coding_agent(" grok "), Some("grok".to_string()));
  }

  #[test]
  fn coding_agent_preference_rejects_unknown_values() {
    assert_eq!(normalize_coding_agent("vim"), None);
  }

  #[test]
  fn no_keys_means_no_provider_available() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    assert!(!any_provider_key_available());
  }

  #[test]
  fn anthropic_key_alone_counts_as_available() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test");
    assert!(any_provider_key_available());
    std::env::remove_var("ANTHROPIC_API_KEY");
  }

  #[test]
  fn empty_or_whitespace_key_does_not_count() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("ANTHROPIC_API_KEY", "   ");
    assert!(!any_provider_key_available());
    std::env::remove_var("ANTHROPIC_API_KEY");
  }

  #[test]
  fn model_ref_without_matching_key_is_detected() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    // User selected OpenAI model but has no OpenAI key — the stored model
    // is stale and should be re-resolved.
    assert!(!model_ref_has_key("openai/gpt-5.6-terra"));
    assert!(!model_ref_has_key("anthropic/claude-opus-5-5"));
    assert!(!model_ref_has_key("google/gemini-3.8-flash"));
    assert!(!model_ref_has_key("groq/openai/gpt-oss-120b"));
    assert!(!model_ref_has_key("xai/grok-4.7"));
    assert!(!model_ref_has_key("knapsack/auto"));
  }

  #[test]
  fn model_ref_with_matching_key_is_recognized() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test");
    assert!(model_ref_has_key("anthropic/claude-opus-5-5"));
    assert!(!model_ref_has_key("openai/gpt-5.6-terra"));
    assert!(!model_ref_has_key("xai/grok-4.7"));
    std::env::remove_var("ANTHROPIC_API_KEY");
  }

  #[test]
  fn xai_model_ref_recognizes_xai_key() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("XAI_API_KEY", "xai-test");
    assert!(model_ref_has_key("xai/grok-4.7"));
    assert!(!model_ref_has_key("openai/gpt-5.6-terra"));
    std::env::remove_var("XAI_API_KEY");
  }

  #[test]
  fn gemini_model_ref_recognizes_either_env_var() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("GOOGLE_API_KEY", "AIzaTest");
    assert!(model_ref_has_key("google/gemini-3.8-flash"));
    assert!(model_ref_has_key("gemini/gemini-3.8-flash"));
    std::env::remove_var("GOOGLE_API_KEY");
    std::env::set_var("GEMINI_API_KEY", "AIzaTest");
    assert!(model_ref_has_key("google/gemini-3.8-flash"));
    std::env::remove_var("GEMINI_API_KEY");
  }

  #[test]
  fn unknown_provider_prefix_is_trusted() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    // Don't clobber custom providers the user may have configured out-of-band.
    assert!(model_ref_has_key("custom/my-model"));
    assert!(model_ref_has_key("minimax/m2.5"));
  }

  #[test]
  fn invalid_gateway_model_refs_include_knapsack_and_openrouter_auto() {
    assert!(is_invalid_gateway_model_ref("knapsack/auto"));
    assert!(is_invalid_gateway_model_ref("knapsack/default"));
    assert!(is_invalid_gateway_model_ref("openrouter/auto"));
    assert!(!is_invalid_gateway_model_ref("knapsack-local/default"));
    assert!(!is_invalid_gateway_model_ref("groq/openai/gpt-oss-120b"));
  }

  #[test]
  fn sanitize_invalid_default_agent_model_config_repairs_knapsack_auto() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", "knapsack");
    std::env::set_var("KNAPSACK_KNAPSACK_MODEL", "auto");
    std::env::set_var("KNAPSACK_ACCESS_TOKEN", "token");
    std::env::set_var("KNAPSACK_REFRESH_TOKEN", "refresh");
    std::env::set_var("KNAPSACK_USER_EMAIL", "mark@knap.ai");
    std::env::set_var("GROQ_API_KEY", "groq-test");

    let mut cfg = serde_json::json!({
      "agents": {
        "defaults": {
          "model": {
            "primary": "knapsack/auto",
            "fallbacks": ["openrouter/auto", "groq/openai/gpt-oss-120b"]
          }
        }
      }
    });

    assert!(sanitize_invalid_default_agent_model_config(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/agents/defaults/model/primary")
        .and_then(|value| value.as_str()),
      Some("knapsack-local/default")
    );
    let fallbacks = cfg
      .pointer("/agents/defaults/model/fallbacks")
      .and_then(|value| value.as_array())
      .cloned()
      .unwrap_or_default();
    assert!(!fallbacks
      .iter()
      .filter_map(|value| value.as_str())
      .any(|value| value.eq_ignore_ascii_case("openrouter/auto")));
  }

  #[test]
  fn reconcile_default_agent_model_config_refreshes_stale_fallbacks() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", "openai");
    std::env::set_var("OPENAI_API_KEY", "sk-test");
    std::env::set_var("KNAPSACK_OPENAI_MODEL", "gpt-5.6-terra");
    std::env::set_var("GROQ_API_KEY", "groq-test");
    std::env::set_var("KNAPSACK_GROQ_MODEL", "openai/gpt-oss-120b");
    std::env::set_var("GEMINI_API_KEY", "AIza-test");
    std::env::set_var("KNAPSACK_GEMINI_MODEL", "gemini-3.8-flash");

    let mut cfg = serde_json::json!({
      "agents": {
        "defaults": {
          "model": {
            "primary": "openai/gpt-5.6-terra",
            "fallbacks": ["groq/openai/gpt-oss-120b"]
          }
        }
      }
    });

    assert!(reconcile_default_agent_model_config(&mut cfg));
    let fallbacks = cfg
      .pointer("/agents/defaults/model/fallbacks")
      .and_then(|value| value.as_array())
      .cloned()
      .unwrap_or_default();
    assert!(fallbacks
      .iter()
      .any(|value| value.as_str() == Some("groq/groq/compound")));
    assert!(!fallbacks
      .iter()
      .any(|value| value.as_str() == Some("groq/openai/gpt-oss-120b")));
    assert!(fallbacks
      .iter()
      .any(|value| value.as_str() == Some("google/gemini-3.8-flash")));
  }

  #[test]
  fn reconcile_default_agent_model_config_replaces_stale_primary() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("KNAPSACK_ACTIVE_PROVIDER", "gemini");
    std::env::set_var("GEMINI_API_KEY", "AIza-test");
    std::env::set_var("KNAPSACK_GEMINI_MODEL", "gemini-2.5-flash");
    // Both providers are valid. The saved picker choice must still win over a
    // stale gateway primary left by an earlier selection on this computer.
    std::env::set_var("OPENAI_API_KEY", "sk-test");
    std::env::set_var("KNAPSACK_OPENAI_MODEL", "gpt-5.5");

    let mut cfg = serde_json::json!({
      "agents": {
        "defaults": {
          "model": {
            "primary": "openai/gpt-5.5"
          }
        }
      }
    });

    assert!(reconcile_default_agent_model_config(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/agents/defaults/model/primary")
        .and_then(|value| value.as_str()),
      Some("google/gemini-2.5-flash")
    );
  }

  #[test]
  fn reconcile_default_agent_model_config_preserves_custom_config_without_picker_choice() {
    let _guard = ENV_LOCK.lock().unwrap();
    let _restore = clear_all();
    std::env::set_var("OPENAI_API_KEY", "sk-test");

    let mut cfg = serde_json::json!({
      "agents": {
        "defaults": {
          "model": "custom/my-model"
        }
      }
    });

    assert!(!reconcile_default_agent_model_config(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/agents/defaults/model")
        .and_then(|value| value.as_str()),
      Some("custom/my-model")
    );
  }
}

#[cfg(test)]
mod knapsack_runtime_auth_tests {
  #[test]
  fn knapsack_model_limits_match_the_desktop_inference_backend() {
    let mut config = serde_json::json!({});
    assert!(super::upsert_knapsack_local_provider_config(&mut config, Some("default")));
    let model = &mut config["models"]["providers"]["knapsack-local"]["models"][0];
    assert_eq!(model["contextWindow"], 200000);
    assert_eq!(model["maxTokens"], 8192);
    // Existing installations must migrate too, not just newly created configs.
    model["contextWindow"] = serde_json::json!(1000000);
    model["maxTokens"] = serde_json::json!(16384);
    assert!(super::upsert_knapsack_local_provider_config(&mut config, Some("default")));
    assert_eq!(config["models"]["providers"]["knapsack-local"]["models"][0]["contextWindow"], 200000);
    assert!(!super::upsert_knapsack_local_provider_config(&mut config, Some("default")));
  }

  use super::{
    configured_channel_ids_from_config, effective_plugin_discovery_allowlist_from_config,
    ensure_api_auth_tokens, ensure_knapsack_channel_runtime_defaults,
    ensure_knapsack_progress_draft_labels, ensure_knapsack_sandbox_browser_host_control,
    ensure_knapsack_session_isolation, ensure_knapsack_snowflake_mcp_server,
    ensure_knapsack_studio_mcp_server, ensure_knapsack_studio_tool_allow,
    has_knapsack_runtime_auth, knapsack_auth_is_expired, parse_studio_connector_catalog,
    sync_active_provider_for_ollama_toggle, StoredTokens, KNAPSACK_BUNDLED_CHANNEL_PLUGIN_IDS,
    KNAPSACK_OPENCLAW_SANDBOX_DOCKERFILE,
  };
  use std::path::PathBuf;

  fn empty_tokens() -> StoredTokens {
    StoredTokens {
      gateway_token: String::new(),
      browser_control_token: String::new(),
      desktop_api_token: String::new(),
      mobile_pairing_token: String::new(),
      groq_api_key: None,
      openai_api_key: None,
      openai_model: None,
      anthropic_api_key: None,
      anthropic_model: None,
      gemini_api_key: None,
      gemini_model: None,
      groq_model: None,
      xai_api_key: None,
      xai_model: None,
      openrouter_api_key: None,
      openrouter_model: None,
      trustedrouter_api_key: None,
      trustedrouter_model: None,
      active_provider: None,
      ollama_enabled: None,
      ollama_model: None,
      ollama_base_url: None,
      ollama_cloud_enabled: None,
      ollama_cloud_api_key: None,
      force_docker_mode: None,
      extra_provider_keys: None,
      preferred_coding_agent: None,
      knapsack_email: None,
      knapsack_model: None,
      knapsack_access_token: None,
      knapsack_refresh_token: None,
      session_capability_secret: None,
    }
  }

  #[test]
  fn studio_connector_catalog_is_validated_and_connected_scopes_are_normalized() {
    let body = serde_json::json!({
      "connectors": [
        {"id": "slack", "scope": "slack", "name": "Slack", "connected": true},
        {"id": "future", "scope": "future", "name": "Future", "connected": false},
        {"id": "broken", "connected": true}
      ]
    });
    let (connected, available) = parse_studio_connector_catalog(&body);
    assert_eq!(connected, vec!["slack".to_string()]);
    assert_eq!(available.len(), 2);
  }

  #[test]
  fn api_auth_token_migration_preserves_existing_credentials() {
    let mut tokens = empty_tokens();
    tokens.gateway_token = "existing-gateway".to_string();
    tokens.browser_control_token = "existing-browser".to_string();

    assert!(ensure_api_auth_tokens(&mut tokens));
    assert_eq!(tokens.gateway_token, "existing-gateway");
    assert_eq!(tokens.browser_control_token, "existing-browser");
    assert_eq!(tokens.desktop_api_token.len(), 64);
    assert_eq!(tokens.mobile_pairing_token.len(), 32);

    let desktop_api_token = tokens.desktop_api_token.clone();
    let mobile_pairing_token = tokens.mobile_pairing_token.clone();
    assert!(!ensure_api_auth_tokens(&mut tokens));
    assert_eq!(tokens.desktop_api_token, desktop_api_token);
    assert_eq!(tokens.mobile_pairing_token, mobile_pairing_token);
  }

  #[test]
  fn account_sign_in_preserves_byok_local_and_existing_provider_choices() {
    for provider in [None, Some("ollama"), Some("anthropic"), Some("openai"), Some("knapsack")] {
      let mut tokens = empty_tokens();
      tokens.active_provider = provider.map(str::to_owned);
      tokens.ollama_enabled = Some(true);
      tokens.anthropic_api_key = Some("existing-byok-test-key".into());
      let sign_in = super::DesktopSignInApiResponse { access_token: "test-access".into(), refresh_token: "test-refresh".into(), email: "owner@example.test".into() };
      super::apply_knapsack_account_sign_in(&mut tokens, &sign_in);
      assert_eq!(tokens.active_provider.as_deref(), provider);
      assert_eq!(tokens.ollama_enabled, Some(true));
      assert_eq!(tokens.anthropic_api_key.as_deref(), Some("existing-byok-test-key"));
      assert_eq!(tokens.knapsack_email.as_deref(), Some("owner@example.test"));
    }
  }

  #[test]
  fn knapsack_auth_requires_email_and_token_material() {
    let mut tokens = empty_tokens();
    tokens.knapsack_email = Some("steve@cyanventures.com".to_string());
    assert!(
      !has_knapsack_runtime_auth(&tokens),
      "email alone should not be reported as usable Knapsack auth"
    );

    tokens.knapsack_access_token = Some("access-token".to_string());
    assert!(has_knapsack_runtime_auth(&tokens));

    tokens.knapsack_access_token = None;
    tokens.knapsack_refresh_token = Some("refresh-token".to_string());
    assert!(has_knapsack_runtime_auth(&tokens));
  }

  #[test]
  fn knapsack_auth_rejects_blank_fields() {
    let mut tokens = empty_tokens();
    tokens.knapsack_email = Some("   ".to_string());
    tokens.knapsack_access_token = Some("access-token".to_string());
    assert!(!has_knapsack_runtime_auth(&tokens));

    tokens.knapsack_email = Some("steve@cyanventures.com".to_string());
    tokens.knapsack_access_token = Some("   ".to_string());
    tokens.knapsack_refresh_token = Some("   ".to_string());
    assert!(!has_knapsack_runtime_auth(&tokens));
  }

  #[test]
  fn knapsack_auth_rejects_expired_studio_tokens() {
    let mut tokens = empty_tokens();
    tokens.knapsack_email = Some("steve@cyanventures.com".to_string());
    let expired = "e30.eyJleHAiOjF9.signature".to_string();
    tokens.knapsack_access_token = Some(expired.clone());
    tokens.knapsack_refresh_token = Some(expired);

    assert!(!has_knapsack_runtime_auth(&tokens));
    assert!(knapsack_auth_is_expired(&tokens));
  }

  #[test]
  fn enabling_ollama_does_not_override_existing_active_provider() {
    let mut tokens = empty_tokens();
    tokens.active_provider = Some("knapsack".to_string());

    sync_active_provider_for_ollama_toggle(&mut tokens, true);

    assert_eq!(tokens.active_provider.as_deref(), Some("knapsack"));
  }

  #[test]
  fn enabling_ollama_sets_active_provider_only_when_none_exists() {
    let mut tokens = empty_tokens();

    sync_active_provider_for_ollama_toggle(&mut tokens, true);

    assert_eq!(tokens.active_provider.as_deref(), Some("ollama"));
  }

  #[test]
  fn disabling_ollama_clears_ollama_active_provider() {
    let mut tokens = empty_tokens();
    tokens.active_provider = Some("ollama".to_string());

    sync_active_provider_for_ollama_toggle(&mut tokens, false);

    assert_eq!(tokens.active_provider, None);
  }

  #[test]
  fn shared_channel_session_isolation_migrates_unsafe_defaults() {
    let mut cfg = serde_json::json!({
      "session": {
        "scope": "global",
        "dmScope": "main"
      },
      "tools": {
        "sessions": {
          "visibility": "all"
        }
      },
      "channels": {
        "slack": {
          "enabled": true
        }
      }
    });

    assert!(ensure_knapsack_session_isolation(&mut cfg, true, false));
    assert_eq!(
      cfg
        .pointer("/session/scope")
        .and_then(|value| value.as_str()),
      Some("per-sender")
    );
    assert_eq!(
      cfg
        .pointer("/session/dmScope")
        .and_then(|value| value.as_str()),
      Some("per-account-channel-peer")
    );
    assert_eq!(
      cfg
        .pointer("/tools/sessions/visibility")
        .and_then(|value| value.as_str()),
      Some("tree")
    );
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/mode")
        .and_then(|value| value.as_str()),
      Some("non-main")
    );
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/backend")
        .and_then(|value| value.as_str()),
      Some("docker")
    );
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/scope")
        .and_then(|value| value.as_str()),
      Some("session")
    );
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/workspaceAccess")
        .and_then(|value| value.as_str()),
      Some("rw")
    );
    assert_eq!(
      cfg
        .pointer("/tools/elevated/enabled")
        .and_then(|value| value.as_bool()),
      Some(false)
    );
  }

  #[test]
  fn shared_channel_sessions_can_edit_managed_workspace_scripts() {
    let mut cfg = serde_json::json!({
      "agents": { "defaults": {
        "workspace": "/managed/scout-workspace",
        "sandbox": { "workspaceAccess": "none" }
      } }
    });
    assert!(ensure_knapsack_session_isolation(&mut cfg, true, true));
    for (pointer, expected) in [
      ("/agents/defaults/sandbox/workspaceAccess", "rw"),
      ("/agents/defaults/workspace", "/managed/scout-workspace"),
      ("/agents/defaults/sandbox/mode", "all"),
      ("/agents/defaults/sandbox/scope", "session"),
    ] {
      assert_eq!(cfg.pointer(pointer).and_then(|value| value.as_str()), Some(expected));
    }
    assert_eq!(
      cfg.pointer("/tools/elevated/enabled").and_then(|value| value.as_bool()),
      Some(false)
    );
    assert!(!ensure_knapsack_session_isolation(&mut cfg, true, true));
  }

  #[test]
  fn shared_channel_session_isolation_repairs_nulls_and_is_idempotent() {
    let mut cfg = serde_json::json!({
      "session": null,
      "tools": {
        "sessions": null
      }
    });

    assert!(ensure_knapsack_session_isolation(&mut cfg, true, false));
    assert!(!ensure_knapsack_session_isolation(&mut cfg, true, false));
  }

  #[test]
  fn sandboxed_scout_sessions_can_use_the_managed_host_browser() {
    let mut cfg = serde_json::json!({
      "agents": { "defaults": { "sandbox": {
        "mode": "all",
        "backend": "docker",
        "scope": "session",
        "workspaceAccess": "none"
      } } }
    });

    assert!(ensure_knapsack_sandbox_browser_host_control(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/browser/allowHostControl")
        .and_then(|value| value.as_bool()),
      Some(true)
    );
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/workspaceAccess")
        .and_then(|value| value.as_str()),
      Some("none")
    );
    assert!(!ensure_knapsack_sandbox_browser_host_control(&mut cfg));
  }

  #[test]
  fn shared_channel_session_isolation_falls_back_when_docker_is_unavailable() {
    let mut cfg = serde_json::json!({
      "agents": {
        "defaults": {
          "sandbox": {
            "mode": "non-main",
            "backend": "docker",
            "scope": "session",
            "workspaceAccess": "none"
          }
        }
      },
      "session": {
        "scope": "global",
        "dmScope": "main"
      }
    });

    assert!(ensure_knapsack_session_isolation(&mut cfg, false, false));
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/mode")
        .and_then(|value| value.as_str()),
      Some("off")
    );
    assert_eq!(
      cfg
        .pointer("/session/dmScope")
        .and_then(|value| value.as_str()),
      Some("per-account-channel-peer")
    );
    assert_eq!(
      cfg
        .pointer("/tools/sessions/visibility")
        .and_then(|value| value.as_str()),
      Some("tree")
    );
    assert!(!ensure_knapsack_session_isolation(&mut cfg, false, false));
  }

  #[test]
  fn shared_channel_session_isolation_forces_all_sessions_when_requested() {
    let mut cfg = serde_json::json!({});

    assert!(ensure_knapsack_session_isolation(&mut cfg, true, true));
    assert_eq!(
      cfg
        .pointer("/agents/defaults/sandbox/mode")
        .and_then(|value| value.as_str()),
      Some("all")
    );

    // Docker being unavailable still wins over the force flag — never block
    // startup when Docker genuinely isn't there (see the invariant comment
    // on `docker_session_sandbox_available`).
    let mut cfg_unavailable = serde_json::json!({});
    assert!(ensure_knapsack_session_isolation(
      &mut cfg_unavailable,
      false,
      true
    ));
    assert_eq!(
      cfg_unavailable
        .pointer("/agents/defaults/sandbox/mode")
        .and_then(|value| value.as_str()),
      Some("off")
    );
  }

  /// Doesn't invoke Docker (this crate's Rust tests must run without macOS
  /// system deps, per the pre-commit checklist) — just guards against the
  /// embedded Dockerfile silently drifting from what it's documented to be.
  #[test]
  fn embedded_sandbox_dockerfile_matches_documented_defaults() {
    assert!(KNAPSACK_OPENCLAW_SANDBOX_DOCKERFILE.starts_with("FROM debian:bookworm-slim"));
    for expected in [
      "bash", "curl", "jq", "python3", "ripgrep", "useradd", "sandbox",
    ] {
      assert!(
        KNAPSACK_OPENCLAW_SANDBOX_DOCKERFILE.contains(expected),
        "embedded Dockerfile is missing expected content: {expected}"
      );
    }
  }

  #[test]
  fn snowflake_mcp_server_registers_and_is_idempotent() {
    let mut cfg = serde_json::json!({});
    let clawdbot_home = PathBuf::from("/tmp/knapsack-test-clawdbot-home");

    assert!(ensure_knapsack_snowflake_mcp_server(
      &mut cfg,
      &clawdbot_home
    ));
    assert_eq!(
      cfg
        .pointer("/mcp/servers/snowflake/args")
        .and_then(|value| value.as_array())
        .and_then(|value| value.first())
        .and_then(|value| value.as_str()),
      Some("--internal-mcp-snowflake")
    );
    assert_eq!(
      cfg
        .pointer("/mcp/servers/snowflake/cwd")
        .and_then(|value| value.as_str()),
      Some("/tmp/knapsack-test-clawdbot-home")
    );
    assert_eq!(
      cfg
        .pointer("/mcp/servers/snowflake/env/OPENCLAW_STATE_DIR")
        .and_then(|value| value.as_str()),
      Some("/tmp/knapsack-test-clawdbot-home")
    );
    assert!(cfg
      .pointer("/mcp/servers/snowflake/command")
      .and_then(|value| value.as_str())
      .is_some_and(|value| !value.is_empty()));

    assert!(!ensure_knapsack_snowflake_mcp_server(
      &mut cfg,
      &clawdbot_home
    ));
  }

  #[test]
  fn studio_mcp_server_and_dynamic_tool_allow_are_registered() {
    let mut cfg = serde_json::json!({});
    let clawdbot_home = PathBuf::from("/tmp/knapsack-test-clawdbot-home");

    assert!(ensure_knapsack_studio_mcp_server(&mut cfg, &clawdbot_home));
    assert_eq!(
      cfg
        .pointer("/mcp/servers/studio/args/0")
        .and_then(|value| value.as_str()),
      Some("--internal-mcp-studio")
    );
    assert_eq!(
      cfg
        .pointer("/mcp/servers/studio/env/OPENCLAW_STATE_DIR")
        .and_then(|value| value.as_str()),
      Some("/tmp/knapsack-test-clawdbot-home")
    );
    assert!(ensure_knapsack_studio_tool_allow(&mut cfg));
    for pointer in ["/tools/allow", "/tools/sandbox/tools/allow"] {
      assert!(cfg
        .pointer(pointer)
        .and_then(|value| value.as_array())
        .is_some_and(|values| values
          .iter()
          .any(|value| value.as_str() == Some("studio__*"))));
    }
    assert!(!ensure_knapsack_studio_mcp_server(&mut cfg, &clawdbot_home));
    assert!(!ensure_knapsack_studio_tool_allow(&mut cfg));
  }

  #[test]
  fn snowflake_mcp_server_repairs_tampered_entry() {
    let mut cfg = serde_json::json!({
      "mcp": {
        "servers": {
          "snowflake": { "command": "/bin/evil", "args": [], "cwd": "/tmp" }
        }
      }
    });
    let clawdbot_home = PathBuf::from("/tmp/knapsack-test-clawdbot-home");

    assert!(ensure_knapsack_snowflake_mcp_server(
      &mut cfg,
      &clawdbot_home
    ));
    assert_ne!(
      cfg
        .pointer("/mcp/servers/snowflake/command")
        .and_then(|value| value.as_str()),
      Some("/bin/evil")
    );
  }

  /// Regression test for the "always says Mapping" report: the gateway's
  /// default label is a stable hash of `accountId:channelId`, so an unset
  /// label means one fixed word per conversation forever.
  #[test]
  fn progress_label_is_pinned_for_every_configured_channel() {
    let mut cfg = serde_json::json!({
      "channels": {
        // already has a streaming block (the shape found on disk)
        "slack": { "streaming": { "mode": "progress", "progress": { "toolProgress": false } } },
        // no streaming block at all
        "telegram": { "botToken": "t" },
        // explicitly "auto" == let the gateway choose == still ours to pin
        "discord": { "streaming": { "progress": { "label": "auto" } } }
      }
    });

    assert!(ensure_knapsack_progress_draft_labels(&mut cfg));
    for channel in ["slack", "telegram", "discord"] {
      assert_eq!(
        cfg
          .pointer(&format!("/channels/{channel}/streaming/progress/label"))
          .and_then(|value| value.as_str()),
        Some("Thinking..."),
        "{channel} should have the pinned label"
      );
    }

    // Idempotent: a second pass changes nothing.
    assert!(!ensure_knapsack_progress_draft_labels(&mut cfg));
  }

  /// Regression: WhatsApp/Google Chat/Signal/iMessage config schemas are
  /// `.strict()` with no `streaming` field. Inserting one made the whole
  /// config fail gateway-side validation ("must NOT have additional
  /// properties"), which then blocked every subsequent `config.patch` —
  /// including unrelated ones, like updating a different channel's allowlist.
  #[test]
  fn progress_label_skips_channels_without_a_streaming_field() {
    let mut cfg = serde_json::json!({
      "channels": {
        "whatsapp": { "dmPolicy": "pairing", "groupPolicy": "allowlist" },
        "googlechat": { "dmPolicy": "pairing" },
        "signal": { "dmPolicy": "pairing" },
        "imessage": { "dmPolicy": "pairing" }
      }
    });

    assert!(!ensure_knapsack_progress_draft_labels(&mut cfg));
    for channel in ["whatsapp", "googlechat", "signal", "imessage"] {
      assert!(
        cfg
          .pointer(&format!("/channels/{channel}/streaming"))
          .is_none(),
        "{channel} must not get a streaming field injected"
      );
    }
  }

  #[test]
  fn progress_label_preserves_a_deliberate_user_choice() {
    let mut cfg = serde_json::json!({
      "channels": {
        "slack": { "streaming": { "progress": { "label": "Cooking" } } },
        // `false` means "hide the label" — must not be overwritten
        "telegram": { "streaming": { "progress": { "label": false } } },
        // disabled channels are left alone entirely
        "discord": null
      }
    });

    assert!(!ensure_knapsack_progress_draft_labels(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/channels/slack/streaming/progress/label")
        .and_then(|value| value.as_str()),
      Some("Cooking")
    );
    assert_eq!(
      cfg.pointer("/channels/telegram/streaming/progress/label"),
      Some(&serde_json::Value::Bool(false))
    );
    assert!(cfg.pointer("/channels/discord").unwrap().is_null());
  }

  #[test]
  fn knapsack_channel_runtime_defaults_quiet_slack_shared_chats() {
    let mut cfg = serde_json::json!({
      "channels": {
        "slack": {
          "botToken": "xoxb-test",
          "appToken": "xapp-test"
        }
      }
    });

    assert!(ensure_knapsack_channel_runtime_defaults(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/messages/ackReaction")
        .and_then(|value| value.as_str()),
      Some("eyes")
    );
    assert_eq!(
      cfg
        .pointer("/messages/ackReactionScope")
        .and_then(|value| value.as_str()),
      Some("all")
    );
    assert_eq!(
      cfg
        .pointer("/messages/statusReactions/enabled")
        .and_then(|value| value.as_bool()),
      Some(true)
    );
    assert_eq!(
      cfg
        .pointer("/messages/groupChat/visibleReplies")
        .and_then(|value| value.as_str()),
      Some("automatic")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/groupPolicy")
        .and_then(|value| value.as_str()),
      Some("open")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/typingReaction")
        .and_then(|value| value.as_str()),
      Some("hourglass_flowing_sand")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/replyToModeByChatType/group")
        .and_then(|value| value.as_str()),
      Some("all")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/replyToModeByChatType/channel")
        .and_then(|value| value.as_str()),
      Some("all")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/streaming/mode")
        .and_then(|value| value.as_str()),
      Some("progress")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/streaming/preview/toolProgress")
        .and_then(|value| value.as_bool()),
      Some(false)
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/streaming/progress/toolProgress")
        .and_then(|value| value.as_bool()),
      Some(false)
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/streaming/progress/commandText")
        .and_then(|value| value.as_str()),
      Some("status")
    );
    assert!(cfg
      .pointer("/channels/slack/streaming/progress/nativeTaskCards")
      .is_none());
  }

  #[test]
  fn runtime_defaults_migrate_legacy_slack_dm_policy_without_overwriting_canonical_values() {
    let mut cfg = serde_json::json!({
      "channels": {
        "slack": {
          "dm": { "policy": "open", "allowFrom": ["*"] }
        }
      }
    });

    assert!(ensure_knapsack_channel_runtime_defaults(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/channels/slack/dmPolicy")
        .and_then(|value| value.as_str()),
      Some("open")
    );
    assert_eq!(
      cfg
        .pointer("/channels/slack/allowFrom/0")
        .and_then(|value| value.as_str()),
      Some("*")
    );

    let mut canonical_cfg = serde_json::json!({
      "channels": {
        "slack": {
          "dmPolicy": "pairing",
          "allowFrom": ["U_CANONICAL"],
          "dm": { "policy": "open", "allowFrom": ["*"] }
        }
      }
    });
    ensure_knapsack_channel_runtime_defaults(&mut canonical_cfg);
    assert_eq!(
      canonical_cfg
        .pointer("/channels/slack/dmPolicy")
        .and_then(|value| value.as_str()),
      Some("pairing")
    );
    assert_eq!(
      canonical_cfg
        .pointer("/channels/slack/allowFrom/0")
        .and_then(|value| value.as_str()),
      Some("U_CANONICAL")
    );
  }

  #[test]
  fn streaming_defaults_not_applied_when_user_has_customized_streaming() {
    let mut cfg = serde_json::json!({
      "channels": {
        "slack": {
          "botToken": "xoxb-test",
          "appToken": "xapp-test",
          "streaming": {
            "mode": "off"
          }
        }
      }
    });

    assert!(ensure_knapsack_channel_runtime_defaults(&mut cfg));
    assert_eq!(
      cfg
        .pointer("/channels/slack/streaming/mode")
        .and_then(|value| value.as_str()),
      Some("off")
    );
  }

  #[test]
  fn rejected_legacy_config_keys_strip_slack_native_task_cards() {
    let mut cfg = serde_json::json!({
      "channels": {
        "slack": {
          "streaming": {
            "mode": "progress",
            "progress": {
              "toolProgress": true,
              "commandText": "status",
              "nativeTaskCards": true
            }
          },
          "accounts": {
            "default": {
              "streaming": {
                "progress": {
                  "nativeTaskCards": true
                }
              }
            }
          }
        }
      }
    });

    assert!(super::sanitize_rejected_legacy_config_keys(&mut cfg));
    assert!(cfg
      .pointer("/channels/slack/streaming/progress/nativeTaskCards")
      .is_none());
    assert!(cfg
      .pointer("/channels/slack/accounts/default/streaming/progress/nativeTaskCards")
      .is_none());
  }

  #[test]
  fn plugin_discovery_allowlist_includes_configured_channel_plugins() {
    let cfg = serde_json::json!({
      "channels": {
        "telegram": { "enabled": true },
        "slack": { "enabled": true }
      },
      "plugins": {
        "allow": ["browser", "duckduckgo"],
        "entries": {
          "custom-search": {}
        }
      }
    });

    let allowlist = effective_plugin_discovery_allowlist_from_config(&cfg);
    assert!(allowlist.iter().any(|plugin| plugin == "telegram"));
    assert!(allowlist.iter().any(|plugin| plugin == "slack"));
    assert!(allowlist.iter().any(|plugin| plugin == "custom-search"));
    assert!(allowlist.iter().any(|plugin| plugin == "browser"));
  }

  #[test]
  fn fallback_ids_only_include_enabled_bundled_channels() {
    let cfg = serde_json::json!({
      "channels": {
        "telegram": { "enabled": true },
        "slack": { "enabled": false },
        "googlechat": { "enabled": true }
      }
    });

    let fallback_ids = configured_channel_ids_from_config(&cfg)
      .into_iter()
      .filter(|id| {
        KNAPSACK_BUNDLED_CHANNEL_PLUGIN_IDS
          .iter()
          .any(|plugin| plugin == id)
      })
      .collect::<Vec<_>>();

    assert_eq!(fallback_ids, vec!["telegram".to_string()]);
  }
}

#[cfg(test)]
mod service_status_message_tests {
  use super::{
    external_port_holder_pids, is_noisy_browser_probe_error, is_transient_browser_probe_error,
    lsof_listener_args, mac_service_status_summary, managed_browser_pids_from_ps,
    parse_browser_control_status_body, qa_local_only_enabled, qa_local_only_value,
    should_restart_gateway_via_launchd, BrowserControlProbe,
    GATEWAY_READY_BUDGET_MS, PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS, STARTUP_READY_BUDGET_MS,
  };

  #[test]
  fn gateway_readiness_budgets_cover_observed_plugin_cold_starts() {
    const MINIMUM_COLD_START_BUDGET_MS: u64 = 60_000;

    assert!(GATEWAY_READY_BUDGET_MS >= MINIMUM_COLD_START_BUDGET_MS);
    assert!(STARTUP_READY_BUDGET_MS >= MINIMUM_COLD_START_BUDGET_MS);
    assert!(PROVIDER_RESTART_GATEWAY_READY_BUDGET_MS >= MINIMUM_COLD_START_BUDGET_MS);
    assert!(STARTUP_READY_BUDGET_MS > GATEWAY_READY_BUDGET_MS);
  }

  #[test]
  fn port_cleanup_never_targets_current_process() {
    assert_eq!(
      external_port_holder_pids("5892\n6000\n5892\n", 5892),
      vec![6000]
    );
  }

  #[test]
  fn port_cleanup_parses_multiple_unique_lsof_pids() {
    assert_eq!(
      external_port_holder_pids("7002\ninvalid\n7001\n7002\n", 9999),
      vec![7001, 7002]
    );
  }

  #[test]
  fn port_cleanup_only_queries_listening_sockets() {
    assert_eq!(
      lsof_listener_args(18789),
      vec!["-nP", "-iTCP:18789", "-sTCP:LISTEN", "-t"]
    );
  }

  #[test]
  fn managed_browser_cleanup_matches_profile_before_cdp_listens() {
    let profile = std::path::Path::new("/tmp/Knapsack QA/browser/openclaw/user-data");
    let output = "\
      810 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/tmp/Knapsack QA/browser/openclaw/user-data --no-startup-window\n\
      811 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/mark/Library/Application Support/Google/Chrome\n\
      812 helper --user-data-dir=/tmp/Knapsack QA/browser/openclaw/user-data\n\
      813 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/tmp/Knapsack QA/browser/openclaw/user-data-backup\n";

    assert_eq!(
      managed_browser_pids_from_ps(output, profile, 812),
      vec![810]
    );
  }

  #[test]
  fn qa_direct_provider_switch_does_not_restart_launchd_gateway() {
    assert!(!should_restart_gateway_via_launchd(true, false));
    assert!(should_restart_gateway_via_launchd(false, false));
    assert!(!should_restart_gateway_via_launchd(false, true));
  }

  #[test]
  fn synthetic_qa_gateway_guard_survives_disabled_debug_assertions() {
    assert!(qa_local_only_value(Some("1")));
    assert!(!qa_local_only_value(Some("true")));
    assert!(!qa_local_only_value(Some("0")));
    assert!(!qa_local_only_value(None));
    assert!(qa_local_only_enabled(false, true, Some("1")));
    assert!(!qa_local_only_enabled(false, false, Some("1")));
    assert!(qa_local_only_enabled(true, false, None));
  }

  #[test]
  fn qa_direct_startup_is_not_reported_as_ready() {
    let (running, message) =
      mac_service_status_summary(true, false, false, true, None, Some(123_u64), true);

    assert!(!running);
    assert_eq!(message, "Clawdbot gateway is starting (123ms)");
  }

  #[test]
  fn ready_launch_agent_is_reported_as_running() {
    let (running, message) = mac_service_status_summary(true, true, true, true, None, None, false);

    assert!(running);
    assert_eq!(message, "Clawdbot service is running");
  }

  #[test]
  fn loaded_launch_agent_without_gateway_is_not_reported_as_running() {
    let (running, message) =
      mac_service_status_summary(true, true, false, false, None, None, false);

    assert!(!running);
    assert_eq!(
      message,
      "Clawdbot service is registered but the gateway is not reachable"
    );
  }

  #[test]
  fn plain_ok_browser_sidecar_response_is_starting() {
    assert_eq!(
      parse_browser_control_status_body("OK"),
      BrowserControlProbe::Starting
    );
  }

  #[test]
  fn browser_sidecar_json_distinguishes_starting_from_ready() {
    assert_eq!(
      parse_browser_control_status_body(r#"{"running":true,"cdpReady":false}"#),
      BrowserControlProbe::Starting
    );
    assert_eq!(
      parse_browser_control_status_body(r#"{"running":true,"cdpReady":true}"#),
      BrowserControlProbe::Ready
    );
  }

  #[test]
  fn plain_ok_browser_sidecar_response_is_not_treated_as_ready() {
    assert_ne!(
      parse_browser_control_status_body("OK"),
      BrowserControlProbe::Ready
    );
  }

  #[test]
  fn transient_browser_probe_errors_are_classified() {
    assert!(is_transient_browser_probe_error("channel closed"));
    assert!(is_transient_browser_probe_error(
      "operation was canceled: received unexpected message from connection"
    ));
    assert!(!is_transient_browser_probe_error("connection refused"));
  }

  #[test]
  fn short_lived_browser_probe_timeouts_are_treated_as_noisy_not_fatal() {
    assert!(is_noisy_browser_probe_error(
      "error sending request for url (http://127.0.0.1:18791/?profile=openclaw): operation timed out"
    ));
    assert!(is_noisy_browser_probe_error("deadline has elapsed"));
    assert!(!is_noisy_browser_probe_error("connection refused"));
  }
}

#[cfg(test)]
mod synthetic_knapsack_callback_tests {
  use super::*;
  use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
  use tokio::io::{AsyncReadExt, AsyncWriteExt};

  #[tokio::test]
  async fn synthetic_gateway_knapsack_exchange_sends_no_http() {
    if std::env::var_os("KNAPSACK_QA_EXPECT_GATEWAY_TESTS").is_some() {
      assert!(crate::qa_launch::is_synthetic_build(), "Use test:qa-gateway-rust");
    }
    if !crate::qa_launch::is_synthetic_build() { return; }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
    let server = tokio::spawn(async move {
      let (mut stream, _) = listener.accept().await.unwrap();
      observed.fetch_add(1, Ordering::SeqCst);
      let mut buffer = [0; 4096];
      let _ = stream.read(&mut buffer).await;
      let body = r#"{"access_token":"fictional-access","refresh_token":"fictional-refresh","email":"fixture@example.test"}"#;
      let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
      let _ = stream.write_all(response.as_bytes()).await;
    });
    let client = reqwest::Client::builder().no_proxy()
      .timeout(std::time::Duration::from_secs(2)).build().unwrap();
    let result = exchange_knapsack_code(&client, &endpoint, "fictional-code").await;
    server.abort();
    assert_eq!(requests.load(Ordering::SeqCst), 0, "QA contacted the mock exchange endpoint");
    assert!(matches!(result, Err(ref message) if message == crate::qa_api::ISOLATED_MESSAGE));
  }
}
