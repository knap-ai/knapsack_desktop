const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const test = require('node:test')

const read = relativePath =>
  fs.readFileSync(path.join(__dirname, '..', relativePath), 'utf8')

test('system audio permission is based on the Core Audio tap probe', () => {
  const source = read('src-tauri/src/audio/permission.rs')
  const start = source.indexOf('fn check_system_audio_permission_macos() -> bool')
  const end = source.indexOf('fn check_macos_version_sufficient()', start)
  const permissionCheck = source.slice(start, end)

  assert.match(permissionCheck, /catch_unwind\(check_system_audio_via_tap_probe\)/)
  assert.doesNotMatch(permissionCheck, /check_screen_capture_via_cg_preflight\(\)/)
  assert.match(source, /"all_granted": mic_granted && system_audio_granted/)
})

test('recording waits for speaker capture before starting the microphone', () => {
  const source = read('src-tauri/src/audio/audio.rs')
  const outputStart = source.indexOf('let startup_result = timeout(')
  const microphoneStart = source.indexOf('let mic_thread = handle.spawn_blocking', outputStart)

  assert.ok(outputStart > 0, 'speaker readiness wait is present')
  assert.ok(microphoneStart > outputStart, 'microphone starts after speaker readiness')
  assert.match(source, /"code": "system_audio_start_failed"/)
  assert.match(source, /"code": "system_audio_start_timeout"/)
  assert.doesNotMatch(source, /is_meeting_recording && !has_system_audio_permission/)
})

test('meeting permission setup requires microphone and system audio', () => {
  const source = read('src/components/molecules/AudioPermissionChecker/index.tsx')

  assert.match(source, /if \(micPermission && systemAudioPermission\)/)
  assert.match(source, /Enable system audio access/)
  assert.doesNotMatch(source, /system audio \(optional/)
})

test('Windows acknowledges readiness when the WASAPI stream starts', () => {
  const source = read('src-tauri/src/audio/windows.rs')
  const start = source.indexOf('pub fn capture_loop(')
  const end = source.indexOf('pub fn stop_recording(', start)
  const captureLoop = source.slice(start, end)

  assert.match(captureLoop, /audio_client\.start_stream\(\)\?/)
  assert.match(captureLoop, /startup_tx\.send\(Ok\(\(\)\)\)/)

  const speakerStart = source.indexOf('pub async fn record_speaker_output(')
  const speakerOutput = source.slice(speakerStart)
  assert.match(speakerOutput, /audio_recorder\.start_recording\(startup_tx\)/)
  assert.doesNotMatch(speakerOutput, /Ok\(_\) => \{\s*let _ = startup_tx\.send/)
})

test('Linux keeps the supported microphone-only recording path', () => {
  const source = read('src-tauri/src/audio/audio.rs')
  const outputStart = source.indexOf('// Start system audio before the microphone')
  const microphoneStart = source.indexOf('let mic_thread = handle.spawn_blocking', outputStart)
  const speakerStartup = source.slice(outputStart, microphoneStart)

  assert.match(speakerStartup, /#\[cfg\(any\(target_os = "macos", target_os = "windows"\)\)\]/)
})

test('voice transcription retries the local key service and does not claim a saved key is missing', () => {
  const source = read('src/components/organisms/ClawdChat/index.tsx')

  assert.match(source, /for \(let attempt = 0; attempt < 3; attempt \+= 1\)/)
  assert.match(source, /_cachedSpeechToTextAuthCandidates = candidates/)
  assert.match(source, /if \(_cachedSpeechToTextAuthCandidates\.length > 0\)/)
  assert.match(source, /Voice input is waiting for Knapsack to finish starting[\s\S]*?Try again in a moment, or type instead/)
})

test('macOS tap exclusions use Core Audio process objects rather than Unix PIDs', () => {
  const macos = read('src-tauri/src/audio/macos.rs')
  const permission = read('src-tauri/src/audio/permission.rs')

  assert.match(macos, /K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT/)
  assert.match(macos, /current_process_audio_object_id\(\)/)
  assert.match(macos, /numberWithUnsignedInt: object_id/)
  assert.match(permission, /current_process_audio_object_id\(\)/)
  assert.doesNotMatch(permission, /numberWithInt: our_pid/)
})


test('recording journal is durable before capture and indicator waits for microphone acknowledgement', () => {
  const source = read('src-tauri/src/audio/audio.rs')
  const start = source.indexOf('pub async fn start_recording(')
  const end = source.indexOf('struct StopRecordingRequest', start)
  const recording = source.slice(start, end)
  const micReady = recording.indexOf('mic_startup_rx.recv()')
  const transcript = recording.indexOf('transcript.create()')
  const indicator = recording.indexOf('indicator_window.show()')
  assert.ok(transcript > 0 && micReady > transcript && indicator > micReady)
  assert.equal((recording.match(/indicator_window.show\(\)/g) || []).length, 1)
  const stream = source.slice(source.indexOf('async fn stream_audio('))
  assert.ok(stream.indexOf('startup_tx.send(Ok(()))') > stream.indexOf('.play()'))
})

test('pending manual recording has a disabled starting control and clears the ready notice', () => {
  const context = read('src/components/organisms/MeetingNotesMode/RecordingContext.tsx')
  const controls = read('src/components/molecules/RecordControlPanel/index.tsx')
  const app = read('src/App.tsx')
  assert.match(context, /setStartingRecordingThreadId\(threadId\)/)
  assert.match(context, /finally \{\s*isStartingRef.current = false\s*setStartingRecordingThreadId\(null\)/)
  assert.match(controls, /isStarting \? \([\s\S]*?text="Starting…"[\s\S]*?isDisabled=\{true\}/)
  assert.match(app, /if \(!isAnyRecording && startingRecordingThreadId === null\) return/)
})
