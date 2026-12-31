use actix_web::{
  delete, get, post,
  web::{self, Data, Json},
  HttpResponse, Responder, Result,
};
use flacenc::constant::build_info::FEATURES;
use std::fs::File;
use std::io::BufWriter;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::sync::{Arc, Mutex};

use tauri::{CustomMenuItem, Manager, Window, WindowBuilder, WindowUrl};

#[cfg(target_os = "macos")]
use crate::audio::macos::{count_microphone_users, record_speaker_output};

#[cfg(target_os = "windows")]
use crate::audio::windows::{count_microphone_users, record_speaker_output};

#[cfg(target_os = "linux")]
use crate::audio::linux::{count_microphone_users, record_speaker_output};

use clap::Parser;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample};
use hound::WavWriter;

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::runtime::Handle;
use tokio::time::{sleep, timeout, Duration, Instant};
use uuid::Uuid;

use crate::audio::utils::sanitize_filename;
use crate::db::db::get_db_conn;
use crate::db::models::calendar_event::CalendarEvent;
use crate::db::models::feed_item::{FeedItem, FeedItemComplete};
use crate::db::models::meeting_insight::MeetingInsight;
use crate::db::models::thread::{Thread, ThreadType};
use crate::db::models::transcript::{Transcript, TranscriptWithContent};
use crate::error::Error;
use crate::spotlight::WINDOW_LABEL;
use crate::utils::log::knap_log_error;
use crate::RecordingState;

use super::encode::save_chunk;
use super::capture_lifecycle::CaptureSafetyAction;
#[cfg(test)]
use super::capture_lifecycle::{CaptureSafetyLease, CAPTURE_SAFETY_LIMIT, CAPTURE_SAFETY_GRACE};
use super::transcribe::{
  begin_transcription_job, finalize_chunk, generate_meeting_insight, read_live_transcript,
  unify_transcript, wait_for_transcription_jobs,
};
use cpal::SizedSample;
use hound::SampleFormat;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use tokio::sync::{mpsc, Semaphore};

pub(crate) static RECORDING_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Parser, Debug)]
struct Opt {
  /// The audio device to use
  #[arg(short, long, default_value_t = String::from("default"))]
  device: String,

  /// Use the JACK host
  #[cfg(all(
    any(
      target_os = "linux",
      target_os = "dragonfly",
      target_os = "freebsd",
      target_os = "netbsd"
    ),
    feature = "default"
  ))]
  #[arg(short, long)]
  #[allow(dead_code)]
  jack: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordStatusResponse {
  pub is_recording: bool,
  pub is_starting: bool,
  pub is_stopping: bool,
  pub thread_id: Option<u64>,
  pub feed_item_id: Option<u64>,
  pub success: bool,
  pub transcription_error: Option<String>,
  pub microphone_level: f32,
  pub capture_id: Option<String>,
  pub safety_warning_seconds: Option<u64>,
}

#[derive(Serialize)]
struct TranscriptItem {
  filename: String,
  content: String,
  thread_id: Option<u64>,
  start_time: Option<i64>,
  end_time: Option<i64>,
  participants: Option<String>,
}

#[derive(Serialize)]
struct TranscriptListResponse {
  data: TranscriptData,
}

#[derive(Serialize)]
struct TranscriptData {
  transcripts: Vec<TranscriptItem>,
}

fn sample_format(format: cpal::SampleFormat) -> hound::SampleFormat {
  if format.is_float() {
    hound::SampleFormat::Float
  } else {
    hound::SampleFormat::Int
  }
}

fn wav_spec_from_config(config: &cpal::SupportedStreamConfig) -> hound::WavSpec {
  hound::WavSpec {
    channels: config.channels() as _,
    sample_rate: config.sample_rate().0 as _,
    bits_per_sample: (config.sample_format().sample_size() * 8) as _,
    sample_format: sample_format(config.sample_format()),
  }
}

type WavWriterHandle = Arc<Mutex<Option<hound::WavWriter<BufWriter<File>>>>>;

fn write_audio_data<T, U>(
  input: &[T],
  buffer: &Arc<Mutex<super::capture_lifecycle::CaptureBuffer<i32>>>,
  gate: &super::capture_lifecycle::CaptureGate,
  channel: usize,
  sample_rate: usize,
  semaphore: Arc<Semaphore>,
  is_paused: &Arc<AtomicBool>,
) where
  T: Sample + derive_more::Debug,
  U: Sample + hound::Sample + FromSample<T> + derive_more::Debug,
  f32: FromSample<U>,
{
  if input.is_empty() {
    log::warn!("Received empty audio buffer");
    return;
  }

  let _admission = match gate.enter() { Some(admission) => admission, None => return };
  let now = Instant::now();

  if is_paused.load(Ordering::Relaxed) {
    buffer.lock().unwrap().pause_tick(now);
    return;
  }

  let samples: Vec<i32> = input
    .iter()
    .map(|&s| {
      let sample: U = U::from_sample(s);
      let f32_sample = f32::from_sample(sample);
      let samples_16bit: i32 = (f32_sample * i16::MAX as f32) as i16 as i32;
      samples_16bit
    })
    .collect();

  super::devices::update_microphone_level(&samples);
  let chunk = buffer.lock().unwrap().append(&_admission, samples, now, super::TRANSCRIPTION_CHUNK_INTERVAL);
  if let Some(chunk) = chunk {
    let chunk_samples = chunk.samples;
    let chunk_filename = chunk.filename;
    let transcript_filename = chunk.transcript_filename;
    // Register before spawning. A semaphore alone is not a completion barrier:
    // stop_recording could acquire it before this worker even starts.
    let transcription_job = begin_transcription_job();
    std::thread::spawn(move || {
      let _transcription_job = transcription_job;
      let rt = match crate::utils::runtime::background_runtime() {
        Ok(rt) => rt,
        Err(e) => {
          log::error!("Failed to create tokio runtime: {}", e);
          return;
        }
      };
      rt.block_on(async {
        save_chunk(chunk_samples, chunk_filename.clone(), channel, sample_rate);
        super::transcribe::finalize_live_chunk(chunk_filename, transcript_filename, &semaphore).await;
      });
    });

  }
}

fn setup_audio_device(
  host: &cpal::Host,
  device_name: &str,
  is_input: bool,
) -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
  // CoreAudio may return a default-device handle even when no input is
  // connected. Reject that case before asking the invalid handle for a config.
  if is_input && host.input_devices().map_err(|e| e.to_string())?.next().is_none() {
    return Err("No microphone is connected. Connect a microphone or select an available input in System Settings > Sound, then try again.".to_string());
  }
  log::info!(
    "Setting up {} device: {}",
    if is_input { "input" } else { "output" },
    device_name
  );
  let device = if is_input {
    Some(super::devices::input_device(if device_name == "default" { None } else { Some(device_name) })?)
  } else if device_name == "default" {
    host.default_output_device()
  } else {
    let devices = if is_input {
      host.input_devices()
    } else {
      host.output_devices()
    };
    match devices {
      Ok(mut devices) => devices.find(|x| x.name().map(|y| y == device_name).unwrap_or(false)),
      Err(e) => return Err(e.to_string()),
    }
  }
  .ok_or_else(|| {
    format!(
      "failed to find {} device",
      if is_input { "input" } else { "output" }
    )
  })?;

  log::info!("[recording] Selected audio device: {}", device.name().unwrap_or_default());
  let config = if is_input {
    let config = device.default_input_config().map_err(|e| {
      log::error!("Error getting default audio device config: {:?}", e);
      e.to_string()
    })?;

    log::info!(
      "Input device config: channels={}, sample_rate={}, sample_format={:?}",
      config.channels(),
      config.sample_rate().0,
      config.sample_format()
    );

    config
  } else {
    device.default_output_config().map_err(|e| {
      log::error!("Error getting default audio device config: {:?}", e);
      e.to_string()
    })?
  };

  Ok((device, config))
}

fn create_wav_writer(
  config: &cpal::SupportedStreamConfig,
  path: &PathBuf,
) -> Result<WavWriterHandle, String> {
  let spec = wav_spec_from_config(config);
  let writer = hound::WavWriter::create(path, spec).map_err(|e| e.to_string())?;
  Ok(Arc::new(Mutex::new(Some(writer))))
}

#[derive(Deserialize, Clone)]
struct StartRecordingRequest {
  thread_id: u64,
  feed_item_id: u64,
  #[serde(default)]
  event_id: u64,
  save_transcript: bool,
}

#[post("/api/knapsack/start_recording")]
pub async fn start_recording(
  recording_state: Data<RecordingState>,
  data: Json<StartRecordingRequest>,
  handle: Data<Arc<Handle>>,
  app_handle: Data<tauri::AppHandle>,
) -> Result<HttpResponse> {
  let capture_owner = match super::recovery::active_owner() {
    Ok(owner) => owner,
    Err(error) => return Ok(HttpResponse::Conflict().json(json!({
      "error": error.to_string(),
      "code": "recording_account_unverified",
      "status": "error"
    }))),
  };
  // Unsigned audio remains local-only and cannot be claimed by later sign-in.
  let snapshot_profile = if capture_owner.is_empty() {
    None
  } else {
    crate::meeting_snapshots::profile_key(Some(capture_owner.as_str()))
  };
  log::info!(
    "[recording] start_recording: thread_id={} feed_item_id={} event_id={} save_transcript={}",
    data.thread_id,
    data.feed_item_id,
    data.event_id,
    data.save_transcript
  );

  let has_system_audio_permission = crate::audio::permission::has_system_audio_permission();
  if !has_system_audio_permission {
    let message = "Meeting recording needs System Audio Recording permission to capture other participants. Knapsack only has microphone access right now, so starting this recording would miss the call audio. Enable System Audio Recording in System Settings > Privacy & Security, then try again.";
    log::warn!(
      "[recording] refusing recording without system audio permission: thread_id={} event_id={}",
      data.thread_id,
      data.event_id
    );
    return Ok(HttpResponse::BadRequest().json(json!({
      "error": message,
      "code": "system_audio_required",
      "status": "error"
    })));
  }

  let mut opt = Opt::parse();
  if opt.device == "default" {
    match super::devices::preferences(&app_handle) {
      Ok(preferences) => opt.device = preferences.microphone.unwrap_or_else(|| "default".into()),
      Err(error) => return Ok(HttpResponse::InternalServerError().json(json!({ "error": error }))),
    }
  }

  // Publish recording identity and active state atomically with respect to
  // recording deletion and note saves.
  let lifecycle_guard = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  if recording_state.is_recording.load(Ordering::Relaxed)
    || recording_state.is_stopping.load(Ordering::Relaxed)
  {
    if recording_state.is_recording.load(Ordering::Relaxed)
      && recording_state.is_paused.load(Ordering::Relaxed)
    {
      log::info!(
        "[recording] Resuming paused recording for thread_id={}",
        data.thread_id
      );
      recording_state.is_paused.store(false, Ordering::Relaxed);
      return Ok(HttpResponse::Ok().body("Recording resumed"));
    }
    log::warn!(
      "[recording] Already recording, rejecting start for thread_id={}",
      data.thread_id
    );
    return Ok(HttpResponse::InternalServerError().body("Recording is already in progress"));
  }

  // Resolve existing content before starting any audio workers. A database
  // failure must not leave an untracked recording running.
  let existing_transcript = match Transcript::find_by_thread_id(data.thread_id) {
    Ok(value) => value,
    Err(error) => return Ok(HttpResponse::InternalServerError().json(json!({"error": error.to_string()}))),
  };
  let thread_id=data.thread_id;
  let transcript_filename=existing_transcript.as_ref().map(|transcript|transcript.filename.clone()).unwrap_or_else(||Uuid::new_v4().to_string());
  if existing_transcript.is_none() {
    let mut transcript=Transcript {id:None,thread_id:Some(thread_id),filename:transcript_filename.clone(),start_time:Some(chrono::Utc::now().timestamp()),end_time:None,timestamp:None};
    if let Err(error)=transcript.create(){return Ok(HttpResponse::InternalServerError().json(json!({"error":error.to_string()})))}
  }
  let capture_id = Uuid::new_v4();
  let input_filename = format!("{}_input_{}", data.thread_id, capture_id);
  let output_filename = format!("{}_output_{}", data.thread_id, capture_id);
  let mut capture_admission=match super::recovery::begin(thread_id,&input_filename,&output_filename,&transcript_filename,&capture_owner) {
    Ok(admission)=>admission,
    Err(error)=>return Ok(HttpResponse::InternalServerError().json(json!({"error":error.to_string()}))),
  };

  {
    let mut input_filename_guard = recording_state.input_filename.lock().unwrap();
    *input_filename_guard = Some(input_filename.clone());
  }
  {
    let mut output_filename_guard = recording_state.output_filename.lock().unwrap();
    *output_filename_guard = Some(output_filename.clone());
  }
  {
    let mut thread_id_guard = recording_state.thread_id.lock().unwrap();
    *thread_id_guard = Some(data.thread_id);
  }
  {
    let mut feed_item_id_guard = recording_state.feed_item_id.lock().unwrap();
    *feed_item_id_guard = Some(data.feed_item_id);
  }

  let capture_gate = Arc::new(super::capture_lifecycle::CaptureGate::new());
  let watchdog_gate = capture_gate.clone();
  *recording_state.capture_gate.lock().unwrap() = Some(capture_gate.clone());
  *recording_state.snapshot_profile.lock().unwrap() = snapshot_profile;
  recording_state.is_starting.store(true, Ordering::Relaxed);
  recording_state.is_recording.store(true, Ordering::Relaxed);
  recording_state.is_paused.store(false, Ordering::Relaxed);
  drop(lifecycle_guard);
  log::info!("[recording] Recording state set: is_recording=true, is_paused=false");

  let host = cpal::default_host();
  log::info!(
    "[recording] Audio host: {:?}, device setting: {}",
    host.id(),
    opt.device
  );
  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let knapsack_data_dir = home_dir.join(".knapsack");

  // Clean up any stale intermediate transcript files from a previous recording of this thread.
  // These files use .append(true), so leftover content would contaminate the new recording.
  let transcripts_dir = knapsack_data_dir.join("transcripts");
  let stale_input_txt = transcripts_dir.join(format!("{}.txt", input_filename));
  let stale_output_txt = transcripts_dir.join(format!("{}.txt", output_filename));
  let _ = std::fs::remove_file(&stale_input_txt);
  let _ = std::fs::remove_file(&stale_output_txt);

  super::transcribe::clear_transcription_error(&format!("{}.txt", input_filename));
  super::transcribe::clear_transcription_error(&format!("{}.txt", output_filename));

  super::devices::update_microphone_level(&[]);

  // Setup input device
  let input_wav_path = knapsack_data_dir.join(&input_filename);
  let (mic_input_device, mic_input_config) = match setup_audio_device(&host, &opt.device, true) {
    Ok(device) => device,
    Err(error) => {
      let _startup_finalization_guard = begin_recording_finalization(&recording_state);
      if let Some(indicator_window) = app_handle.get_window("recording-indicator") {
        let _ = indicator_window.hide();
      }
      return Ok(HttpResponse::BadRequest().json(json!({
        "error": format!("Microphone could not start: {}", error),
        "code": "microphone_start_failed",
        "status": "error"
      })));
    }
  };

  let feed_item_id = data.feed_item_id;
  let thread_id = data.thread_id;

  let is_recording_state_mic = Arc::clone(&recording_state);
  let is_recording_output = capture_gate.running();
  let output_capture_gate = capture_gate.clone();
  let is_paused_output = Arc::clone(&recording_state.is_paused);

  let mic_input_config = mic_input_config.clone();
  let mic_input_device = mic_input_device.clone();
  log::debug!("--------------- MIC INPUT CFG: {:?}", mic_input_config);
  // Start system audio before the microphone and wait for a positive startup
  // acknowledgement. A meeting must never appear to be recording when the
  // speaker-output capture already failed.
  #[cfg(any(target_os = "macos", target_os = "windows"))]
  {
    let output_file_semaphore = Arc::clone(&recording_state.output_file_semaphore);
    let (startup_tx, mut startup_rx) = mpsc::unbounded_channel::<Result<(), String>>();
    let failure_tx = startup_tx.clone();
    let output_thread = handle.spawn_blocking(move || {
      let result = crate::utils::runtime::background_runtime()
        .unwrap()
        .block_on(record_speaker_output(
          is_recording_output,
          is_paused_output,
          &output_filename,
          output_file_semaphore,
          startup_tx,
          output_capture_gate,
        ));
      if let Err(e) = result {
        let message = e.to_string();
        let _ = failure_tx.send(Err(message.clone()));
        knap_log_error(
          format!("Error in speaker output recording: {:?}", message),
          None,
          None,
        );
      }
    });

    let startup_result = timeout(Duration::from_secs(8), startup_rx.recv()).await;
    match startup_result {
      Ok(Some(Ok(()))) => {
        let mut output_thread_guard = recording_state.output_thread.lock().unwrap();
        *output_thread_guard = Some(output_thread);
      }
      Ok(Some(Err(message))) => {
        let _startup_finalization_guard = begin_recording_finalization(&recording_state);
        let _ = output_thread.await;
        if let Some(indicator_window) = app_handle.get_window("recording-indicator") {
          let _ = indicator_window.hide();
        }
        return Ok(HttpResponse::BadRequest().json(json!({
          "error": format!("System audio could not start: {}", message),
          "code": "system_audio_start_failed",
          "status": "error"
        })));
      }
      Ok(None) => {
        let _startup_finalization_guard = begin_recording_finalization(&recording_state);
        let _ = output_thread.await;
        if let Some(indicator_window) = app_handle.get_window("recording-indicator") {
          let _ = indicator_window.hide();
        }
        return Ok(HttpResponse::BadRequest().json(json!({
          "error": "System audio stopped before it became ready. Check System Audio Recording permission in System Settings, restart Knapsack, and try again.",
          "code": "system_audio_start_failed",
          "status": "error"
        })));
      }
      Err(_) => {
        let startup_finalization_guard = begin_recording_finalization(&recording_state);
        // A blocking Core Audio initialization cannot always be cancelled, but
        // aborting its JoinHandle cannot stop work that is already blocking.
        // Keep deletion/start blocked until that worker actually exits.
        output_thread.abort();
        handle.spawn(async move {
          let _startup_finalization_guard = startup_finalization_guard;
          let _ = output_thread.await;
        });
        if let Some(indicator_window) = app_handle.get_window("recording-indicator") {
          let _ = indicator_window.hide();
        }
        return Ok(HttpResponse::GatewayTimeout().json(json!({
          "error": "System audio did not become ready. Check System Audio Recording permission in System Settings, restart Knapsack, and try again.",
          "code": "system_audio_start_timeout",
          "status": "error"
        })));
      }
    }
  }

  let (mic_startup_tx, mut mic_startup_rx) = mpsc::unbounded_channel::<Result<(), String>>();
  let mic_failure_tx = mic_startup_tx.clone();
  let mic_app_handle = app_handle.clone();
  let mic_thread = handle.spawn_blocking(move || {
    if let Err(e) = crate::utils::runtime::background_runtime()
      .unwrap()
      .block_on(stream_audio(
        mic_input_config,
        &mic_input_device,
        is_recording_state_mic,
        mic_app_handle.get_ref(),
        data.clone(),
        mic_startup_tx,
        capture_gate,
        input_filename,
      ))
    {
      let _ = mic_failure_tx.send(Err(e.clone()));
      knap_log_error(
        "Error in microphone recording".to_string(),
        Some(Error::KSError(e)),
        Some(true),
      );
    }
  });

  {
    let mut mic_thread_guard = recording_state.mic_thread.lock().unwrap();
    *mic_thread_guard = Some(mic_thread);
  }

  let mic_startup_error = match timeout(Duration::from_secs(8), mic_startup_rx.recv()).await {
    Ok(Some(Ok(()))) => None,
    Ok(Some(Err(error))) => Some(error),
    Ok(None) => Some("Microphone stopped before it became ready".to_string()),
    Err(_) => Some("Microphone did not become ready within 8 seconds".to_string()),
  };
  if let Some(error) = mic_startup_error {
    let finalization_guard = begin_recording_finalization(&recording_state);
    let mic = recording_state.mic_thread.lock().unwrap().take();
    let output = recording_state.output_thread.lock().unwrap().take();
    // Keep a new capture blocked until the hardware workers actually stop,
    // without making the HTTP error response wait on a stuck audio driver.
    handle.spawn(async move {
      let _finalization_guard = finalization_guard;
      if let Some(mic) = mic { let _ = mic.await; }
      if let Some(output) = output { let _ = output.await; }
    });
    return Ok(HttpResponse::BadRequest().json(json!({
      "error": format!("Microphone could not start: {}", error),
      "code": "microphone_start_failed",
      "status": "error"
    })));
  }

  let _lifecycle_guard = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  capture_admission.commit();
  recording_state.is_starting.store(false, Ordering::Relaxed);
  // The timer is a capture acknowledgement, not a startup progress indicator.
  // Only show it after audio startup and transcript creation have succeeded.
  if let Some(indicator_window) = app_handle.get_window("recording-indicator") {
    let _ = indicator_window.show();
    let _ = indicator_window.emit("recording-indicator-show", {});
  }

  // A native watchdog belongs to this capture generation, not to the webview
  // or scheduled calendar event. Start it only after both audio workers and
  // the capture receipt are ready. Synthetic QA must never post a real notification.
  if !crate::qa_launch::is_synthetic_build() {
    let watchdog_state = recording_state.get_ref().clone();
    let watchdog_app = app_handle.get_ref().clone();
    handle.spawn(run_capture_safety_watchdog(
      watchdog_app, watchdog_state, thread_id, watchdog_gate,
    ));
  }

  Ok(HttpResponse::Ok().body("Recording started successfully"))
}

#[derive(Deserialize, Clone)]
struct StopRecordingRequest {
  thread_id: u64,
  #[serde(default)]
  event_id: u64,
  save_transcript: bool,
  #[serde(default)]
  capture_id: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Metadata {
  pub filename: String,
  pub participants: Option<String>,
  pub end_time: Option<i64>,
  pub start_time: Option<i64>,
  pub thread_id: Option<u64>,
}

struct StopFinalizationGuard {
  is_stopping: Arc<AtomicBool>,
}

impl Drop for StopFinalizationGuard {
  fn drop(&mut self) {
    self.is_stopping.store(false, Ordering::Relaxed);
  }
}

#[derive(Debug, PartialEq)]
enum StopAdmissionError { Starting, Inactive, DifferentMeeting, DifferentCapture }

type CaptureGeneration = Arc<super::capture_lifecycle::CaptureGate>;

async fn run_capture_safety_watchdog(
  app: tauri::AppHandle,
  recording: RecordingState,
  thread_id: u64,
  gate: CaptureGeneration,
) {
  gate.arm_safety(Instant::now());
  loop {
    if !gate.running().load(Ordering::Acquire) { return; }
    let Some((action, wake_at)) = gate.safety_tick(Instant::now()) else { return; };
    match action {
      CaptureSafetyAction::Wait => {}
      CaptureSafetyAction::Warn => {
        // Native toast is independent of the renderer and never blocks the UI
        // or presents a stale modal over a replacement recording. The current
        // recording status exposes the warning and a generation-bound Keep
        // recording control in the app and floating pill.
        if !gate.running().load(Ordering::Acquire) { return; }
        let _ = tauri::api::notification::Notification::new(&app.config().tauri.bundle.identifier)
          .title("Knapsack recording safety check")
          .body("This recording is nearing 12 hours. Open Knapsack and choose Keep recording within 10 minutes to continue. Otherwise it safely stops.")
          .show();
      }
      CaptureSafetyAction::Stop => {
        if !gate.running().load(Ordering::Acquire) { return; }
        // Same admission/cutoff and recovery path as manual native Stop.
        // Passing the immutable generation prevents stopping a replacement
        // capture even if it belongs to the same meeting. Do not export audio,
        // request automatic notes, or clear already captured material.
        log::info!("[recording] unattended-capture safety limit reached");
        let response = finalize_recording(
          StopRecordingRequest { thread_id, event_id: 0, save_transcript: false, capture_id: Some(gate.capture_id()) },
          &recording, &app, Some(&gate),
        ).await;
        let status = response.status();
        if status != actix_web::http::StatusCode::CONFLICT
          && status != actix_web::http::StatusCode::BAD_REQUEST
        {
          let message = if status.is_success() {
            "Recording stopped at the safety limit. Open the meeting to review the saved transcript or generate notes."
          } else {
            "Recording stopped at the safety limit. Open the meeting to check the saved audio and recovery options."
          };
          let _ = tauri::api::notification::Notification::new(&app.config().tauri.bundle.identifier)
            .title("Knapsack recording stopped")
            .body(message)
            .show();
        }
        return;
      }
      CaptureSafetyAction::Finished => return,
    }
    // Manual stop cancels the watchdog immediately. If the user extends the
    // lease, the old deadline wake just observes the next warning time.
    tokio::select! {
      biased;
      _ = gate.closed() => return,
      _ = tokio::time::sleep_until(wake_at) => {}
    }
  }
}

#[cfg(any(test, knapsack_synthetic_qa))]
fn admit_recording_stop(recording_state: &RecordingState, thread_id: u64) -> Result<StopFinalizationGuard, StopAdmissionError> {
  admit_recording_stop_for_capture(recording_state, thread_id, None)
}

fn admit_recording_stop_for_capture(
  recording_state: &RecordingState,
  thread_id: u64,
  expected_gate: Option<&CaptureGeneration>,
) -> Result<StopFinalizationGuard, StopAdmissionError> {
  let _lifecycle_guard = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  if recording_state.is_starting.load(Ordering::Relaxed) { return Err(StopAdmissionError::Starting); }
  if !recording_state.is_recording.load(Ordering::Relaxed) { return Err(StopAdmissionError::Inactive); }
  if *recording_state.thread_id.lock().unwrap() != Some(thread_id) { return Err(StopAdmissionError::DifferentMeeting); }
  let gate = recording_state.capture_gate.lock().unwrap();
  if let Some(expected) = expected_gate {
    if !gate.as_ref().is_some_and(|actual| Arc::ptr_eq(actual, expected)) {
      return Err(StopAdmissionError::DifferentCapture);
    }
  }
  if let Some(gate) = gate.as_ref() { gate.close(); }
  recording_state.is_stopping.store(true, Ordering::Relaxed);
  recording_state.is_recording.store(false, Ordering::Relaxed);
  Ok(StopFinalizationGuard { is_stopping: recording_state.is_stopping.clone() })
}

fn begin_recording_finalization(recording_state: &RecordingState) -> StopFinalizationGuard {
  let _lifecycle_guard = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  if let Some(gate) = recording_state.capture_gate.lock().unwrap().as_ref() { gate.close(); }
  recording_state.is_stopping.store(true, Ordering::Relaxed);
  recording_state.is_starting.store(false, Ordering::Relaxed);
  recording_state.is_recording.store(false, Ordering::Relaxed);
  StopFinalizationGuard {
    is_stopping: recording_state.is_stopping.clone(),
  }
}

pub async fn get_metadata(thread_id: u64) -> Result<Metadata, Error> {
  let thread = match Thread::find_by_id(thread_id.clone()) {
    Ok(Some(t)) => t,
    Ok(None) => return Err(Error::KSError("Thread not found".into())),
    Err(e) => {
      return Err(Error::KSError(
        format!("Failed to get thread: {:?}", e).into(),
      ))
    }
  };

  let feed_item_id = match thread.feed_item_id {
    Some(id) => id,
    None => {
      return Err(Error::KSError(
        format!("Thread {} has no feed_item_id", thread_id).into(),
      ))
    }
  };

  let feed_item_complete = FeedItem::find_by_id_complete(feed_item_id).map_err(|e| {
    Error::KSError(format!("Failed to load feed item {}: {:?}", feed_item_id, e).into())
  })?;

  let participants = feed_item_complete
    .calendar_event
    .as_ref()
    .and_then(|c| c.attendees_json.clone());

  let end_time = feed_item_complete
    .calendar_event
    .as_ref()
    .and_then(|c| c.end);

  let start_time = feed_item_complete
    .calendar_event
    .as_ref()
    .and_then(|c| c.start)
    .or(feed_item_complete.feed_item.timestamp);

  Ok(Metadata {
    filename: feed_item_complete
      .feed_item
      .title
      .unwrap_or("Untitled".to_string()),
    participants,
    end_time,
    start_time,
    thread_id: Some(thread_id.clone()),
  })
}

// Resolve a renderer Stop to the opaque native capture identity before
// yielding. The finalizer checks the same immutable gate again under admission.
fn resolve_bound_stop_gate(
  recording: &RecordingState, thread_id: u64, capture_id: Option<&str>,
) -> Result<CaptureGeneration, StopAdmissionError> {
  let _lifecycle = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  if recording.is_starting.load(Ordering::Relaxed) { return Err(StopAdmissionError::Starting); }
  if !recording.is_recording.load(Ordering::Relaxed) { return Err(StopAdmissionError::Inactive); }
  if *recording.thread_id.lock().unwrap() != Some(thread_id) { return Err(StopAdmissionError::DifferentMeeting); }
  let gate = recording.capture_gate.lock().unwrap();
  gate.as_ref().filter(|gate| capture_id.is_some_and(|id| id == gate.capture_id().as_str())).cloned()
    .ok_or(StopAdmissionError::DifferentCapture)
}

#[tauri::command]
pub fn continue_recording(
  recording_state: tauri::State<'_, RecordingState>, capture_id: String,
) -> Result<(), String> {
  let _lifecycle = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  if !recording_state.capture_is_active() { return Err("Recording is no longer active.".into()); }
  let gate = recording_state.capture_gate.lock().unwrap();
  let gate = gate.as_ref().filter(|gate| gate.capture_id() == capture_id)
    .ok_or_else(|| "The active recording changed.".to_string())?;
  if gate.continue_safety(Instant::now()) { Ok(()) }
  else { Err("The recording safety warning is no longer active.".into()) }
}

#[post("/api/knapsack/stop_recording")]
pub async fn stop_recording(
  data: Json<StopRecordingRequest>,
  recording_state: Data<RecordingState>,
  _handle: Data<Arc<Handle>>,
  app_handle: Data<tauri::AppHandle>,
) -> HttpResponse {
  let data = data.into_inner();
  let gate = match resolve_bound_stop_gate(&recording_state, data.thread_id, data.capture_id.as_deref()) {
    Ok(gate) => gate,
    Err(StopAdmissionError::Inactive) => return HttpResponse::BadRequest().body("No recording in progress"),
    Err(StopAdmissionError::Starting) => return HttpResponse::Conflict().body("Recording is still starting. Try Stop again when startup finishes."),
    Err(StopAdmissionError::DifferentMeeting | StopAdmissionError::DifferentCapture) => {
      return HttpResponse::Conflict().body("The active recording changed. Open the active meeting to stop it.");
    }
  };
  finalize_recording(data, &recording_state, &app_handle, Some(&gate)).await
}

async fn finalize_recording(
  data: StopRecordingRequest,
  recording_state: &RecordingState,
  app_handle: &tauri::AppHandle,
  expected_gate: Option<&CaptureGeneration>,
) -> HttpResponse {
  log::info!(
    "[recording] stop_recording: thread_id={} save_transcript={}",
    data.thread_id,
    data.save_transcript
  );

  let _stop_finalization_guard = match admit_recording_stop_for_capture(recording_state, data.thread_id, expected_gate) {
    Ok(guard) => guard,
    Err(StopAdmissionError::Starting) => return HttpResponse::Conflict().body("Recording is still starting. Try Stop again when startup finishes."),
    Err(StopAdmissionError::DifferentMeeting | StopAdmissionError::DifferentCapture) => return HttpResponse::Conflict().body("The active recording changed. Open the active meeting to stop it."),
    Err(StopAdmissionError::Inactive) => {
      log::warn!("[recording] stop_recording called but no recording in progress");
      // A generation-bound watchdog/fallback may lose to a manual stop.
      // Do not hide a replacement capture's indicator from that stale path.
      if expected_gate.is_none() {
        if let Some(window) = app_handle.get_window("recording-indicator") { let _ = window.hide(); }
      }
      return HttpResponse::BadRequest().body("No recording in progress");
    }
  };
  log::info!("[recording] capture admission closed: thread_id={} cutoff={} input={:?} output={:?}; later disk writes may contain only pre-cutoff samples", data.thread_id, Utc::now().to_rfc3339(), recording_state.input_filename.lock().unwrap().as_ref(), recording_state.output_filename.lock().unwrap().as_ref());
  log::info!("[recording] is_recording set to false, waiting for threads to finish");

  // Hide the floating recording indicator pill
  if let Some(indicator_window) = app_handle.get_window("recording-indicator") {
    let _ = indicator_window.hide();
  }

  let input_filename = {
    let input_filename_guard = recording_state.input_filename.lock().unwrap();
    input_filename_guard.clone().unwrap_or_default()
  };
  let output_filename = {
    let output_filename_guard = recording_state.output_filename.lock().unwrap();
    output_filename_guard.clone().unwrap_or_default()
  };

  // Take the handles out of the mutexes BEFORE awaiting them.
  // Holding a std::sync::MutexGuard across an .await is undefined behavior
  // with tokio and causes deadlocks (the guard blocks the runtime thread pool).
  let mic_handle = recording_state.mic_thread.lock().unwrap().take();
  let output_handle = recording_state.output_thread.lock().unwrap().take();

  let mut mic_error = None;
  if let Some(handle) = mic_handle {
    if let Err(e) = handle.await {
      let err_msg = format!("Mic recording task failed to complete: {:?}", e);
      knap_log_error(
        format!("[recording_stop_mic_thread_failed] {}", err_msg),
        None,
        Some(true),
      );
      mic_error = Some(err_msg);
    }
  }

  if let Some(handle) = output_handle {
    if let Err(e) = handle.await {
      // System audio recording is optional (started only when permission is
      // granted). A panic here must not abort stop_recording — the mic track
      // and transcript are still valid and must be processed.
      log::error!("Audio output recording task failed (non-fatal): {:?}", e);
    }
  }
  if let Some(err_msg) = mic_error {
    return HttpResponse::InternalServerError().body(err_msg);
  }

  // Periodic audio chunks are transcribed on detached worker threads.
  // Wait for every registered worker before merging; otherwise Stop can race
  // ahead and generate notes from only the final chunk (usually the meeting's
  // closing remarks).
  // Cloud chunks have a five-second admission deadline and a finite total
  // transcription deadline that includes upload/auth/retries. Local recognition
  // is awaited to completion. Keep the conservative encoder/runtime barrier.
  if !wait_for_transcription_jobs(Duration::from_secs(18 * 60)).await {
    let err_msg = "Timed out waiting for all meeting audio chunks to finish transcription";
    log::error!("[recording] {}", err_msg);
    knap_log_error(
      format!("[recording_stop_transcription_timeout] {}", err_msg),
      None,
      Some(true),
    );
    return HttpResponse::InternalServerError().json(json!({
      "error": err_msg,
      "status": "error"
    }));
  }

  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let knapsack_data_dir = home_dir.join(".knapsack/transcripts");
  let input_path = knapsack_data_dir.join(&format!("{}.txt", input_filename));
  let output_path = knapsack_data_dir.join(&format!("{}.txt", output_filename));
  let thread_id = data.thread_id;
  let transcript = match Transcript::find_by_thread_id(thread_id) {
    Ok(Some(t)) => t,
    Ok(None) => {
      log::error!("Application error: Transcript not found");
      return HttpResponse::InternalServerError().json(json!({
        "error": "Transcript not found: ",
        "status": "error"
      }));
    }
    Err(e) => {
      log::error!("Application error: {:?}", e);
      return HttpResponse::InternalServerError().json(json!({
        "error": format!("Failed to retrieve transcript name: {:?}", e),
        "status": "error"
      }));
    }
  };
  let transcript_path = knapsack_data_dir.join(&transcript.filename);

  // These permits now protect file access after the explicit job barrier above.
  let semaphore_timeout = Duration::from_secs(30);
  let _input_permit = match timeout(
    semaphore_timeout,
    recording_state.input_file_semaphore.acquire(),
  )
  .await
  {
    Ok(Ok(permit)) => Some(permit),
    _ => {
      log::warn!("[recording] Timed out waiting for input semaphore — proceeding anyway");
      knap_log_error("[recording_stop_semaphore_timeout] Timed out waiting for input semaphore in stop_recording".to_string(), None, Some(false));
      None
    }
  };
  let _output_permit = match timeout(
    semaphore_timeout,
    recording_state.output_file_semaphore.acquire(),
  )
  .await
  {
    Ok(Ok(permit)) => Some(permit),
    _ => {
      log::warn!("[recording] Timed out waiting for output semaphore — proceeding anyway");
      knap_log_error("[recording_stop_semaphore_timeout] Timed out waiting for output semaphore in stop_recording".to_string(), None, Some(false));
      None
    }
  };
  match unify_transcript(
    input_path.to_str().unwrap(),
    output_path.to_str().unwrap(),
    transcript_path.to_str().unwrap(),
  ) {
    Ok(_) => {
      log::info!("Successfully combined .wav/.raw files");
      // NotFound is benign — the file may have already been cleaned up by
      // another path (e.g. interrupted recording).  Only escalate to Sentry
      // for real IO errors like permission-denied.
      if let Err(e) = std::fs::remove_file(&input_path) {
        if e.kind() == std::io::ErrorKind::NotFound {
          log::debug!(
            "input txt file already gone, skipping delete: {:?}",
            input_path
          );
        } else {
          let err_msg = format!("Failed to delete input txt file: {:?}", e);
          knap_log_error(err_msg, None, Some(true));
        }
      }
      if output_path.exists() {
        if let Err(e) = std::fs::remove_file(&output_path) {
          if e.kind() == std::io::ErrorKind::NotFound {
            log::debug!(
              "output txt file already gone, skipping delete: {:?}",
              output_path
            );
          } else {
            let err_msg = format!("Failed to delete output txt file: {:?}", e);
            knap_log_error(err_msg, None, Some(true));
          }
        }
      }
    }
    Err(e) => {
      let err_msg = format!(
        "Failed to combine input/output txt file and generate transcript: {:?}",
        e
      );
      log::error!("Application error: {:?}", e);
      knap_log_error(
        format!("[recording_stop_unify_transcript_failed] {}", err_msg),
        None,
        Some(true),
      );
      return HttpResponse::InternalServerError().json(json!({
        "error": err_msg,
        "status": "error"
      }));
    }
  };

  let save_transcript = data.save_transcript;

  if save_transcript {
    let event_id = data.event_id;
    save_transcript_for_user(thread_id.clone(), event_id.clone(), ".transcripts");
  }

  let mut thread = match Thread::find_by_id(thread_id.clone()) {
    Ok(Some(t)) => t,
    Ok(None) => {
      return HttpResponse::InternalServerError().json(json!({
        "error": format!("No thread found"),
        "status": "error"
      }));
    }
    Err(e) => {
      return HttpResponse::InternalServerError().json(json!({
        "error": format!("Failed to get thread: {:?}", e),
        "status": "error"
      }));
    }
  };

  let transcript_dir = home_dir.join(".transcripts");
  let file_name = generate_filename(
    thread
      .clone()
      .subtitle
      .unwrap_or_else(|| "Untitled".to_string()),
    thread
      .clone()
      .timestamp
      .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
  );
  let file_path = transcript_dir.join(file_name);

  thread.recorded = Some(true);
  if save_transcript {
    thread.saved_transcript = Some(file_path.to_string_lossy().to_string());
  }

  match thread.update() {
    Ok(_) => HttpResponse::Ok().json("Finished recording"),
    Err(e) => {
      log::error!("Error updating thread: {:?}", e);
      return HttpResponse::InternalServerError().json(json!({
        "error": format!("Failed to update thread: {:?}", e),
        "status": "error"
      }));
    }
  }
}

pub fn save_transcript_for_user(thread_id: u64, event_id: u64, path: &str) -> Result<(), Error> {
  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let knapsack_data_dir = home_dir.join(".knapsack");
  let temp_transcripts_dir = knapsack_data_dir.join("transcripts");

  let participants_str = CalendarEvent::get_event_participants_str(event_id).unwrap_or_default();

  let transcript = match Transcript::find_by_thread_id(thread_id) {
    Ok(Some(t)) => t,
    Ok(None) => {
      return Err(Error::KSError(
        "Couldn't transcribe audio because no Transcript row was found.".into(),
      ))
    }
    Err(_) => {
      return Err(Error::KSError(
        format!("Couldn't transcribe audio because of transcripts db error.").into(),
      ))
    }
  };
  let thread = match Thread::find_by_id(thread_id) {
    Ok(Some(t)) => t,
    Ok(None) => return Err(Error::KSError("Couldn't find thread.".into())),
    Err(_) => {
      return Err(Error::KSError(
        format!("Couldn't find thread because of db error.").into(),
      ))
    }
  };
  let temp_transcript_path = temp_transcripts_dir.join(transcript.filename);
  if temp_transcript_path.exists() {
    let content: String = read_to_string(temp_transcript_path)?;
    let file_path = home_dir.join(path);

    create_dir_all(&file_path)?;

    let file_name = generate_filename(
      thread.subtitle.unwrap_or_else(|| "Untitled".to_string()),
      thread
        .timestamp
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
    );
    let file_path = file_path.join(file_name);

    let content_w_participants = format!("{}\n\n\n{}", participants_str, content);
    let mut file = File::create(&file_path)?;
    file.write_all(content_w_participants.as_bytes())?;
    log::debug!("write transcript to users folder: {:?}", file_path);
  } else {
    log::debug!("Original transcript file not found.");
  }

  Ok(())
}

pub fn generate_filename(thread_subtitle: String, timestamp: i64) -> String {
  let re = Regex::new(r"^(.*),\s*[A-Za-z]{3}\s*\d{2},\s*\d{4}$").unwrap();
  let mut meeting_name: Option<String> = Some(thread_subtitle.to_string());
  if let Some(captures) = re.captures(&thread_subtitle.clone()) {
    meeting_name = captures.get(1).map(|m| m.as_str().to_string());
  }

  let meeting_name_sanitized = sanitize_filename(meeting_name.unwrap_or("Untitled".to_string()));
  match DateTime::from_timestamp(timestamp / 1000, 0) {
    Some(datetime_utc) => {
      let formatted_date = datetime_utc.format("%Y-%m-%d").to_string();
      return format!("{}-{}.txt", formatted_date, meeting_name_sanitized);
    }
    None => {
      log::debug!("Invalid timestamp");
      let current_date_formatted = Utc::now().format("%Y-%m-%d").to_string();
      return format!("{}-{}.txt", current_date_formatted, meeting_name_sanitized);
    }
  }
}

fn with_transcript_deletion_lifecycle<T>(action:impl FnOnce()->Result<T,Error>)->Result<T,Error> {
  let _recording=RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  let _recovery=super::recovery::lifecycle_guard();
  action()
}
fn delete_transcript_file(thread_id:u64)->Result<(),Error> {
  with_transcript_deletion_lifecycle(|| {
  if super::recovery::is_live_thread(thread_id){return Err(Error::KSError("Stop this recording before deleting its transcript".into()))}
  let transcript=Transcript::find_by_thread_id(thread_id)?.ok_or_else(||Error::KSError("Find no transcript".into()))?;
  let home=dirs::home_dir().ok_or_else(||Error::KSError("No home directory".into()))?;
  let mut paths=super::recovery::deletion_files(&home,&[thread_id])?;
  paths.push(home.join(".knapsack/transcripts").join(&transcript.filename));
  let mut connection=get_db_conn();let transaction=connection.transaction()?;
  let staged=stage_recording_paths(&home,0,Some(thread_id),paths)?;
  transaction.execute("DELETE FROM transcripts WHERE thread_id=?1",params![thread_id as i64])?;
  transaction.commit()?;
  let warnings=staged.finish();if !warnings.is_empty(){return Err(Error::KSError(warnings.join("; ")))}
  Ok(())
  })
}

#[derive(Debug)]
struct DeletedRecordingData {
  thread_ids: Vec<u64>,
  transcript_filenames: Vec<String>,
  saved_transcript_paths: Vec<String>,
  file_cleanup_warnings: Vec<String>,
}

#[derive(Debug, Default)]
struct StagedRecordingFiles {
  paths: Vec<(PathBuf, PathBuf)>,
  restore_on_drop: bool,
  manifest_path: Option<PathBuf>,
}

impl StagedRecordingFiles {
  fn restore(&mut self) -> Vec<String> {
    let mut errors = Vec::new();
    for (original, staged) in self.paths.iter().rev() {
      if let Err(error) = std::fs::rename(staged, original) {
        errors.push(format!("{}: {}", original.display(), error));
      }
    }
    errors.extend(sync_recording_directories(
      self
        .paths
        .iter()
        .filter_map(|(original, _)| original.parent()),
    ));
    self.restore_on_drop = false;
    if errors.is_empty() {
      if let Some(path) = self.manifest_path.take() {
        if let Err(error) = std::fs::remove_file(&path) {
          if error.kind() != std::io::ErrorKind::NotFound {
            errors.push(format!("{}: {}", path.display(), error));
          }
        }
      }
    }
    errors
  }

  fn finish(mut self) -> Vec<String> {
    self.restore_on_drop = false;
    let mut errors = self
      .paths
      .iter()
      .filter_map(|(_, staged)| {
        std::fs::remove_file(staged)
          .err()
          .map(|error| format!("{}: {}", staged.display(), error))
      })
      .collect::<Vec<_>>();
    errors.extend(sync_recording_directories(
      self.paths.iter().filter_map(|(_, staged)| staged.parent()),
    ));
    if errors.is_empty() {
      if let Some(path) = self.manifest_path.take() {
        if let Err(error) = std::fs::remove_file(&path) {
          if error.kind() != std::io::ErrorKind::NotFound {
            errors.push(format!("{}: {}", path.display(), error));
          }
        }
      }
    }
    errors
  }
}

pub(super) fn sync_recording_directory(path: &Path) -> std::io::Result<()> {
  #[cfg(not(target_os = "windows"))]
  {
    File::open(path)?.sync_all()
  }
  #[cfg(target_os = "windows")]
  {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
    std::fs::OpenOptions::new()
      .read(true)
      .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
      .open(path)?
      .sync_all()
  }
}

fn sync_recording_directories<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<String> {
  let mut directories = paths.map(Path::to_path_buf).collect::<HashSet<_>>();
  let mut directories = directories.drain().collect::<Vec<_>>();
  directories.sort();
  directories
    .into_iter()
    .filter_map(|directory| {
      sync_recording_directory(&directory)
        .err()
        .map(|error| format!("{}: {}", directory.display(), error))
    })
    .collect()
}

#[derive(Debug, Deserialize, Serialize)]
struct RecordingDeletionManifest {
  feed_item_id: u64,
  #[serde(default)]
  transcript_thread_id: Option<u64>,
  paths: Vec<(PathBuf, PathBuf)>,
}

impl Drop for StagedRecordingFiles {
  fn drop(&mut self) {
    if self.restore_on_drop {
      for error in self.restore() {
        log::error!("Failed to restore staged recording file: {}", error);
      }
    }
  }
}

fn delete_recording_rows<F>(
  connection: &mut Connection,
  feed_item_id: u64,
  before_delete: F,
) -> Result<DeletedRecordingData, Error>
where
  F: FnOnce(&DeletedRecordingData) -> Result<StagedRecordingFiles, Error>,
{
  let transaction = connection.transaction()?;
  let feed_item_exists = transaction
    .query_row(
      "SELECT 1 FROM feed_items WHERE id = ?1 AND (deleted IS NULL OR deleted = 0)",
      params![feed_item_id as i64],
      |_| Ok(()),
    )
    .optional()?
    .is_some();
  if !feed_item_exists {
    return Err(Error::KSError("Recording not found".to_string()));
  }

  let rows = {
    let mut statement = transaction.prepare(
      "SELECT t.id, t.thread_type, tr.filename, t.saved_transcript \
       FROM threads t \
       LEFT JOIN transcripts tr ON tr.thread_id = t.id \
       WHERE t.feed_item_id = ?1 \
       ORDER BY t.id",
    )?;
    let mapped_rows = statement.query_map(params![feed_item_id as i64], |row| {
      Ok((
        row.get::<_, i64>(0)? as u64,
        row.get::<_, String>(1)?,
        row.get::<_, Option<String>>(2)?,
        row.get::<_, Option<String>>(3)?,
      ))
    })?;
    mapped_rows.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?
  };

  if !rows.iter().any(|(_, thread_type, _, _)| {
    thread_type.eq_ignore_ascii_case(&ThreadType::MeetingNotes.to_string())
  }) {
    return Err(Error::KSError(
      "Only meeting recordings can be permanently deleted from this endpoint".to_string(),
    ));
  }

  let thread_ids = rows.iter().map(|(id, _, _, _)| *id).collect::<Vec<_>>();
  let candidate_transcript_filenames = rows
    .iter()
    .filter_map(|(_, _, filename, _)| filename.clone())
    .collect::<Vec<_>>();
  let candidate_saved_transcript_paths = rows
    .iter()
    .filter_map(|(_, _, _, path)| path.clone())
    .collect::<Vec<_>>();
  let mut transcript_filenames = Vec::new();
  for filename in candidate_transcript_filenames {
    let surviving_references: i64 = transaction.query_row(
      "SELECT COUNT(*) FROM transcripts tr \
       JOIN threads t ON t.id = tr.thread_id \
       WHERE tr.filename = ?1 AND t.feed_item_id != ?2",
      params![filename, feed_item_id as i64],
      |row| row.get(0),
    )?;
    if surviving_references == 0 {
      transcript_filenames.push(filename);
    }
  }
  let mut saved_transcript_paths = Vec::new();
  for saved_path in candidate_saved_transcript_paths {
    let surviving_references: i64 = transaction.query_row(
      "SELECT COUNT(*) FROM threads WHERE saved_transcript = ?1 AND feed_item_id != ?2",
      params![saved_path, feed_item_id as i64],
      |row| row.get(0),
    )?;
    if surviving_references == 0 {
      saved_transcript_paths.push(saved_path);
    }
  }

  let deleted = DeletedRecordingData {
    thread_ids,
    transcript_filenames,
    saved_transcript_paths,
    file_cleanup_warnings: Vec::new(),
  };
  // Move files aside while the database transaction is still rollbackable.
  // The guard restores every staged file if a SQL statement or commit fails.
  let staged_files = before_delete(&deleted)?;

  transaction.execute(
    "DELETE FROM message_feedbacks WHERE message_id IN (\
       SELECT m.id FROM messages m JOIN threads t ON t.id = m.thread_id WHERE t.feed_item_id = ?1\
     )",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "DELETE FROM meeting_insights WHERE thread_id IN (SELECT id FROM threads WHERE feed_item_id = ?1)",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "DELETE FROM transcripts WHERE thread_id IN (SELECT id FROM threads WHERE feed_item_id = ?1)",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "DELETE FROM messages WHERE thread_id IN (SELECT id FROM threads WHERE feed_item_id = ?1)",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "UPDATE automation_runs SET thread_id = NULL WHERE thread_id IN (SELECT id FROM threads WHERE feed_item_id = ?1)",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "UPDATE automation_runs SET feed_item_id = NULL WHERE feed_item_id = ?1",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "DELETE FROM threads WHERE feed_item_id = ?1",
    params![feed_item_id as i64],
  )?;
  transaction.execute(
    "DELETE FROM feed_items WHERE id = ?1",
    params![feed_item_id as i64],
  )?;
  transaction.commit()?;

  let mut deleted = deleted;
  deleted.file_cleanup_warnings = staged_files.finish();
  Ok(deleted)
}

fn recording_file_candidates(
  home_dir: &Path,
  deleted: &DeletedRecordingData,
) -> Result<Vec<PathBuf>, Error> {
  let transcript_dir = home_dir.join(".knapsack").join("transcripts");
  let notes_dir = home_dir.join(".knapsack").join("notes");
  let audio_dir = home_dir.join(".knapsack").join("audio");
  let saved_transcript_dir = home_dir.join(".transcripts");
  let mut candidates = deleted
    .transcript_filenames
    .iter()
    .filter(|filename| {
      let path = Path::new(filename);
      path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
        && path.components().count() == 1
    })
    .map(|filename| transcript_dir.join(filename))
    .collect::<Vec<_>>();
  for thread_id in &deleted.thread_ids {
    candidates.push(transcript_dir.join(format!("{}_input.txt", thread_id)));
    candidates.push(transcript_dir.join(format!("{}_output.txt", thread_id)));
    candidates.push(notes_dir.join(thread_id.to_string()));
    if transcript_dir.exists() {
      for entry in std::fs::read_dir(&transcript_dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
        if path.is_file() && name.ends_with(".txt") && (name.starts_with(&format!("{}_input_", thread_id)) || name.starts_with(&format!("{}_output_", thread_id))) {
          candidates.push(path);
        }
      }
    }
    let entries = match std::fs::read_dir(&audio_dir) {
      Ok(entries) => Some(entries),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
      Err(error) => {
        return Err(Error::KSError(format!(
          "Could not inspect recording audio files in {}: {}",
          audio_dir.display(),
          error
        )))
      }
    };
    if let Some(entries) = entries {
      let input_prefix = format!("{}_input_", thread_id);
      let output_prefix = format!("{}_output_", thread_id);
      for entry in entries {
        let entry = entry.map_err(|error| {
          Error::KSError(format!(
            "Could not inspect a recording audio file in {}: {}",
            audio_dir.display(),
            error
          ))
        })?;
        let path = entry.path();
        let Some(filename) = path.file_name().and_then(|value| value.to_str()) else {
          continue;
        };
        if path.is_file()
          && (filename.starts_with(&input_prefix) || filename.starts_with(&output_prefix))
        {
          candidates.push(path);
        }
      }
    }
  }
  candidates.extend(
    deleted
      .transcript_filenames
      .iter()
      .filter(|filename| {
        let path = Path::new(filename);
        path
          .components()
          .all(|component| matches!(component, Component::Normal(_)))
          && path.components().count() == 1
      })
      .map(|filename| notes_dir.join(filename)),
  );
  candidates.extend(
    deleted
      .saved_transcript_paths
      .iter()
      .map(PathBuf::from)
      .filter(|path| path.starts_with(&saved_transcript_dir)),
  );

  candidates.extend(super::recovery::deletion_files(home_dir,&deleted.thread_ids)?);
  candidates.sort();
  candidates.dedup();
  Ok(candidates)
}

fn stage_recording_files(
  app_handle: &tauri::AppHandle,
  feed_item_id: u64,
  deleted: &DeletedRecordingData,
) -> Result<StagedRecordingFiles, Error> {
  let Some(home_dir) = dirs::home_dir() else {
    return Err(Error::KSError(
      "Could not locate the home folder for transcript cleanup".to_string(),
    ));
  };
  let mut files = recording_file_candidates(&home_dir, deleted)?;
  files.extend(crate::meeting_snapshots::deletion_paths(app_handle, &deleted.thread_ids)
    .map_err(Error::KSError)?);
  stage_recording_paths(&home_dir, feed_item_id, None, files)
}
fn stage_recording_paths(home_dir:&Path,feed_item_id:u64,transcript_thread_id:Option<u64>,candidates:Vec<PathBuf>)->Result<StagedRecordingFiles,Error> {
  let mut staged = StagedRecordingFiles {
    paths: Vec::new(),
    restore_on_drop: true,
    manifest_path: None,
  };
  let nonce = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap_or_default()
    .as_nanos();
  let planned_paths = candidates
    .iter()
    .enumerate()
    .map(|(index, path)| {
      let parent = path.parent().ok_or_else(|| {
        Error::KSError(format!("Recording file has no parent: {}", path.display()))
      })?;
      Ok((
        path.clone(),
        parent.join(format!(
          ".knapsack-recording-delete-{}-{}-{}",
          std::process::id(),
          nonce,
          index
        )),
      ))
    })
    .collect::<Result<Vec<_>, Error>>()?;
  let manifest_path = home_dir
    .join(".knapsack")
    .join(format!("recording-delete-{}-{}.json", feed_item_id, nonce));
  let manifest_temp = manifest_path.with_extension("json.tmp");
  let manifest = RecordingDeletionManifest {
    feed_item_id,
    transcript_thread_id,
    paths: planned_paths.clone(),
  };
  let manifest_bytes =
    serde_json::to_vec(&manifest).map_err(|error| Error::KSError(error.to_string()))?;
  let mut manifest_file = File::create(&manifest_temp)
    .map_err(|error| Error::KSError(format!("Could not save recording cleanup plan: {}", error)))?;
  manifest_file
    .write_all(&manifest_bytes)
    .and_then(|_| manifest_file.sync_all())
    .map_err(|error| {
      Error::KSError(format!(
        "Could not persist recording cleanup plan: {}",
        error
      ))
    })?;
  drop(manifest_file);
  std::fs::rename(&manifest_temp, &manifest_path).map_err(|error| {
    Error::KSError(format!(
      "Could not activate recording cleanup plan: {}",
      error
    ))
  })?;
  if let Some(parent) = manifest_path.parent() {
    sync_recording_directory(parent).map_err(|error| {
      Error::KSError(format!(
        "Could not persist recording cleanup plan: {}",
        error
      ))
    })?;
  }
  staged.manifest_path = Some(manifest_path);

  for (path, staged_path) in planned_paths {
    match std::fs::metadata(&path) {
      Ok(_) => {}
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
      Err(error) => {
        return Err(Error::KSError(format!(
          "Could not inspect recording file {}: {}",
          path.display(),
          error
        )))
      }
    }
    std::fs::rename(&path, &staged_path).map_err(|error| {
      Error::KSError(format!(
        "Could not stage recording file {} for deletion: {}",
        path.display(),
        error
      ))
    })?;
    staged.paths.push((path, staged_path));
  }
  let sync_errors = sync_recording_directories(
    staged
      .paths
      .iter()
      .filter_map(|(original, _)| original.parent()),
  );
  if !sync_errors.is_empty() {
    return Err(Error::KSError(format!(
      "Could not persist staged recording files: {}",
      sync_errors.join("; ")
    )));
  }
  Ok(staged)
}

fn recover_staged_recording_deletions_for_home(
  home_dir: &Path,
  synthetic_build: bool,
) -> Result<(), Error> {
  if synthetic_build {
    return Ok(());
  }
  let knapsack_dir = home_dir.join(".knapsack");
  let entries = match std::fs::read_dir(&knapsack_dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(Error::KSError(error.to_string())),
  };
  for entry in entries {
    let entry = entry.map_err(|error| Error::KSError(error.to_string()))?;
    let path = entry.path();
    let filename = path
      .file_name()
      .and_then(|value| value.to_str())
      .unwrap_or("");
    if !filename.starts_with("recording-delete-") || !filename.ends_with(".json") {
      continue;
    }
    let manifest: RecordingDeletionManifest = serde_json::from_slice(
      &std::fs::read(&path).map_err(|error| Error::KSError(error.to_string()))?,
    )
    .map_err(|error| Error::KSError(error.to_string()))?;
    let recording_exists = if let Some(thread_id)=manifest.transcript_thread_id {
      Transcript::find_by_thread_id(thread_id)?.is_some()
    }else{FeedItem::find_by_id(manifest.feed_item_id)?.is_some()};
    let mut errors = Vec::new();
    for (original, staged) in manifest.paths.iter().rev() {
      if !staged.exists() {
        continue;
      }
      let result = if recording_exists {
        std::fs::rename(staged, original)
      } else {
        std::fs::remove_file(staged)
      };
      if let Err(error) = result {
        errors.push(format!("{}: {}", staged.display(), error));
      }
    }
    if errors.is_empty() {
      std::fs::remove_file(&path).map_err(|error| Error::KSError(error.to_string()))?;
    } else {
      return Err(Error::KSError(errors.join("; ")));
    }
  }
  Ok(())
}

pub fn recover_staged_recording_deletions() -> Result<(), Error> {
  let Some(home_dir) = dirs::home_dir() else {
    return Ok(());
  };
  recover_staged_recording_deletions_for_home(&home_dir, crate::qa_launch::is_synthetic_build())
}

#[delete("/api/knapsack/recording/{feed_item_id}")]
pub async fn delete_recording(
  path: web::Path<u64>,
  recording_state: web::Data<RecordingState>,
  app_handle: web::Data<tauri::AppHandle>,
) -> HttpResponse {
  let feed_item_id = path.into_inner();
  let _lifecycle_guard = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  if (recording_state.is_recording.load(Ordering::Relaxed)
    || recording_state.is_stopping.load(Ordering::Relaxed))
    && *recording_state.feed_item_id.lock().unwrap() == Some(feed_item_id)
  {
    return HttpResponse::Conflict().json(json!({
      "success": false,
      "message": "Stop this recording before deleting it"
    }));
  }

  let _recovery_guard=super::recovery::lifecycle_guard();
  let mut connection = get_db_conn();
  match delete_recording_rows(&mut connection, feed_item_id, |deleted| {
    stage_recording_files(app_handle.get_ref(), feed_item_id, deleted)
  }) {
    Ok(deleted) => HttpResponse::Ok().json(json!({
      "success": true,
      "threadIds": deleted.thread_ids,
      "fileCleanupWarnings": deleted.file_cleanup_warnings,
    })),
    Err(Error::KSError(message)) if message == "Recording not found" => {
      HttpResponse::NotFound().json(json!({ "success": false, "message": message }))
    }
    Err(Error::KSError(message)) if message.starts_with("Only meeting recordings") => {
      HttpResponse::BadRequest().json(json!({ "success": false, "message": message }))
    }
    Err(error) => {
      log::error!("Failed to delete recording {}: {:?}", feed_item_id, error);
      HttpResponse::InternalServerError().json(json!({
        "success": false,
        "message": "The recording could not be deleted"
      }))
    }
  }
}

#[delete("/api/knapsack/transcript/{thread_id}")]
async fn delete_transcript(path: web::Path<u64>) -> impl Responder {
  let thread_id = path.into_inner();
  match delete_transcript_file(thread_id) {
    Ok(_) => HttpResponse::Ok().json(json!({
      "success": true,
      "message": "Transcript deleted successfully"
    })),
    Err(e) => {
      log::error!(
        "Failed to delete transcript file after saving notes: {:?}",
        e
      );
      return HttpResponse::InternalServerError().json(json!({
        "error": format!("{:?}", e),
        "success": false
      }));
    }
  }
}

#[get("/api/knapsack/transcript/{thread_id}")]
async fn get_transcript_by_thread_id(path: web::Path<u64>) -> impl Responder {
  let thread_id = path.into_inner();
  let transcript = match Transcript::find_by_thread_id(thread_id) {
    Ok(Some(t)) => t,
    Ok(None) => {
      return actix_web::HttpResponse::BadRequest()
        .json(json!({ "error": "transcript not found", "success": false}))
    }
    Err(e) => {
      log::error!("Failed to get transcript from DB {:?}", e);
      return actix_web::HttpResponse::BadRequest()
        .json(json!({ "error": "failed to get transcript", "success": false}));
    }
  };

  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let knapsack_data_dir = home_dir.join(".knapsack");
  let transcripts_dir = knapsack_data_dir.join("transcripts");
  let transcript_path = transcripts_dir.join(&transcript.filename.clone());

  let content = match read_to_string(transcript_path) {
    Ok(c) => c,
    Err(e) => {
      log::error!("Failed to get transcript from disk {:?}", e);
      return actix_web::HttpResponse::BadRequest()
        .json(json!({ "error": "failed to get transcript", "success": false}));
    }
  };

  let metadata = get_metadata(thread_id).await.unwrap();

  let transcript_with_content = TranscriptWithContent {
    transcript,
    content,
    filename: metadata.filename,
    start_time: metadata.start_time,
    end_time: metadata.end_time,
    participants: metadata.participants,
    thread_id: metadata.thread_id,
  };

  HttpResponse::Ok().json(json!({
    "success": true,
    "data": transcript_with_content
  }))
}

#[get("/api/knapsack/transcripts/list")]
pub async fn list_all_transcripts() -> impl Responder {
  let transcripts_from_db = match Transcript::find_all() {
    Ok(transcripts) => transcripts,
    Err(e) => {
      log::error!("Failed to get transcripts from DB: {:?}", e);
      return HttpResponse::InternalServerError().json(json!({
          "error": "Failed to get transcripts from database",
          "success": false
      }));
    }
  };

  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let knapsack_data_dir = home_dir.join(".knapsack");
  let transcripts_dir = knapsack_data_dir.join("transcripts");

  let mut transcripts = Vec::new();

  for transcript in transcripts_from_db {
    let transcript_path = transcripts_dir.join(&transcript.filename);

    let metadata = get_metadata(transcript.thread_id.unwrap()).await.unwrap();

    match std::fs::read_to_string(&transcript_path) {
      Ok(content) => {
        transcripts.push(TranscriptItem {
          filename: metadata.filename,
          content,
          thread_id: transcript.thread_id,
          start_time: metadata.start_time,
          end_time: metadata.end_time,
          participants: metadata.participants,
        });
      }
      Err(e) => {
        log::warn!(
          "Failed to read transcript file {}: {:?}",
          transcript.filename,
          e
        );
        continue;
      }
    }
  }

  HttpResponse::Ok().json(TranscriptListResponse {
    data: TranscriptData { transcripts },
  })
}

fn focus_window(window: Window) {
  window.show().expect("Failed to show window");
  window.set_focus().expect("Failed to focus window");
}

#[derive(Debug, Serialize, Clone)]
pub struct StopRecordEventPayload {
  threadId: u64,
  eventId: u64,
  saveTranscript: bool,
}



// Calendar times and microphone-device counts are not call-termination authority.
// Capture continues until explicit Stop closes the shared CaptureGate.
async fn stream_audio(
  config: cpal::SupportedStreamConfig,
  device: &cpal::Device,
  recording_state: Arc<RecordingState>,
  app_handle: &tauri::AppHandle,
  data: StartRecordingRequest,
  startup_tx: mpsc::UnboundedSender<Result<(), String>>,
  capture_gate: Arc<super::capture_lifecycle::CaptureGate>,
  input_filename: String,
) -> Result<(), String> {
  log::debug!("RECORDING MIC AUDIO! -----------------------------------");

  let err_fn = move |err| {
    log::error!("an error occurred on stream: {}", err);
  };
  let semaphore = recording_state.input_file_semaphore.clone();
  let is_paused = recording_state.is_paused.clone();

  let input_filename_clone = input_filename.clone();
  let buffer = Arc::new(Mutex::new(super::capture_lifecycle::CaptureBuffer::new(input_filename.clone())));
  let callback_buffer = buffer.clone();
  let callback_gate = capture_gate.clone();

  let channel = config.channels() as usize;
  let sample_rate = config.sample_rate().0 as usize;

  let stream = match config.sample_format() {
    cpal::SampleFormat::I8 => device
      .build_input_stream(
        &config.clone().into(),
        move |data, _: &_| {
          // Check if we're getting non-zero audio data
          let has_audio = data.iter().any(|&sample| sample != 0);
          let semaphore = semaphore.clone();
          if has_audio {
            log::debug!("Receiving I8 audio data");
          } else {
            log::debug!("Receiving NULL I8 audio data");
          }
          write_audio_data::<i8, i8>(
            data,
            &callback_buffer,
            &callback_gate,
            channel,
            sample_rate,
            semaphore,
            &is_paused,
          );
        },
        err_fn,
        None,
      )
      .map_err(|e| e.to_string())?,
    cpal::SampleFormat::I16 => device
      .build_input_stream(
        &config.clone().into(),
        move |data, _: &_| {
          let semaphore = semaphore.clone();
          // Check if we're getting non-zero audio data
          let has_audio = data.iter().any(|&sample| sample != 0);
          if has_audio {
            log::debug!("Receiving I16 audio data");
          } else {
            log::debug!("Receiving NULL I16 audio data");
          }
          write_audio_data::<i16, i16>(
            data,
            &callback_buffer,
            &callback_gate,
            channel,
            sample_rate,
            semaphore,
            &is_paused,
          );
        },
        err_fn,
        None,
      )
      .map_err(|e| e.to_string())?,
    cpal::SampleFormat::I32 => device
      .build_input_stream(
        &config.clone().into(),
        move |data, _: &_| {
          let semaphore = semaphore.clone();
          // Check if we're getting non-zero audio data
          let has_audio = data.iter().any(|&sample| sample != 0);
          if has_audio {
            log::debug!("Receiving I32 audio data");
          } else {
            log::debug!("Receiving NULL I32 audio data");
          }
          write_audio_data::<i32, i32>(
            data,
            &callback_buffer,
            &callback_gate,
            channel,
            sample_rate,
            semaphore,
            &is_paused,
          );
        },
        err_fn,
        None,
      )
      .map_err(|e| e.to_string())?,
    cpal::SampleFormat::F32 => device
      .build_input_stream(
        &config.clone().into(),
        move |data, _: &_| {
          let semaphore = semaphore.clone();
          // Check if we're getting non-zero audio data
          let has_audio = data.iter().any(|&sample| sample != 0.0);
          if has_audio {
            log::debug!("Receiving F32 audio data");
          } else {
            log::debug!("Receiving NULL F32 audio data");
          }
          write_audio_data::<f32, f32>(
            data,
            &callback_buffer,
            &callback_gate,
            channel,
            sample_rate,
            semaphore,
            &is_paused,
          );
        },
        err_fn,
        None,
      )
      .map_err(|e| e.to_string())?,
    sample_format => return Err(format!("Unsupported sample format '{sample_format}'")),
  };

  let input = super::input_stream::OwnedInput::new(stream);
  input.stream()
    .play()
    .map_err(|e| format!("Failed to start audio stream: {}", e))?;
  let _ = startup_tx.send(Ok(()));
  let start_time = Utc::now();
  // Heartbeat: every 15 minutes, generate an LLM insight from the transcript so far
  let heartbeat_interval = ChronoDuration::minutes(15);
  let mut last_heartbeat = Utc::now();

  // Derive the output filename from the input filename (replace _input with _output)
  let heartbeat_input_filename = input_filename_clone.clone();
  let heartbeat_output_filename = input_filename_clone.replace("_input", "_output");

  while capture_gate.running().load(Ordering::Acquire) {
    tokio::select! { biased; _ = capture_gate.closed() => break, _ = sleep(Duration::from_millis(100)) => {} }
    let elapsed_time = Utc::now() - start_time;

    // 15-minute heartbeat: generate insight and send notification
    if (Utc::now() - last_heartbeat) >= heartbeat_interval {
      last_heartbeat = Utc::now();
      let elapsed_minutes = elapsed_time.num_minutes();
      log::info!(
        "[heartbeat] Generating meeting insight at {} minutes",
        elapsed_minutes
      );

      let insight_result = tokio::select! {
        biased;
        _ = capture_gate.closed() => break,
        result = generate_meeting_insight(&heartbeat_input_filename, &heartbeat_output_filename) => result,
      };
      match insight_result {
        Ok(insight) => {
          log::info!("[heartbeat] Insight generated: {}", &insight);
          // Persist the insight so it can be recovered from the meeting view
          if let Err(e) = MeetingInsight::create(data.thread_id, elapsed_minutes, &insight) {
            log::warn!("[heartbeat] Failed to persist meeting insight: {:?}", e);
          }
          if let Some(window) = app_handle.get_window(WINDOW_LABEL) {
            let _ = window.emit(
              "meeting_heartbeat",
              json!({
                "threadId": data.thread_id,
                "insight": insight,
                "elapsedMinutes": elapsed_minutes,
              }),
            );
          }
        }
        Err(e) => {
          log::warn!("[heartbeat] Failed to generate insight: {:?}", e);
        }
      }
    }

    // No automatic Stop on scheduled overrun, device switching, silence or
    // a CoreAudio query error. Those do not establish that a call ended.
    // The separate native emergency watchdog bounds unattended capture.

  }

  if let Err(error) = input.release() {
    // Keep the captured transcript recoverable even if the device went away.
    log::warn!("[recording] explicit microphone stop failed: {error}");
  }
  super::devices::update_microphone_level(&[]);
  // Only pre-cutoff samples remain. The shared counter also prevents the tail
  // from reusing chunk0 after the callback incremented its own captured copy.
  let tail = buffer.lock().unwrap().finish();
  let Some(tail) = tail else { return Ok(()); };
  let samples = tail.samples;
  let chunk_filename = tail.filename;
  let transcript_filename = tail.transcript_filename;
  let semaphore = recording_state.input_file_semaphore.clone();
  // Use a timeout so the mic thread doesn't block indefinitely waiting for
  // a previous chunk's transcription to finish.
  let permit = if crate::privacy_mode::is_local_only() {
    // The final chunk must queue behind earlier local chunks, even when speech
    // recognition is slower than capture. Never bypass their ordering permit.
    semaphore.acquire().await.ok()
  } else { match timeout(Duration::from_secs(30), semaphore.acquire()).await {
    Ok(Ok(p)) => Some(p),
    _ => {
      log::warn!("[recording] Timed out waiting for input semaphore in stream_audio exit — saving chunk without permit");
      None
    }
  }};
  save_chunk(samples, chunk_filename.clone(), channel, sample_rate);
  finalize_chunk(chunk_filename, transcript_filename).await;
  drop(permit);

  Ok(())
}

async fn handle_stop_events(
  app_handle: &tauri::AppHandle,
  recording_state: &RecordingState,
  capture_id: &str,
) -> Result<(), Error> {
  let (thread_id, expected_gate) = {
    let _lifecycle = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
    if !recording_state.capture_is_active() { return Ok(()); }
    let thread_id = (*recording_state.thread_id.lock().unwrap())
      .ok_or_else(|| Error::KSError("The active recording has no meeting identity.".into()))?;
    let gate = recording_state.capture_gate.lock().unwrap().clone()
      .ok_or_else(|| Error::KSError("The active recording has no capture identity.".into()))?;
    if gate.capture_id() != capture_id {
      return Err(Error::KSError("The active recording changed before Stop.".into()));
    }
    (thread_id, gate)
  };

  if let Some(window) = app_handle.get_window(WINDOW_LABEL) {
    let _ = window.emit("open_feed_item", json!({ "threadId": thread_id }));
    focus_window(window.clone());
    // Prefer the existing Notes path so it can synthesize with the user's edits.
    for _ in 0..10 {
      if !recording_state.capture_is_active() { return Ok(()); }
      let same_capture = recording_state.capture_gate.lock().unwrap()
        .as_ref().is_some_and(|gate| Arc::ptr_eq(gate, &expected_gate));
      if !same_capture {
        return Err(Error::KSError("The active recording changed before Stop.".into()));
      }
      let _ = window.emit("stop_recording", json!({ "threadId": thread_id, "captureId": expected_gate.capture_id() }));
      sleep(Duration::from_millis(500)).await;
    }
  }
  if !recording_state.capture_is_active() { return Ok(()); }

  // Do not require a mounted Notes view to stop collecting audio. The same
  // finalizer preserves the in-app transcript; do not export it from this
  // fallback without the view's save preference or start background inference.
  log::warn!("[recording] Notes did not acknowledge Stop; finalizing the same capture locally");
  let response = finalize_recording(
    StopRecordingRequest { thread_id, event_id: 0, save_transcript: false, capture_id: Some(expected_gate.capture_id()) },
    recording_state,
    app_handle,
    Some(&expected_gate),
  ).await;
  if response.status().is_success() {
    Ok(())
  } else if response.status() == actix_web::http::StatusCode::BAD_REQUEST
    && !recording_state.capture_is_active() {
    // The Notes handler won the stop race and owns finalization.
    Ok(())
  } else {
    Err(Error::KSError("Could not finalize the recording locally. Open the meeting to check recovery.".into()))
  }
}

#[tauri::command]
pub async fn emit_stop_events(
  app_handle: tauri::AppHandle,
  recording_state: tauri::State<'_, RecordingState>,
  capture_id: String,
) -> Result<(), String> {
  match handle_stop_events(&app_handle, &recording_state, &capture_id).await {
    Ok(_) => Ok(()),
    Err(e) => {
      let err_msg = format!("Error in stop Recording from tauri command: {:?}", e);
      knap_log_error(err_msg.clone(), None, None);
      Err(err_msg)
    }
  }
}



#[get("/api/knapsack/recording_status")]
async fn get_recording_status(recording_state: web::Data<RecordingState>) -> impl Responder {
  let _lifecycle = RECORDING_LIFECYCLE_LOCK.lock().unwrap();
  let is_starting = recording_state.is_starting.load(Ordering::Relaxed);
  let is_recording = recording_state.is_recording.load(Ordering::Relaxed) && !is_starting;
  let (capture_id, safety_warning_seconds) = if is_recording {
    let gate = recording_state.capture_gate.lock().unwrap();
    (
      gate.as_ref().map(|gate| gate.capture_id()),
      gate.as_ref().and_then(|gate| gate.safety_warning_remaining(Instant::now()))
        .map(|remaining| remaining.as_secs().saturating_add(u64::from(remaining.subsec_nanos() > 0)).max(1)),
    )
  } else { (None, None) };
  let thread_id = recording_state.thread_id.lock().unwrap().clone();
  let feed_item_id = recording_state.feed_item_id.lock().unwrap().clone();
  let response = RecordStatusResponse {
    is_recording,
    is_starting,
    is_stopping: recording_state.is_stopping.load(Ordering::Relaxed),
    thread_id,
    feed_item_id,
    microphone_level: if is_recording { super::devices::microphone_level() } else { 0.0 },
    capture_id,
    safety_warning_seconds,
    transcription_error: recording_state.input_filename.lock().unwrap().as_ref()
      .and_then(|name| super::transcribe::transcription_error(&format!("{}.txt", name)))
      .or_else(|| recording_state.output_filename.lock().unwrap().as_ref()
        .and_then(|name| super::transcribe::transcription_error(&format!("{}.txt", name)))),
    success: true,
  };

  HttpResponse::Ok().json(response)
}

#[get("/api/knapsack/live_transcript/{thread_id}")]
pub async fn get_live_transcript(
  path: web::Path<u64>,
  recording_state: web::Data<RecordingState>,
) -> HttpResponse {
  let requested_thread_id = path.into_inner();
  let active_thread_id = *recording_state.thread_id.lock().unwrap();
  if !recording_state.is_recording.load(Ordering::Relaxed)
    || active_thread_id != Some(requested_thread_id)
  {
    return HttpResponse::NotFound().json(json!({
      "success": false,
      "message": "This meeting is not currently recording"
    }));
  }

  let input_filename = recording_state.input_filename.lock().unwrap().clone();
  let output_filename = recording_state.output_filename.lock().unwrap().clone();
  let (Some(input_filename), Some(output_filename)) = (input_filename, output_filename) else {
    return HttpResponse::Ok().json(json!({ "success": true, "content": "" }));
  };

  match read_live_transcript(&input_filename, &output_filename) {
    Ok(content) => HttpResponse::Ok().json(json!({ "success": true, "content": content })),
    Err(error) => HttpResponse::InternalServerError().json(json!({
      "success": false,
      "message": format!("Could not read the live transcript: {:?}", error)
    })),
  }
}

#[get("/api/knapsack/mic/usage")]
async fn get_mic_usage() -> impl Responder {
  let users = count_microphone_users();
  HttpResponse::Ok().json(users)
}

#[post("/api/knapsack/pause_recording")]
pub async fn pause_recording(recording_state: Data<RecordingState>) -> HttpResponse {
  log::info!("[recording] pause_recording called");

  if !recording_state.is_recording.load(Ordering::Relaxed) {
    log::warn!("[recording] pause_recording called but no recording in progress");
    return HttpResponse::BadRequest().body("No recording in progress");
  }

  recording_state.is_paused.store(true, Ordering::Relaxed);
  log::info!("[recording] Recording paused successfully");
  HttpResponse::Ok().body("Recording paused")
}

#[get("/api/knapsack/meeting_insights/{thread_id}")]
pub async fn get_meeting_insights(path: web::Path<u64>) -> impl Responder {
  let thread_id = path.into_inner();
  match MeetingInsight::find_by_thread_id(thread_id) {
    Ok(insights) => HttpResponse::Ok().json(json!({
      "success": true,
      "data": insights,
    })),
    Err(e) => {
      log::error!(
        "Failed to get meeting insights for thread {}: {:?}",
        thread_id,
        e
      );
      HttpResponse::InternalServerError().json(json!({
        "error": "Failed to get meeting insights",
        "success": false,
      }))
    }
  }
}

/// Fixed native-runtime QA only: injects fictional samples, never opens hardware.
#[cfg(knapsack_synthetic_qa)]
pub(crate) async fn native_capture_probe() -> Result<(), &'static str> {
  use super::capture_lifecycle::{CaptureBuffer, CaptureGate};
  if !crate::qa_launch::is_synthetic_build() { return Err("not_synthetic"); }
  for round in 0..3 {
    let state = RecordingState::default();
    let gate = Arc::new(CaptureGate::new());
    let buffer = Arc::new(Mutex::new(CaptureBuffer::synthetic_in_memory(format!("900201_input_synthetic-{round}"))));
    let semaphore = Arc::new(Semaphore::new(1));
    let paused = Arc::new(AtomicBool::new(false));
    *state.capture_gate.lock().unwrap() = Some(gate.clone());
    *state.thread_id.lock().unwrap() = Some(900201);
    state.is_starting.store(true, Ordering::Relaxed);
    state.is_recording.store(true, Ordering::Relaxed);
    if admit_recording_stop(&state, 900201).err() != Some(StopAdmissionError::Starting) || gate.enter().is_none() { return Err("startup_stop"); }
    { let _lock = RECORDING_LIFECYCLE_LOCK.lock().unwrap(); state.is_starting.store(false, Ordering::Relaxed); }
    write_audio_data::<i16,i16>(&[100,200], &buffer, &gate, 1, 48000, semaphore.clone(), &paused);
    paused.store(true, Ordering::Relaxed);
    write_audio_data::<i16,i16>(&[300], &buffer, &gate, 1, 48000, semaphore.clone(), &paused);
    paused.store(false, Ordering::Relaxed);
    let (started, ready) = tokio::sync::oneshot::channel();
    let heartbeat_gate = gate.clone();
    let heartbeat = tokio::spawn(async move {
      tokio::select! { biased;
        _ = heartbeat_gate.closed() => {},
        _ = async move { let _ = started.send(()); std::future::pending::<()>().await } => {}
      }
    });
    ready.await.map_err(|_| "heartbeat_start")?;
    if admit_recording_stop(&state, 900202).err() != Some(StopAdmissionError::DifferentMeeting) { return Err("foreign_stop"); }
    let finalizing = admit_recording_stop(&state, 900201).map_err(|_| "accepted_stop")?;
    if admit_recording_stop(&state, 900201).err() != Some(StopAdmissionError::Inactive) { return Err("repeat_stop"); }
    for _ in 0..20 { write_audio_data::<i16,i16>(&[400], &buffer, &gate, 1, 48000, semaphore.clone(), &paused); }
    timeout(Duration::from_millis(500), heartbeat).await.map_err(|_| "heartbeat_cancel")?.map_err(|_| "heartbeat_join")?;
    let tail = buffer.lock().unwrap().finish().ok_or("tail_missing")?;
    if tail.samples.len()!=2 || tail.filename!=format!("900201_input_synthetic-{round}_0.flac") || buffer.lock().unwrap().finish().is_some() { return Err("tail_identity"); }
    drop(finalizing);
    *state.capture_gate.lock().unwrap() = Some(Arc::new(CaptureGate::new()));
    if gate.enter().is_some() { return Err("old_capture_reopened"); }
  }
  #[cfg(target_os="macos")]
  super::macos::native_tap_probe()?;
  Ok(())
}

#[cfg(test)]
mod tests {
  #[test]
  fn transcript_only_deletion_waits_for_start_to_finish_capture_admission() {
    use std::sync::{Arc,atomic::{AtomicUsize,Ordering},mpsc};
    let phase=Arc::new(AtomicUsize::new(1));let observed=phase.clone();let (sent,received)=mpsc::channel();
    let starting=super::RECORDING_LIFECYCLE_LOCK.lock().unwrap();
    let worker=std::thread::spawn(move||{sent.send(()).unwrap();super::with_transcript_deletion_lifecycle(||{assert_eq!(observed.load(Ordering::SeqCst),2);Ok(())}).unwrap();});
    received.recv().unwrap();phase.store(2,Ordering::SeqCst);drop(starting);worker.join().unwrap();
  }

  #[test]
  fn recording_deletion_stages_recovery_receipts_and_restores_on_failure() {
    let home=tempfile::tempdir().unwrap();let queue=home.path().join(".knapsack/transcription-queue-v1");std::fs::create_dir_all(&queue).unwrap();
    let receipt=queue.join("42_input_3ff2ba37-4e89-48ee-90bf-6c3c9cb80516.json");std::fs::write(&receipt,"synthetic transcript receipt").unwrap();
    let staged=super::stage_recording_paths(home.path(),0,Some(42),vec![receipt.clone()]).unwrap();
    assert!(!receipt.exists());drop(staged);assert_eq!(std::fs::read_to_string(&receipt).unwrap(),"synthetic transcript receipt");
    let staged=super::stage_recording_paths(home.path(),0,Some(42),vec![receipt.clone()]).unwrap();assert!(staged.finish().is_empty());assert!(!receipt.exists());
  }

  #[test]
  fn synthetic_qa_startup_preserves_staged_production_recordings_with_empty_database() {
    let production_home = tempfile::tempdir().unwrap();
    let production_dir = production_home.path().join(".knapsack");
    std::fs::create_dir_all(&production_dir).unwrap();
    let original = production_dir.join("audio/original.flac");
    let staged = production_dir.join("audio/original.flac.staged");
    std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
    std::fs::write(&staged, b"production recording sentinel").unwrap();
    let manifest = super::RecordingDeletionManifest {
      transcript_thread_id:None,
      feed_item_id: 999,
      paths: vec![(original.clone(), staged.clone())],
    };
    let manifest_path = production_dir.join("recording-delete-sentinel.json");
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let empty_qa_database = production_home.path().join("empty-qa.db");
    std::fs::write(&empty_qa_database, b"").unwrap();

    super::recover_staged_recording_deletions_for_home(production_home.path(), true).unwrap();

    assert_eq!(
      std::fs::read(&staged).unwrap(),
      b"production recording sentinel"
    );
    assert!(manifest_path.exists());
    assert!(empty_qa_database.exists());
    assert!(!original.exists());
  }

  #[test]
  fn native_and_http_recording_controls_share_capture_lifecycle() {
    use std::sync::atomic::Ordering;
    let native = crate::RecordingState::default();
    let http = actix_web::web::Data::new(native.clone());
    assert!(!native.capture_is_active());
    http.is_recording.store(true, Ordering::Relaxed);
    http.is_starting.store(true, Ordering::Relaxed);
    assert!(!native.capture_is_active(), "startup must not show a recording timer");
    *http.thread_id.lock().unwrap() = Some(42);
    http.is_starting.store(false, Ordering::Relaxed);
    assert!(native.capture_is_active());
    assert_eq!(*native.thread_id.lock().unwrap(), Some(42));
    let guard = super::begin_recording_finalization(&http);
    assert!(!native.capture_is_active());
    assert!(native.is_stopping.load(Ordering::Relaxed));
    drop(guard);
    assert!(!native.capture_is_active(), "completed stop must not restore the pill");
    assert!(!native.is_stopping.load(Ordering::Relaxed));
  }

  #[actix_web::test]
  async fn recording_status_does_not_claim_capture_during_startup() {
    let state = actix_web::web::Data::new(crate::RecordingState::default());
    let app = actix_web::test::init_service(
      actix_web::App::new().app_data(state.clone()).service(super::get_recording_status)
    ).await;
    state.is_recording.store(true, std::sync::atomic::Ordering::Relaxed);
    state.is_starting.store(true, std::sync::atomic::Ordering::Relaxed);
    let request = actix_web::test::TestRequest::get().uri("/api/knapsack/recording_status").to_request();
    let starting: serde_json::Value = actix_web::test::call_and_read_body_json(&app, request).await;
    assert_eq!(starting["isRecording"], false);
    assert_eq!(starting["isStarting"], true);

    state.is_starting.store(false, std::sync::atomic::Ordering::Relaxed);
    let request = actix_web::test::TestRequest::get().uri("/api/knapsack/recording_status").to_request();
    let ready: serde_json::Value = actix_web::test::call_and_read_body_json(&app, request).await;
    assert_eq!(ready["isRecording"], true);
    assert_eq!(ready["isStarting"], false);

    state.is_starting.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(super::begin_recording_finalization(&state));
    assert!(!state.is_starting.load(std::sync::atomic::Ordering::Relaxed));
    assert!(!state.is_recording.load(std::sync::atomic::Ordering::Relaxed));
  }

  use super::*;

  #[test]
  fn synthetic_qa_recording_safety_warns_once_and_finalizes_once() {
    let start = Instant::now();
    let mut lease = CaptureSafetyLease::new(start);
    let warn = start + CAPTURE_SAFETY_LIMIT - CAPTURE_SAFETY_GRACE;
    let stop = start + CAPTURE_SAFETY_LIMIT;
    assert_eq!(lease.next_check(), warn);
    assert_eq!(lease.tick(start + Duration::from_secs(3 * 60 * 60)), CaptureSafetyAction::Wait);
    assert!(!lease.continue_recording(start));
    assert_eq!(lease.tick(warn), CaptureSafetyAction::Warn);
    assert_eq!(lease.warning_remaining(warn), Some(CAPTURE_SAFETY_GRACE));
    assert_eq!(lease.next_check(), stop);
    assert_eq!(lease.tick(warn + Duration::from_secs(1)), CaptureSafetyAction::Wait);
    assert!(!lease.continue_recording(stop));
    assert_eq!(lease.tick(stop), CaptureSafetyAction::Stop);
    assert_eq!(lease.tick(stop + Duration::from_secs(1)), CaptureSafetyAction::Finished);
    assert!(!lease.continue_recording(stop + Duration::from_secs(1)));
  }

  #[test]
  fn synthetic_qa_recording_safety_explicit_continuation_extends_only_current_lease() {
    let start = Instant::now();
    let mut lease = CaptureSafetyLease::new(start);
    let warn = start + CAPTURE_SAFETY_LIMIT - CAPTURE_SAFETY_GRACE;
    let confirmed = warn + Duration::from_secs(10);
    assert_eq!(lease.tick(warn), CaptureSafetyAction::Warn);
    assert!(lease.continue_recording(confirmed));
    assert!(!lease.continue_recording(confirmed)); // no repeated extension
    assert_eq!(lease.tick(start + CAPTURE_SAFETY_LIMIT), CaptureSafetyAction::Wait);
    let next_warning = confirmed + CAPTURE_SAFETY_LIMIT - CAPTURE_SAFETY_GRACE;
    assert_eq!(lease.next_check(), next_warning);
    assert_eq!(lease.tick(next_warning), CaptureSafetyAction::Warn);
    assert_eq!(lease.tick(confirmed + CAPTURE_SAFETY_LIMIT), CaptureSafetyAction::Stop);
  }

  #[test]
  fn synthetic_qa_recording_safety_resumption_receives_full_warning_grace() {
    let start = Instant::now();
    let resumed = start + Duration::from_secs(14 * 60 * 60);
    let mut lease = CaptureSafetyLease::new(start);
    assert_eq!(lease.tick(resumed), CaptureSafetyAction::Warn);
    assert_eq!(lease.warning_remaining(resumed), Some(CAPTURE_SAFETY_GRACE));
    assert_eq!(lease.tick(resumed + CAPTURE_SAFETY_GRACE - Duration::from_secs(1)), CaptureSafetyAction::Wait);
    assert_eq!(lease.tick(resumed + CAPTURE_SAFETY_GRACE), CaptureSafetyAction::Stop);
  }

  #[test]
  fn synthetic_qa_recording_safety_expired_generation_cannot_stop_replacement() {
    let start = Instant::now();
    let mut lease = CaptureSafetyLease::new(start);
    let warn = start + CAPTURE_SAFETY_LIMIT - CAPTURE_SAFETY_GRACE;
    assert_eq!(lease.tick(warn), CaptureSafetyAction::Warn);
    assert_eq!(lease.tick(start + CAPTURE_SAFETY_LIMIT), CaptureSafetyAction::Stop);
    let state = RecordingState::default();
    let old = Arc::new(super::super::capture_lifecycle::CaptureGate::new());
    old.close();
    let replacement = Arc::new(super::super::capture_lifecycle::CaptureGate::new());
    *state.capture_gate.lock().unwrap() = Some(replacement.clone());
    *state.thread_id.lock().unwrap() = Some(42);
    state.is_recording.store(true, Ordering::Relaxed);
    assert_eq!(
      admit_recording_stop_for_capture(&state, 42, Some(&old)).err(),
      Some(StopAdmissionError::DifferentCapture),
    );
    assert!(replacement.enter().is_some());
    assert!(state.capture_is_active());
    assert_eq!(resolve_bound_stop_gate(&state, 42, Some(&old.capture_id())).err(), Some(StopAdmissionError::DifferentCapture));
    assert_eq!(resolve_bound_stop_gate(&state, 42, None).err(), Some(StopAdmissionError::DifferentCapture));
    let bound_gate = resolve_bound_stop_gate(&state, 42, Some(&replacement.capture_id())).unwrap();
    assert!(Arc::ptr_eq(&bound_gate, &replacement));
  }

  #[cfg(knapsack_synthetic_qa)]
  #[tokio::test]
  async fn native_capture_fixed_probe_is_safe_and_repeatable() {
    super::native_capture_probe().await.unwrap();
    super::native_capture_probe().await.unwrap();
  }

  #[test]
  fn native_stop_fallback_rejects_replacement_capture_even_for_same_meeting() {
    use crate::audio::capture_lifecycle::CaptureGate;
    let state = RecordingState::default();
    let stale = Arc::new(CaptureGate::new());
    let current = Arc::new(CaptureGate::new());
    *state.capture_gate.lock().unwrap() = Some(current.clone());
    *state.thread_id.lock().unwrap() = Some(10);
    state.is_recording.store(true, Ordering::Relaxed);
    assert_eq!(
      admit_recording_stop_for_capture(&state, 10, Some(&stale)).err(),
      Some(StopAdmissionError::DifferentCapture),
    );
    assert!(current.enter().is_some());
    assert!(state.is_recording.load(Ordering::Relaxed));
    let guard = admit_recording_stop_for_capture(&state, 10, Some(&current)).unwrap();
    assert!(current.enter().is_none());
    assert!(!state.is_recording.load(Ordering::Relaxed));
    drop(guard);
  }

  #[test]
  fn capture_stop_admission_preserves_startup_and_rejects_foreign_meeting() {
    use crate::audio::capture_lifecycle::CaptureGate;
    let state = RecordingState::default();
    let gate = Arc::new(CaptureGate::new());
    *state.capture_gate.lock().unwrap() = Some(gate.clone());
    *state.thread_id.lock().unwrap() = Some(10);
    state.is_recording.store(true, Ordering::Relaxed);
    state.is_starting.store(true, Ordering::Relaxed);
    assert_eq!(admit_recording_stop(&state, 10).err(), Some(StopAdmissionError::Starting));
    assert!(gate.enter().is_some());
    assert!(state.is_recording.load(Ordering::Relaxed));
    assert!(!state.is_stopping.load(Ordering::Relaxed));
    // This transition is performed only after both handles and journal commit.
    { let _lifecycle = RECORDING_LIFECYCLE_LOCK.lock().unwrap(); state.is_starting.store(false, Ordering::Relaxed); }
    assert_eq!(admit_recording_stop(&state, 11).err(), Some(StopAdmissionError::DifferentMeeting));
    assert!(gate.enter().is_some());
    let finalizing = admit_recording_stop(&state, 10).unwrap();
    assert!(gate.enter().is_none());
    assert!(state.is_stopping.load(Ordering::Relaxed));
    assert!(!state.is_recording.load(Ordering::Relaxed));
    assert_eq!(admit_recording_stop(&state, 10).err(), Some(StopAdmissionError::Inactive));
    drop(finalizing);
    assert!(!state.is_stopping.load(Ordering::Relaxed));
    *state.capture_gate.lock().unwrap() = Some(Arc::new(CaptureGate::new()));
    assert!(gate.enter().is_none());
  }

  #[test]
  fn capture_microphone_callback_rejects_post_stop_samples_and_keeps_identity() {
    use crate::audio::capture_lifecycle::{CaptureBuffer, CaptureGate};
    let old_gate = CaptureGate::new();
    let old_buffer = Arc::new(Mutex::new(CaptureBuffer::new("1_input_old".into())));
    let semaphore = Arc::new(Semaphore::new(1));
    let paused = Arc::new(AtomicBool::new(false));
    write_audio_data::<i16, i16>(&[100, 200], &old_buffer, &old_gate, 1, 48000, semaphore.clone(), &paused);
    old_gate.close();
    let new_gate = CaptureGate::new();
    let new_buffer = Arc::new(Mutex::new(CaptureBuffer::new("2_input_new".into())));
    write_audio_data::<i16, i16>(&[300], &old_buffer, &old_gate, 1, 48000, semaphore.clone(), &paused);
    write_audio_data::<i16, i16>(&[400], &new_buffer, &new_gate, 1, 48000, semaphore, &paused);
    let old_tail = old_buffer.lock().unwrap().finish().unwrap();
    assert_eq!(old_tail.samples.len(), 2);
    assert_eq!(old_tail.filename, "1_input_old_0.flac");
    assert!(old_buffer.lock().unwrap().finish().is_none());
    let new_tail = new_buffer.lock().unwrap().finish().unwrap();
    assert_eq!(new_tail.samples.len(), 1);
    assert_eq!(new_tail.filename, "2_input_new_0.flac");
  }

  use tempfile::TempDir;

  fn row_count(connection: &Connection, table: &str, id: i64) -> i64 {
    connection
      .query_row(
        &format!("SELECT COUNT(*) FROM {} WHERE id = ?1", table),
        params![id],
        |row| row.get(0),
      )
      .unwrap()
  }

  #[test]
  fn deleting_one_recording_keeps_unrelated_notes_and_transcripts() {
    let mut connection = Connection::open_in_memory().unwrap();
    connection
      .execute_batch(
        "CREATE TABLE feed_items (id INTEGER PRIMARY KEY, title TEXT, timestamp INTEGER, deleted INTEGER);\
         CREATE TABLE threads (id INTEGER PRIMARY KEY, feed_item_id INTEGER, thread_type TEXT, saved_transcript TEXT);\
         CREATE TABLE messages (id INTEGER PRIMARY KEY, thread_id INTEGER);\
         CREATE TABLE message_feedbacks (id INTEGER PRIMARY KEY, message_id INTEGER);\
         CREATE TABLE meeting_insights (id INTEGER PRIMARY KEY, thread_id INTEGER);\
         CREATE TABLE transcripts (id INTEGER PRIMARY KEY, thread_id INTEGER, filename TEXT);\
         CREATE TABLE automation_runs (id INTEGER PRIMARY KEY, thread_id INTEGER, feed_item_id INTEGER);\
         INSERT INTO feed_items VALUES (1, 'Delete me', 1, 0), (2, 'Keep me', 2, 0);\
         INSERT INTO threads VALUES (10, 1, 'MEETING NOTES', '/tmp/shared.txt'), (11, 1, 'CHAT', NULL), (20, 2, 'MEETING NOTES', '/tmp/shared.txt');\
         INSERT INTO messages VALUES (100, 10), (101, 11), (200, 20);\
         INSERT INTO message_feedbacks VALUES (1000, 100), (2000, 200);\
         INSERT INTO meeting_insights VALUES (10000, 10), (20000, 20);\
         INSERT INTO transcripts VALUES (100000, 10, 'shared.txt'), (200000, 20, 'shared.txt');\
         INSERT INTO automation_runs VALUES (1000000, 10, 1), (2000000, 20, 2);",
      )
      .unwrap();

    let temp_home = TempDir::new().unwrap();
    std::fs::create_dir_all(temp_home.path().join(".knapsack")).unwrap();
    let owner = temp_home.path().join("snapshots/owner");
    let snapshot = write_snapshot_fixture(&owner, 10);
    let neighbor = write_snapshot_fixture(&owner, 20);
    let other_owner = write_snapshot_fixture(&temp_home.path().join("snapshots/other"), 10);
    let deleted = delete_recording_rows(&mut connection, 1, |deleted| {
      let files = crate::meeting_snapshots::deletion_paths_for_owner(&owner, &deleted.thread_ids)
        .map_err(Error::KSError)?;
      stage_recording_paths(temp_home.path(), 1, None, files)
    }).unwrap();
    assert!(!snapshot.exists());
    assert!(neighbor.is_file());
    assert!(other_owner.is_file());

    assert_eq!(deleted.thread_ids, vec![10, 11]);
    assert!(deleted.transcript_filenames.is_empty());
    assert!(deleted.saved_transcript_paths.is_empty());
    let audio_dir = temp_home.path().join(".knapsack/audio");
    std::fs::create_dir_all(&audio_dir).unwrap();
    std::fs::write(audio_dir.join("10_input_0.flac"), b"audio").unwrap();
    std::fs::write(audio_dir.join("20_input_0.flac"), b"other audio").unwrap();
    let candidates = recording_file_candidates(temp_home.path(), &deleted).unwrap();
    assert!(candidates.contains(&temp_home.path().join(".knapsack/notes/10")));
    assert!(candidates.contains(&temp_home.path().join(".knapsack/notes/11")));
    assert!(!candidates.contains(&temp_home.path().join(".knapsack/transcripts/shared.txt")));
    assert!(!candidates.contains(&temp_home.path().join(".knapsack/notes/shared.txt")));
    assert!(!candidates.contains(&PathBuf::from("/tmp/shared.txt")));
    assert!(candidates.contains(&audio_dir.join("10_input_0.flac")));
    assert!(!candidates.contains(&audio_dir.join("20_input_0.flac")));
    for (table, id) in [
      ("feed_items", 1),
      ("threads", 10),
      ("threads", 11),
      ("messages", 100),
      ("messages", 101),
      ("message_feedbacks", 1000),
      ("meeting_insights", 10000),
      ("transcripts", 100000),
    ] {
      assert_eq!(
        row_count(&connection, table, id),
        0,
        "{} {} should be deleted",
        table,
        id
      );
    }
    for (table, id) in [
      ("feed_items", 2),
      ("threads", 20),
      ("messages", 200),
      ("message_feedbacks", 2000),
      ("meeting_insights", 20000),
      ("transcripts", 200000),
      ("automation_runs", 2000000),
    ] {
      assert_eq!(
        row_count(&connection, table, id),
        1,
        "{} {} should remain",
        table,
        id
      );
    }
    let detached: (Option<i64>, Option<i64>) = connection
      .query_row(
        "SELECT thread_id, feed_item_id FROM automation_runs WHERE id = 1000000",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
      )
      .unwrap();
    assert_eq!(detached, (None, None));
  }

  #[test]
  fn file_cleanup_failure_keeps_recording_retryable() {
    let mut connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(
      "CREATE TABLE feed_items (id INTEGER PRIMARY KEY, deleted INTEGER);\
       CREATE TABLE threads (id INTEGER PRIMARY KEY, feed_item_id INTEGER, thread_type TEXT, saved_transcript TEXT);\
       CREATE TABLE messages (id INTEGER PRIMARY KEY, thread_id INTEGER);\
       CREATE TABLE message_feedbacks (id INTEGER PRIMARY KEY, message_id INTEGER);\
       CREATE TABLE meeting_insights (id INTEGER PRIMARY KEY, thread_id INTEGER);\
       CREATE TABLE transcripts (id INTEGER PRIMARY KEY, thread_id INTEGER, filename TEXT);\
       CREATE TABLE automation_runs (id INTEGER PRIMARY KEY, thread_id INTEGER, feed_item_id INTEGER);\
       INSERT INTO feed_items VALUES (1, 0);\
       INSERT INTO threads VALUES (10, 1, 'MEETING NOTES', NULL);\
       INSERT INTO transcripts VALUES (100, 10, 'recording.txt');",
    ).unwrap();

    let result = delete_recording_rows(&mut connection, 1, |_| {
      Err(Error::KSError("locked note file".to_string()))
    });

    assert!(result.is_err());
    assert_eq!(row_count(&connection, "feed_items", 1), 1);
    assert_eq!(row_count(&connection, "threads", 10), 1);
    assert_eq!(row_count(&connection, "transcripts", 100), 1);
  }

  fn write_snapshot_fixture(owner: &Path, thread_id: u64) -> PathBuf {
    let meeting = owner.join(thread_id.to_string());
    std::fs::create_dir_all(&meeting).unwrap();
    let file = meeting.join(format!("100_{}.png", uuid::Uuid::new_v4()));
    std::fs::write(&file, b"snapshot fixture").unwrap();
    file
  }

  #[test]
  fn database_failure_restores_staged_recording_files() {
    let mut connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(
      "CREATE TABLE feed_items (id INTEGER PRIMARY KEY, deleted INTEGER);\
       CREATE TABLE threads (id INTEGER PRIMARY KEY, feed_item_id INTEGER, thread_type TEXT, saved_transcript TEXT);\
       CREATE TABLE transcripts (id INTEGER PRIMARY KEY, thread_id INTEGER, filename TEXT);\
       INSERT INTO feed_items VALUES (1, 0);\
       INSERT INTO threads VALUES (10, 1, 'MEETING NOTES', NULL);\
       INSERT INTO transcripts VALUES (100, 10, 'recording.txt');",
    ).unwrap();
    let temp_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(temp_dir.path().join(".knapsack")).unwrap();
    let owner = temp_dir.path().join("snapshots/owner");
    let snapshot = write_snapshot_fixture(&owner, 10);
    let other_meeting = write_snapshot_fixture(&owner, 20);
    let original = temp_dir.path().join("recording.txt");
    std::fs::write(&original, b"notes").unwrap();

    let result = delete_recording_rows(&mut connection, 1, |deleted| {
      let mut files = crate::meeting_snapshots::deletion_paths_for_owner(&owner, &deleted.thread_ids)
        .map_err(Error::KSError)?;
      files.push(original.clone());
      let staged = stage_recording_paths(temp_dir.path(), 1, None, files)?;
      assert!(!snapshot.exists());
      assert!(other_meeting.is_file());
      Ok(staged)
    });

    assert!(
      result.is_err(),
      "missing dependent tables should fail the SQL deletion"
    );
    assert_eq!(std::fs::read(&original).unwrap(), b"notes");
    assert_eq!(std::fs::read(&snapshot).unwrap(), b"snapshot fixture");
    assert!(other_meeting.is_file());
    assert_eq!(std::fs::read_dir(temp_dir.path().join(".knapsack")).unwrap().count(), 0);
    assert_eq!(row_count(&connection, "feed_items", 1), 1);
  }

  #[test]
  fn audio_enumeration_errors_abort_recording_deletion() {
    let temp_home = TempDir::new().unwrap();
    let knapsack_dir = temp_home.path().join(".knapsack");
    std::fs::create_dir_all(&knapsack_dir).unwrap();
    std::fs::write(knapsack_dir.join("audio"), b"not a directory").unwrap();
    let deleted = DeletedRecordingData {
      thread_ids: vec![10],
      transcript_filenames: Vec::new(),
      saved_transcript_paths: Vec::new(),
      file_cleanup_warnings: Vec::new(),
    };

    let result = recording_file_candidates(temp_home.path(), &deleted);
    assert!(result.is_err());
  }


  #[test]
  fn test_stale_transcript_files_cleaned_up() {
    let dir = TempDir::new().unwrap();
    let transcripts_dir = dir.path().join("transcripts");
    std::fs::create_dir_all(&transcripts_dir).unwrap();

    let thread_id = 12345u64;
    let input_filename = format!("{}_input", thread_id);
    let output_filename = format!("{}_output", thread_id);

    // Create stale files that would exist from a prior recording
    let stale_input = transcripts_dir.join(format!("{}.txt", input_filename));
    let stale_output = transcripts_dir.join(format!("{}.txt", output_filename));
    std::fs::write(&stale_input, "old input transcript data").unwrap();
    std::fs::write(&stale_output, "old output transcript data").unwrap();

    assert!(stale_input.exists());
    assert!(stale_output.exists());

    // Simulate the cleanup logic from start_recording
    let _ = std::fs::remove_file(&stale_input);
    let _ = std::fs::remove_file(&stale_output);

    assert!(
      !stale_input.exists(),
      "Stale input transcript should be removed"
    );
    assert!(
      !stale_output.exists(),
      "Stale output transcript should be removed"
    );
  }

  #[test]
  fn test_stale_file_cleanup_no_panic_when_missing() {
    // Cleaning up non-existent files should not panic
    let dir = TempDir::new().unwrap();
    let nonexistent = dir.path().join("does_not_exist.txt");

    let result = std::fs::remove_file(&nonexistent);
    // Should be an error (file not found) but we ignore it with let _ =
    assert!(result.is_err());
  }

  #[test]
  fn test_generate_filename_with_valid_timestamp() {
    let result = generate_filename("Team Standup, Mon Feb 10, 2025".to_string(), 1707580800000);
    assert!(result.ends_with(".txt"));
    assert!(result.contains("Team_Standup"));
  }

  #[test]
  fn test_generate_filename_without_date_suffix() {
    let result = generate_filename("Simple Meeting Name".to_string(), 1707580800000);
    assert!(result.ends_with(".txt"));
    assert!(result.contains("Simple_Meeting_Name"));
  }

  #[test]
  fn test_generate_filename_invalid_timestamp() {
    // Should fall back to current date
    let result = generate_filename("Test Meeting".to_string(), -1);
    assert!(result.ends_with(".txt"));
    assert!(result.contains("Test_Meeting"));
  }
}
