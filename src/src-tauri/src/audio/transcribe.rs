use crate::diagnostics::{self, Kind, Outcome, Phase, Span, Trace};
use crate::error::Error;
use crate::llm::types::{LLMError, Message as LlmMessage, MessageSender};
use crate::utils::log::knap_log_error;
use regex::Regex;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

/// A resolved speech-to-text provider: Knapsack proxy or a user-supplied key.
struct SttProvider {
  name: &'static str,
  api_key: String,
  base_url: &'static str,
  model: &'static str,
}

const LOCAL_ONLY_TRANSCRIPTION_ERROR: &str = crate::local_speech::SETUP_MESSAGE;

fn push_unique_provider(
  providers: &mut Vec<SttProvider>,
  name: &'static str,
  api_key: String,
  base_url: &'static str,
  model: &'static str,
) {
  if providers.iter().any(|provider| provider.name == name) {
    return;
  }
  providers.push(SttProvider {
    name,
    api_key,
    base_url,
    model,
  });
}

/// Resolve the ordered list of available speech-to-text providers.
/// Respects the user's active provider when it supports STT, then appends any
/// other configured STT providers as fallback candidates.
fn resolve_stt_providers() -> Result<Vec<SttProvider>, LLMError> {
  if crate::privacy_mode::is_local_only() {
    return Err(LLMError::ChatCompletionFailed(LOCAL_ONLY_TRANSCRIPTION_ERROR.into()));
  }
  let active = std::env::var("KNAPSACK_ACTIVE_PROVIDER").unwrap_or_default();
  let openai_key = std::env::var("OPENAI_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let groq_key = std::env::var("GROQ_API_KEY")
    .ok()
    .filter(|k| !k.trim().is_empty());
  let email = std::env::var("KNAPSACK_USER_EMAIL").ok()
    .filter(|email| !email.trim().is_empty());
  select_stt_providers(&active, openai_key, groq_key, email)
}

fn select_stt_providers(active: &str, openai_key: Option<String>, groq_key: Option<String>, email: Option<String>) -> Result<Vec<SttProvider>, LLMError> {
  if let Some(email) = email {
    // Do not bypass backend organization restrictions or billing with a fallback
    // to a direct vendor key when the connected Knapsack route rejects a request.
    return Ok(vec![SttProvider { name: "knapsack", api_key: email,
      base_url: option_env!("VITE_KN_API_SERVER").unwrap_or("https://api.knapsack.ai"),
      model: "whisper-large-v3-turbo" }]);
  }
  configured_stt_providers(active, openai_key, groq_key)
}

fn configured_stt_providers(active: &str, openai_key: Option<String>, groq_key: Option<String>) -> Result<Vec<SttProvider>, LLMError> {
  let mut providers = Vec::new();

  // If the user's active provider supports STT, prefer it.
  match active {
    "openai" if openai_key.is_some() => {
      push_unique_provider(
        &mut providers,
        "openai",
        openai_key.clone().unwrap(),
        "https://api.openai.com/v1/audio/transcriptions",
        "whisper-1",
      );
    }
    "groq" if groq_key.is_some() => {
      push_unique_provider(
        &mut providers,
        "groq",
        groq_key.clone().unwrap(),
        "https://api.groq.com/openai/v1/audio/transcriptions",
        "whisper-large-v3-turbo",
      );
    }
    // Other chat providers need a connected Knapsack account or a speech key.
    _ => {}
  }

  // Fallback order: prefer Groq (free, fast Whisper API) over OpenAI (paid,
  // tighter rate limits).
  if let Some(key) = groq_key {
    push_unique_provider(
      &mut providers,
      "groq",
      key,
      "https://api.groq.com/openai/v1/audio/transcriptions",
      "whisper-large-v3-turbo",
    );
  }
  if let Some(key) = openai_key {
    push_unique_provider(
      &mut providers,
      "openai",
      key,
      "https://api.openai.com/v1/audio/transcriptions",
      "whisper-1",
    );
  }

  if !providers.is_empty() {
    return Ok(providers);
  }

  Err(LLMError::ChatCompletionFailed(
    "Sign in to Knapsack to enable transcription, or add a Groq or OpenAI API key in Settings → AI Provider."
      .into(),
  ))
}

lazy_static! {
  static ref TRANSCRIPTION_ERRORS: std::sync::Mutex<std::collections::HashMap<String, String>> = std::sync::Mutex::new(std::collections::HashMap::new());
}
pub fn clear_transcription_error(filename: &str) {
  TRANSCRIPTION_ERRORS.lock().unwrap().remove(filename);
}

fn record_transcription_result(filename: &str, result: &Result<(), Error>) {
  let mut errors = TRANSCRIPTION_ERRORS.lock().unwrap();
  match result {
    Ok(()) => { errors.remove(filename); }
    Err(error) => {
      let message = match error {
        Error::LLMError(LLMError::ChatCompletionFailed(message)) => message.clone(),
        other => other.to_string(),
      };
      errors.insert(filename.to_string(), message);
    }
  }
}
pub fn transcription_error(filename: &str) -> Option<String> {
  TRANSCRIPTION_ERRORS.lock().unwrap().get(filename).cloned().or_else(transcription_readiness_error)
}
pub fn transcription_readiness_error() -> Option<String> {
  if crate::privacy_mode::is_local_only() {
    return if crate::local_speech::ready() { None } else { Some(LOCAL_ONLY_TRANSCRIPTION_ERROR.into()) };
  }
  resolve_stt_providers().err().map(|e| match e {
    LLMError::ChatCompletionFailed(message) => message,
    other => other.to_string(),
  })
}

#[derive(Deserialize, Debug)]
struct TranscriptSegment {
  start: f32,
  end: f32,
  text: String,
}

#[derive(Deserialize, Debug)]
struct TranscriptionResponse {
  text: String,
  segments: Vec<TranscriptSegment>,
}

/// Send audio to an OpenAI-compatible Whisper transcription endpoint.
/// Retries up to 3 times on 429 (rate-limit) errors with exponential backoff.
async fn speech_to_text(
  provider: &SttProvider,
  audio_file: &PathBuf,
  language: Option<&str>,
  temperature: Option<f32>,
) -> Result<String, Error> {
  if !audio_file.exists() {
    return Err(LLMError::ChatCompletionFailed("Audio file does not exist".to_string()).into());
  }

  if provider.name == "knapsack" && fs::metadata(audio_file)?.len() > 25 * 1024 * 1024 {
    return Err(LLMError::ChatCompletionFailed("Audio chunk exceeds the 25 MB transcription limit. Your recording is preserved.".into()).into());
  }
  let preparation = Span::current(Phase::Preparation);
  let file_result = tokio::fs::read(&audio_file).await;
  diagnostics::finish_result(preparation, &file_result);
  let file_bytes = file_result.map_err(|_| LLMError::ChatCompletionFailed("Failed to read audio file".to_string()))?;

  let file_name = audio_file
    .file_name()
    .and_then(|n| n.to_str())
    .unwrap_or("audio.flac")
    .to_string();

  let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
    .timeout(Duration::from_secs(120))
    .build()
    .map_err(|e| LLMError::ChatCompletionFailed(e.to_string()))?;

  let mut bearer = if provider.name == "knapsack" {
    crate::llm::use_cases::complete::resolve_knapsack_bearer_token(&provider.api_key).await?
  } else { provider.api_key.clone() };
  let mut refreshed = false;
  let max_retries = 3u32;
  let mut last_status = None;
  let mut last_error_message: Option<String> = None;

  for attempt in 0..=max_retries {
    let file_part = Part::bytes(file_bytes.clone())
      .file_name(file_name.clone())
      .mime_str("audio/flac")?;

    let mut form = Form::new()
      .part("file", file_part)
      .text("model", provider.model.to_string())
      .text("response_format", "verbose_json");

    if let Some(lang) = language {
      form = form.text("language", lang.to_string());
    }
    if let Some(temp) = temperature {
      form = form.text("temperature", temp.to_string());
    }

    // Privacy can be enabled during an in-flight recording or retry delay.
    if crate::privacy_mode::is_local_only() {
      return Err(LLMError::ChatCompletionFailed(LOCAL_ONLY_TRANSCRIPTION_ERROR.into()).into());
    }
    if provider.name == "knapsack" && std::env::var("KNAPSACK_USER_EMAIL").unwrap_or_default() != provider.api_key {
      return Err(LLMError::ChatCompletionFailed("Account changed. Your audio is preserved.".into()).into());
    }
    crate::privacy_mode::enforce_route(provider.name, provider.model, provider.base_url, &provider.api_key)
      .map_err(|message| LLMError::ChatCompletionFailed(message))?;
    let request = if provider.name == "knapsack" {
      client.post(format!("{}/audio/transcriptions", provider.base_url.trim_end_matches('/')))
        .header("Content-Type", "audio/flac")
        .body(file_bytes.clone())
    } else {
      client.post(provider.base_url).multipart(form)
    };
    // Admission is serialized with journal deletion after asynchronous file/auth
    // preparation. Requests admitted earlier are already in flight; deletion
    // cannot retroactively unsend them, but no later retry is admitted.
    if let Some(audio)=audio_file.file_name().and_then(|s|s.to_str()) { super::recovery::check_owner(audio)?; }
    let request_span = Span::current(Phase::Request);
    let request_result = request
      .bearer_auth(&bearer)
      .send()
      .await;
    diagnostics::finish_request(request_span, &request_result);
    let response = match request_result {
      Ok(response) => response,
      Err(e) => {
        let error_message = e.to_string();
        if (e.is_timeout() || e.is_connect()) && attempt < max_retries {
          let backoff = Duration::from_secs(2u64.pow(attempt + 1));
          log::warn!(
            "[transcribe] {} request error, retrying in {:?} (attempt {}/{}): {}",
            provider.name,
            backoff,
            attempt + 1,
            max_retries,
            error_message
          );
          let wait = Span::current(Phase::RetryWait);
      tokio::time::sleep(backoff).await;
      if let Some(wait) = wait { wait.finish(Outcome::Completed, None); }
          last_error_message = Some(error_message);
          continue;
        }
        return Err(LLMError::ChatCompletionFailed(error_message).into());
      }
    };

    let status = response.status();
    if provider.name == "knapsack" && status == reqwest::StatusCode::UNAUTHORIZED && !refreshed {
      refreshed = true;
      let auth = Span::current(Phase::Auth);
      let refreshed_token = crate::clawd::browser::refresh_knapsack_access_token(None).await;
      if let Some(auth) = auth { auth.finish(if refreshed_token.is_some() { Outcome::Completed } else { Outcome::Failed }, None); }
      bearer = refreshed_token.ok_or_else(|| LLMError::ChatCompletionFailed("Sign in to Knapsack again to resume transcription. Your audio is preserved.".into()))?;
      continue;
    }

    if status.is_success() {
      let transcription: TranscriptionResponse = response
        .json()
        .await
        .map_err(|e| LLMError::ChatCompletionFailed(e.to_string()))?;

      let joined_segments = transcription
        .segments
        .iter()
        .map(|segment| {
          format!(
            "[{:.2} - {:.2}]: {}",
            segment.start, segment.end, segment.text
          )
        })
        .collect::<Vec<String>>()
        .join("\n");
      return Ok(joined_segments);
    }

    last_status = Some(status);

    // Retry on 429 (rate limit) with exponential backoff
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < max_retries {
      let backoff = Duration::from_secs(2u64.pow(attempt + 1)); // 2s, 4s, 8s
      log::warn!(
        "[transcribe] {} returned 429, retrying in {:?} (attempt {}/{})",
        provider.name,
        backoff,
        attempt + 1,
        max_retries
      );
      let wait = Span::current(Phase::RetryWait);
      tokio::time::sleep(backoff).await;
      if let Some(wait) = wait { wait.finish(Outcome::Completed, None); }
      continue;
    }

    if (status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT)
      && attempt < max_retries
    {
      let backoff = Duration::from_secs(2u64.pow(attempt + 1));
      log::warn!(
        "[transcribe] {} returned {}, retrying in {:?} (attempt {}/{})",
        provider.name,
        status,
        backoff,
        attempt + 1,
        max_retries
      );
      let wait = Span::current(Phase::RetryWait);
      tokio::time::sleep(backoff).await;
      if let Some(wait) = wait { wait.finish(Outcome::Completed, None); }
      continue;
    }

    last_error_message = Some(if provider.name == "knapsack" {
      match status.as_u16() {
        401 => "Sign in to Knapsack again to resume transcription".into(),
        402 => "Add Knapsack credits to resume transcription".into(),
        403 => "Knapsack denied transcription access. Check account permissions or contact support. Your audio is preserved.".into(),
        404 | 503 => "Knapsack transcription is not available yet. Please contact support".into(),
        413 => "Audio chunk exceeds the transcription upload limit".into(),
        _ => status.to_string(),
      }
    } else { status.to_string() });

    break;
  }

  if last_status == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) {
    return Err(
      LLMError::TooManyRequests(format!("{} transcription rate-limited", provider.name)).into(),
    );
  }

  Err(
    LLMError::ChatCompletionFailed(format!(
      "{} transcription failed with status: {}",
      provider.name,
      last_error_message.unwrap_or_else(|| {
        last_status
          .map(|s| s.to_string())
          .unwrap_or_else(|| "unknown".to_string())
      })
    ))
    .into(),
  )
}

pub async fn transcribe_audio(audio_file: &PathBuf, filename: String) -> Result<(), Error> {
  if let Some(audio) = audio_file.file_name().and_then(|s| s.to_str()) { super::recovery::check_owner(audio)?; }
  if crate::privacy_mode::is_local_only() {
    let local = Span::current(Phase::LocalInference);
    let result = crate::local_speech::transcribe_meeting(audio_file.clone()).await;
    diagnostics::finish_result(local, &result);
    let text = result.map_err(|message| LLMError::ChatCompletionFailed(message))?;
    return persist_chunk_transcript(audio_file, &filename, &text);
  }
  let providers = resolve_stt_providers()?;
  log::info!(
    "[transcribe] STT provider order: {}",
    providers
      .iter()
      .map(|provider| provider.name)
      .collect::<Vec<_>>()
      .join(" -> ")
  );
  let mut last_error: Option<Error> = None;

  for provider in providers.iter() {
    log::info!("[transcribe] Using {} for speech-to-text", provider.name);
    let span = Span::current(Phase::Provider);
    let result = speech_to_text(provider, audio_file, None, Some(0.0)).await;
    diagnostics::finish_result(span, &result);
    match result {
      Ok(transcription) => {
        return persist_chunk_transcript(audio_file, &filename, &transcription);
      }
      Err(e) => {
        let err_str = e.to_string();
        log::warn!("[transcribe] {} failed: {}", provider.name, err_str);
        last_error = Some(e);
        if provider.name != providers.last().map(|p| p.name).unwrap_or(provider.name) {
          log::warn!(
            "[transcribe] Falling back from {} to next configured STT provider",
            provider.name
          );
        }
      }
    }
  }

  if let Some(error) = last_error {
    knap_log_error(
      format!(
        "Error transcribing audio after trying all configured STT providers: {}",
        error
      ),
      None,
      None,
    );
    return Err(error);
  }

  Err(
    LLMError::ChatCompletionFailed(
      "Speech-to-text failed before any provider attempt completed".to_string(),
    )
    .into(),
  )
}

fn persist_chunk_transcript(audio: &Path, filename: &str, text: &str) -> Result<(), Error> {
  if let Some(audio) = audio.file_name().and_then(|s|s.to_str()) {
    super::recovery::check_owner(audio)?;
    if super::recovery::persist(audio,text)? { return Ok(()) }
  }
  let dir = dirs::home_dir().ok_or_else(|| Error::KSError("No home directory".into()))?.join(".knapsack/transcripts");
  fs::create_dir_all(&dir)?;
  let mut file = OpenOptions::new().create(true).append(true).open(dir.join(filename))?;
  file.write_all(text.as_bytes())?;
  file.write_all(b"\n ---END-CHUNK---\n")?;
  Ok(())
}

/// Bound queue admission as well as the network work. Audio must be saved before
/// calling this helper, so a saturated provider never loses captured samples.
pub async fn finalize_live_chunk(audio_filename: String, transcript_filename: String, semaphore: &tokio::sync::Semaphore) {
  if let Err(error)=super::recovery::register(&audio_filename) {
    record_transcription_result(&transcript_filename,&Err(error));return;
  }
  // Local recognition can take longer than the live capture cadence. Keep
  // queued chunks in the completion barrier instead of abandoning them.
  if crate::privacy_mode::is_local_only() {
    if let Ok(_permit) = semaphore.acquire().await {
      finalize_chunk(audio_filename, transcript_filename).await;
    }
    return;
  }
  match tokio::time::timeout(Duration::from_secs(5), semaphore.acquire()).await {
    Ok(Ok(_permit)) => finalize_chunk(audio_filename, transcript_filename).await,
    _ => {
      TRANSCRIPTION_ERRORS.lock().unwrap().insert(transcript_filename,
        "Transcription is behind; audio is saved locally. Check your transcription provider.".into());
    }
  }
}

pub async fn finalize_chunk(audio_filename: String, transcript_filename: String) {
  diagnostics::TRACE.scope(Trace::new(Kind::Transcription, None), finalize_chunk_inner(audio_filename, transcript_filename)).await;
}

// The provider client permits a 120-second upload/transcription. The former
// 20-second outer deadline cancelled healthy requests before that client could
// finish or refresh authentication. Keep a finite total budget, including auth
// and retries, and preserve the saved chunk on exhaustion.
const CLOUD_TRANSCRIPTION_DEADLINE: Duration = Duration::from_secs(150);
async fn complete_cloud_transcription<F>(work: F) -> Result<(), Error>
where F: std::future::Future<Output = Result<(), Error>> {
  tokio::time::timeout(CLOUD_TRANSCRIPTION_DEADLINE, work).await
    .unwrap_or_else(|_| Err(LLMError::ChatCompletionFailed("Transcription timed out; audio is saved locally. Check your connection or transcription provider.".into()).into()))
}

async fn finalize_chunk_inner(audio_filename: String, transcript_filename: String) {
  let worker = transcription_worker(&audio_filename);
  let _serial = worker.lock().await;
  if let Err(error)=super::recovery::register(&audio_filename) {record_transcription_result(&transcript_filename,&Err(error));return;}
  let total = Span::current(Phase::Total);
  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let knapsack_data_dir = home_dir.join(".knapsack");
  let flac_path = knapsack_data_dir.join("audio");
  let audio_path = flac_path.join(&audio_filename);
  // A blocking local recognizer cannot be cancelled by dropping its future.
  // Await it so Stop's completion barrier includes the persisted transcript.
  let cached=super::recovery::cached(&audio_filename);
  let result = if let Ok(Some(text))=cached {
    persist_chunk_transcript(&audio_path,&transcript_filename,&text)
  } else if crate::privacy_mode::is_local_only() {
    transcribe_audio(&audio_path, transcript_filename.clone()).await
  } else {
    complete_cloud_transcription(transcribe_audio(&audio_path, transcript_filename.clone())).await
  };
  // Only clear a previous failure once this stream has transcribed and saved
  // a chunk successfully. Microphone activity alone is not recovery evidence.
  if let Some(span) = total {
    let outcome = match &result {
      Ok(_) => Outcome::Completed,
      Err(Error::LLMError(LLMError::ChatCompletionFailed(message))) if message.starts_with("Transcription timed out;") => Outcome::Timeout,
      Err(_) => Outcome::Failed,
    };
    span.finish(outcome, None);
  }
  record_transcription_result(&transcript_filename, &result);
  match result {
    Ok(_) => {
      if let Err(e) = fs::remove_file(&audio_path) {
        log::error!("Failed to delete audio file after transcription: {:?}", e);
      } else {
        log::info!("Successfully deleted audio file: {:?}", audio_path);
      }
    }
    Err(e) => {
      log::error!("Failed to transcribe audio: {:?}", e);
    }
  }
}

lazy_static! {
  static ref RECOVERY_WORKERS: std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>> = std::sync::Mutex::new(std::collections::HashMap::new());
  static ref PENDING_TRANSCRIPTION_NOTIFY: Notify = Notify::new();
}
fn transcription_worker(audio: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
  let mut workers = RECOVERY_WORKERS.lock().unwrap();
  workers.retain(|_, worker| worker.strong_count() > 0);
  if let Some(worker) = workers.get(audio).and_then(|worker| worker.upgrade()) { return worker; }
  let worker = std::sync::Arc::new(tokio::sync::Mutex::new(()));
  workers.insert(audio.to_string(), std::sync::Arc::downgrade(&worker));
  worker
}
static PENDING_TRANSCRIPTION_JOBS: AtomicUsize = AtomicUsize::new(0);

/// Registers a detached chunk transcription before its worker thread starts.
/// Stop-recording uses this as a real completion barrier before reading and
/// merging transcript files.
pub(crate) struct TranscriptionJobGuard;

impl Drop for TranscriptionJobGuard {
  fn drop(&mut self) {
    PENDING_TRANSCRIPTION_JOBS.fetch_sub(1, Ordering::AcqRel);
    PENDING_TRANSCRIPTION_NOTIFY.notify_waiters();
  }
}

pub(crate) fn begin_transcription_job() -> TranscriptionJobGuard {
  PENDING_TRANSCRIPTION_JOBS.fetch_add(1, Ordering::AcqRel);
  TranscriptionJobGuard
}

pub(crate) async fn wait_for_transcription_jobs(max_wait: Duration) -> bool {
  let deadline = tokio::time::Instant::now() + max_wait;
  loop {
    // `Notify::notified()` is not registered until it is first polled. Enable
    // the pinned future before reading the count so a worker cannot finish in
    // the gap and leave Stop waiting until the deadline on a lost wakeup.
    let notified = PENDING_TRANSCRIPTION_NOTIFY.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if PENDING_TRANSCRIPTION_JOBS.load(Ordering::Acquire) == 0 {
      return true;
    }
    if tokio::time::timeout_at(deadline, &mut notified)
      .await
      .is_err()
    {
      return PENDING_TRANSCRIPTION_JOBS.load(Ordering::Acquire) == 0;
    }
  }
}

/// Read the accumulated transcript so far and ask the LLM for a brief,
/// actionable meeting insight (something interesting the user should know,
/// a question they should ask, or an action they should take).
pub async fn generate_meeting_insight(
  input_filename: &str,
  output_filename: &str,
) -> Result<String, Error> {
  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let transcripts_dir = home_dir.join(".knapsack/transcripts");

  let input_content = read_file_content(&transcripts_dir.join(format!("{}.txt", input_filename)))?;
  let output_content =
    read_file_content(&transcripts_dir.join(format!("{}.txt", output_filename)))?;

  let transcript_so_far = merge_transcripts(&input_content, &output_content);

  if transcript_so_far.trim().is_empty() {
    return Ok("Meeting is still getting started...".to_string());
  }

  let messages = vec![
    LlmMessage {
      sender: MessageSender::System,
      content: "You are a real-time meeting assistant observing a live meeting transcript. \
        Based on the transcript so far, provide ONE brief, actionable insight — something \
        interesting the user should know, a question they could ask, or an action they should \
        take. Be specific, concise (1-2 sentences), and directly relevant to the conversation. \
        Do not summarize the meeting. Do not start with 'Based on the transcript'."
        .to_string(),
    },
    LlmMessage {
      sender: MessageSender::User,
      content: format!(
        "Here is the meeting transcript so far:\n\n{}",
        transcript_so_far
      ),
    },
  ];

  use crate::llm::use_cases::complete::multi_provider_completion;
  match multi_provider_completion(messages).await {
    Ok(insight) => Ok(insight),
    Err(e) => {
      log::warn!("[heartbeat] LLM insight generation failed: {:?}", e);
      Err(Error::from(e))
    }
  }
}

/// Return the transcript accumulated by the periodic recording workers without
/// finalizing or moving any files. Meeting chat uses this while recording.
pub fn read_live_transcript(input_filename: &str, output_filename: &str) -> Result<String, Error> {
  let home_dir = dirs::home_dir().expect("Couldn't get home_dir for platform.");
  let transcripts_dir = home_dir.join(".knapsack/transcripts");
  let input_content = read_file_content(&transcripts_dir.join(format!("{}.txt", input_filename)))?;
  let output_content =
    read_file_content(&transcripts_dir.join(format!("{}.txt", output_filename)))?;
  Ok(merge_transcripts(&input_content, &output_content))
}

pub fn unify_transcript(
  input_filename: &str,
  output_filename: &str,
  transcript_filename: &str,
) -> Result<(), Error> {
  let input_path = Path::new(input_filename);
  if super::recovery::finish(input_path,Path::new(transcript_filename))? { return Ok(()) }
  let output_path = Path::new(output_filename);
  let transcript_path = Path::new(transcript_filename);

  let input_content = read_file_content(input_path)?;
  let output_content = read_file_content(output_path)?;

  let new_content = merge_transcripts(&input_content, &output_content);
  let previous_content = read_file_content(transcript_path)?;
  let merged_content = if previous_content.trim().is_empty() {
    new_content
  } else if new_content.trim().is_empty() {
    previous_content
  } else {
    format!("{}\n{}", previous_content.trim_end(), new_content)
  };

  write_merged_content(transcript_path, &merged_content)?;

  Ok(())
}

fn read_file_content(path: &Path) -> Result<String, Error> {
  match File::open(path) {
    Ok(file) => {
      let reader = BufReader::new(file);
      let content: String = reader.lines().collect::<Result<Vec<_>, _>>()?.join("\n");
      Ok(content)
    }
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
    Err(e) => Err(e.into()),
  }
}

pub(super) fn merge_transcripts(input: &str, output: &str) -> String {
  let re = Regex::new(r"\[(\d+\.\d+)\s*-\s*(\d+\.\d+)\]:\s*(.+)").unwrap();
  let mut segments: Vec<(f64, bool, String)> = Vec::new();
  let mut result = String::new();

  let input_chunks: Vec<&str> = input.split("---END-CHUNK---").collect();
  let output_chunks: Vec<&str> = output.split("---END-CHUNK---").collect();

  let max_chunks = input_chunks.len().max(output_chunks.len());
  let mut current_speaker: Option<bool> = None;
  let mut current_text = String::new();

  for i in 0..max_chunks {
    let mut combined_segments: Vec<(f64, bool, String)> = Vec::new();

    if let Some(input_chunk) = input_chunks.get(i) {
      for cap in re.captures_iter(input_chunk.trim()) {
        let end: f64 = cap[2].parse().unwrap();
        let text = cap[3].to_string();
        combined_segments.push((end, true, text));
      }
    }

    if let Some(output_chunk) = output_chunks.get(i) {
      for cap in re.captures_iter(output_chunk.trim()) {
        let end: f64 = cap[2].parse().unwrap();
        let text = cap[3].to_string();
        combined_segments.push((end, false, text));
      }
    }

    combined_segments.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    for (_, is_input, text) in combined_segments {
      let trimmed_text = text.trim();
      if trimmed_text != "."
        && trimmed_text != "Thank you."
        && trimmed_text != "Thank you"
        && !trimmed_text.is_empty()
      {
        if current_speaker != Some(is_input) {
          if !current_text.is_empty() {
            let prefix = if current_speaker.unwrap() {
              "Me: "
            } else {
              "Them: "
            };
            result.push_str(&format!("{}{}\n", prefix, current_text.trim()));
            current_text.clear();
          }
          current_speaker = Some(is_input);
        }
        if !current_text.is_empty() {
          current_text.push(' ');
        }
        current_text.push_str(trimmed_text);
      }
    }
  }

  if !current_text.is_empty() {
    let prefix = if current_speaker.unwrap() {
      "Me: "
    } else {
      "Them: "
    };
    result.push_str(&format!("{}{}\n", prefix, current_text.trim()));
  }
  result
}

fn write_merged_content(path: &Path, content: &str) -> Result<(), Error> {
  let parent = path.parent().ok_or_else(|| Error::KSError("Transcript path has no parent".into()))?;
  let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
  temporary.write_all(content.as_bytes())?;
  temporary.as_file().sync_all()?;
  temporary.persist(path).map_err(|error| Error::KSError(format!("Could not save transcript: {}", error.error)))?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Read as IoRead;
  use tempfile::TempDir;

  #[test]
  fn restarted_capture_preserves_existing_transcript_even_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("new-input.txt");
    let output = dir.path().join("new-output.txt");
    let final_path = dir.path().join("saved.txt");
    std::fs::write(&final_path, "Original meeting transcript").unwrap();
    unify_transcript(input.to_str().unwrap(), output.to_str().unwrap(), final_path.to_str().unwrap()).unwrap();
    assert_eq!(std::fs::read_to_string(&final_path).unwrap(), "Original meeting transcript");
    std::fs::write(&input, "[0.00 - 2.00]: resumed conversation\n ---END-CHUNK---\n").unwrap();
    unify_transcript(input.to_str().unwrap(), output.to_str().unwrap(), final_path.to_str().unwrap()).unwrap();
    let saved = std::fs::read_to_string(final_path).unwrap();
    assert!(saved.starts_with("Original meeting transcript"));
    assert!(saved.contains("resumed conversation"));
  }

  #[test]
  fn knapsack_chat_without_speech_credentials_reports_missing_transcription() {
    let result = configured_stt_providers("knapsack", None, None);
    assert!(result.err().unwrap().to_string().contains("Sign in to Knapsack"));
  }

  #[test]
  fn connected_knapsack_transcribes_without_vendor_keys() {
    let providers = select_stt_providers("knapsack", None, None, Some("test@example.com".into())).unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "knapsack");
  }

  #[test]
  fn connected_account_does_not_bypass_proxy_restrictions_with_vendor_fallback() {
    let providers = select_stt_providers("openai", Some("key".into()), Some("key".into()), Some("test@example.com".into())).unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "knapsack");
    assert_eq!(select_stt_providers("groq", None, Some("key".into()), None).unwrap()[0].name, "groq");
  }

  #[test]
  fn speech_provider_selection_preserves_explicit_preference_and_fallback() {
    let providers = configured_stt_providers("openai", Some("test-openai".into()), Some("test-groq".into())).unwrap();
    assert_eq!(providers.iter().map(|p| p.name).collect::<Vec<_>>(), vec!["openai", "groq"]);
    let providers = configured_stt_providers("knapsack", None, Some("test-groq".into())).unwrap();
    assert_eq!(providers[0].name, "groq");
  }

  #[test]
  fn successful_transcription_clears_only_the_recovered_stream_error() {
    let filename = "audio-settings-recovery-input.txt";
    let other_stream = "audio-settings-recovery-output.txt";
    let failure = Err(LLMError::ChatCompletionFailed("provider unavailable".into()).into());
    record_transcription_result(filename, &failure);
    record_transcription_result(other_stream, &failure);
    assert_eq!(transcription_error(filename).as_deref(), Some("provider unavailable"));
    record_transcription_result(filename, &Ok(()));
    assert!(!TRANSCRIPTION_ERRORS.lock().unwrap().contains_key(filename));
    assert_eq!(transcription_error(other_stream).as_deref(), Some("provider unavailable"));
    record_transcription_result(filename, &failure);
    assert_eq!(transcription_error(filename).as_deref(), Some("provider unavailable"));
    clear_transcription_error(filename);
    clear_transcription_error(other_stream);
  }

  #[test]
  fn test_merge_transcripts_basic_conversation() {
    let input = "[0.00 - 2.50]: Hello, how are you?\n ---END-CHUNK---\n";
    let output = "[1.00 - 3.00]: I'm doing well thanks\n ---END-CHUNK---\n";

    let result = merge_transcripts(input, output);

    assert!(
      result.contains("Me:"),
      "Should contain 'Me:' prefix for input"
    );
    assert!(
      result.contains("Them:"),
      "Should contain 'Them:' prefix for output"
    );
    assert!(
      result.contains("Hello, how are you?"),
      "Should contain input text"
    );
    assert!(
      result.contains("I'm doing well thanks"),
      "Should contain output text"
    );
  }

  #[test]
  fn test_merge_transcripts_filters_noise() {
    let input = "[0.00 - 1.00]: Thank you.\n[1.00 - 2.00]: .\n[2.00 - 3.00]: Actual content here\n ---END-CHUNK---\n";
    let output = "";

    let result = merge_transcripts(input, output);

    assert!(
      !result.contains("Thank you."),
      "Should filter out 'Thank you.'"
    );
    assert!(
      result.contains("Actual content here"),
      "Should keep real content"
    );
  }

  #[test]
  fn test_merge_transcripts_empty_inputs() {
    let result = merge_transcripts("", "");
    assert!(
      result.is_empty(),
      "Empty inputs should produce empty output"
    );
  }

  #[test]
  fn test_merge_transcripts_only_input() {
    let input = "[0.00 - 5.00]: Solo speaker content\n ---END-CHUNK---\n";
    let result = merge_transcripts(input, "");

    assert!(result.contains("Me:"), "Should label input as 'Me:'");
    assert!(result.contains("Solo speaker content"));
    assert!(
      !result.contains("Them:"),
      "Should not have 'Them:' with no output"
    );
  }

  #[test]
  fn test_merge_transcripts_only_output() {
    let output = "[0.00 - 5.00]: Remote speaker content\n ---END-CHUNK---\n";
    let result = merge_transcripts("", output);

    assert!(result.contains("Them:"), "Should label output as 'Them:'");
    assert!(result.contains("Remote speaker content"));
    assert!(
      !result.contains("Me:"),
      "Should not have 'Me:' with no input"
    );
  }

  #[test]
  fn test_merge_transcripts_multiple_chunks() {
    let input = "[0.00 - 2.00]: First chunk input\n ---END-CHUNK---\n[0.00 - 2.00]: Second chunk input\n ---END-CHUNK---\n";
    let output = "[1.00 - 3.00]: First chunk output\n ---END-CHUNK---\n[1.00 - 3.00]: Second chunk output\n ---END-CHUNK---\n";

    let result = merge_transcripts(input, output);

    assert!(result.contains("First chunk input"));
    assert!(result.contains("First chunk output"));
    assert!(result.contains("Second chunk input"));
    assert!(result.contains("Second chunk output"));
  }

  #[test]
  fn test_merge_transcripts_interleaved_timestamps() {
    let input = "[0.00 - 1.00]: Hi there\n[4.00 - 5.00]: Yes I agree\n ---END-CHUNK---\n";
    let output = "[2.00 - 3.00]: Nice to meet you\n[6.00 - 7.00]: Great\n ---END-CHUNK---\n";

    let result = merge_transcripts(input, output);
    let lines: Vec<&str> = result.lines().collect();

    // Segments should be sorted by end timestamp, so order should be:
    // Me: Hi there (end 1.00)
    // Them: Nice to meet you (end 3.00)
    // Me: Yes I agree (end 5.00)
    // Them: Great (end 7.00)
    assert_eq!(lines.len(), 4, "Should have 4 speaker turns");
    assert!(lines[0].starts_with("Me:"));
    assert!(lines[1].starts_with("Them:"));
    assert!(lines[2].starts_with("Me:"));
    assert!(lines[3].starts_with("Them:"));
  }

  #[test]
  fn test_merge_transcripts_consecutive_same_speaker_merged() {
    let input = "[0.00 - 1.00]: First sentence\n[1.00 - 2.00]: Second sentence\n ---END-CHUNK---\n";
    let output = "";

    let result = merge_transcripts(input, output);
    let lines: Vec<&str> = result.lines().collect();

    // Consecutive segments from the same speaker should be merged into one line
    assert_eq!(
      lines.len(),
      1,
      "Consecutive same-speaker segments should merge"
    );
    assert!(lines[0].contains("First sentence"));
    assert!(lines[0].contains("Second sentence"));
  }

  #[test]
  fn test_unify_transcript_with_temp_files() {
    let dir = TempDir::new().unwrap();

    let input_path = dir.path().join("input.txt");
    let output_path = dir.path().join("output.txt");
    let transcript_path = dir.path().join("unified.txt");

    fs::write(
      &input_path,
      "[0.00 - 2.00]: Hello from mic\n ---END-CHUNK---\n",
    )
    .unwrap();
    fs::write(
      &output_path,
      "[1.00 - 3.00]: Hello from speaker\n ---END-CHUNK---\n",
    )
    .unwrap();

    let result = unify_transcript(
      input_path.to_str().unwrap(),
      output_path.to_str().unwrap(),
      transcript_path.to_str().unwrap(),
    );

    assert!(result.is_ok(), "unify_transcript should succeed");

    let content = fs::read_to_string(&transcript_path).unwrap();
    assert!(content.contains("Hello from mic"));
    assert!(content.contains("Hello from speaker"));
  }

  #[test]
  fn test_unify_transcript_missing_input_file() {
    let dir = TempDir::new().unwrap();

    let input_path = dir.path().join("nonexistent_input.txt");
    let output_path = dir.path().join("output.txt");
    let transcript_path = dir.path().join("unified.txt");

    fs::write(
      &output_path,
      "[0.00 - 2.00]: Speaker output\n ---END-CHUNK---\n",
    )
    .unwrap();

    let result = unify_transcript(
      input_path.to_str().unwrap(),
      output_path.to_str().unwrap(),
      transcript_path.to_str().unwrap(),
    );

    // Should succeed even if input file doesn't exist (read_file_content returns empty string)
    assert!(
      result.is_ok(),
      "Should handle missing input file gracefully"
    );

    let content = fs::read_to_string(&transcript_path).unwrap();
    assert!(content.contains("Speaker output"));
  }

  #[test]
  fn test_write_merged_content_creates_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_output.txt");

    let result = write_merged_content(&path, "test content");
    assert!(result.is_ok());

    let content = fs::read_to_string(&path).unwrap();
    assert_eq!(content, "test content");
  }

  #[test]
  fn test_write_merged_content_overwrites_existing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_output.txt");

    fs::write(&path, "old content").unwrap();
    let result = write_merged_content(&path, "new content");
    assert!(result.is_ok());

    let content = fs::read_to_string(&path).unwrap();
    assert_eq!(content, "new content");
  }

  #[test]
  fn test_read_file_content_existing_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("readable.txt");
    fs::write(&path, "line1\nline2\nline3").unwrap();

    let result = read_file_content(&path);
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), "line1\nline2\nline3");
  }

  #[test]
  fn test_read_file_content_missing_file() {
    let path = Path::new("/tmp/definitely_does_not_exist_knapsack_test.txt");
    let result = read_file_content(path);

    // Should return Ok with empty string, not an error
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), "");
  }

  #[tokio::test]
  async fn saturated_transcription_queue_returns_without_deleting_saved_audio() {
    let semaphore = tokio::sync::Semaphore::new(0);
    let file = tempfile::NamedTempFile::new().unwrap();
    let start = tokio::time::Instant::now();
    finalize_live_chunk(file.path().to_string_lossy().into_owned(), "queue-timeout-test.txt".into(), &semaphore).await;
    assert!(start.elapsed() < Duration::from_secs(7));
    assert!(file.path().exists());
    assert!(TRANSCRIPTION_ERRORS.lock().unwrap().remove("queue-timeout-test.txt").unwrap().contains("audio is saved"));
  }

  #[tokio::test]
  async fn transcription_barrier_waits_for_registered_detached_job() {
    let job = begin_transcription_job();
    let worker = tokio::spawn(async move {
      tokio::time::sleep(Duration::from_millis(25)).await;
      drop(job);
    });

    assert!(wait_for_transcription_jobs(Duration::from_secs(1)).await);
    worker.await.unwrap();
  }
}

/// Only receipts created by this version and belonging to this account are replayed.
pub async fn resume_pending_transcription(owner: String) -> Result<(), String> {
  if super::recovery::active_owner().map_err(|e| e.to_string())? != owner {
    return Err("Account changed. Pending audio was preserved.".into());
  }
  let jobs = super::recovery::pending(&owner).map_err(|error| error.to_string())?;
  let mut error = None;
  for (audio, transcript) in jobs {
    if super::recovery::active_owner().map_err(|e| e.to_string())? != owner {
      return Err("Account changed. Pending audio was preserved.".into());
    }
    let _job = begin_transcription_job();
    finalize_chunk(audio, transcript.clone()).await;
    if let Some(message) = transcription_error(&transcript) { error = Some(message); }
  }
  match error { Some(error) => Err(error), None => Ok(()) }
}

#[cfg(test)]
mod production_transcription_regression_tests {
  use super::*;

  #[tokio::test]
  async fn healthy_transcription_can_finish_after_the_former_twenty_second_cutoff() {
    let result = complete_cloud_transcription(async {
      tokio::time::sleep(Duration::from_secs(21)).await;
      Ok(())
    }).await;
    assert!(result.is_ok());
    assert!(CLOUD_TRANSCRIPTION_DEADLINE > Duration::from_secs(120));
    assert!(CLOUD_TRANSCRIPTION_DEADLINE <= Duration::from_secs(180));
  }

  #[tokio::test]
  async fn cloud_transcription_preserves_the_original_provider_failure() {
    let result = complete_cloud_transcription(async {
      Err(LLMError::ChatCompletionFailed("Synthetic account access denied; audio saved".into()).into())
    }).await;
    assert!(result.unwrap_err().to_string().contains("Synthetic account access denied"));
  }
}
