import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'

const source = path => readFileSync(new URL(path, import.meta.url), 'utf8')
const meeting = source('../src/components/organisms/MeetingNotesMode/index.tsx')
const audio = source('../src-tauri/src/audio/audio.rs')
const devices = source('../src-tauri/src/audio/devices.rs')

test('meeting recording does not take ownership of native window layout', () => {
  assert.doesNotMatch(meeting, /enterMeetingWindowLayout|\.setFullscreen\s*\(|\.maximize\s*\(|\.setSize\s*\(|\.setPosition\s*\(/)
})

test('meeting input stops before the tail can wait for its transcription permit', () => {
  const capture = audio.slice(audio.indexOf('async fn stream_audio('), audio.indexOf('async fn handle_stop_events('))
  assert.match(capture, /let input = super::input_stream::OwnedInput::new\(stream\)/)
  assert.match(capture, /input\.release\(\)[\s\S]*?buffer\.lock\(\)\.unwrap\(\)\.finish\(\)[\s\S]*?semaphore\.acquire\(\)/)
  assert.match(capture, /No automatic Stop on scheduled overrun/)
})

test('settings microphone test stops the native input before reporting its measured level', () => {
  assert.match(devices, /fn stop\(&self\)[\s\S]*?target_os = "macos"[\s\S]*?self\.pause\(\)/)
  assert.match(devices, /OwnedInput::new\(stream\)[\s\S]*?sleep\(Duration::from_secs\(3\)\)[\s\S]*?input\.release\(\)[\s\S]*?Ok\(s\.peak\)/)
})
