import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'

const service = readFileSync(new URL('../src-tauri/src/clawd/service.rs', import.meta.url), 'utf8')
const main = readFileSync(new URL('../src-tauri/src/main.rs', import.meta.url), 'utf8')
const macQuit = service.match(/#\[cfg\(target_os = "macos"\)\]\s*pub fn cleanup_gateway_on_exit\(\) \{([\s\S]*?)\n\}/)?.[1]

test('native macOS exit invokes cleanup while the Tauri event loop is still running', () => {
  assert.match(main, /app\.run\(\|_, event\| \{[\s\S]*?cfg\(target_os = "macos"\)[\s\S]*?RunEvent::Exit[\s\S]*?cleanup_gateway_on_exit\(\)/)
  assert.match(main, /"quit"\s*=>\s*\{\s*clawd::service::cleanup_gateway_on_exit\(\);\s*app\.exit\(0\)/)
})

test('closing the main window still hides the app, rather than stopping the gateway', () => {
  const close = main.match(/tauri::WindowEvent::CloseRequested \{ api, \.\. \} => \{([\s\S]*?)\n      \}/)?.[1]
  assert.ok(close)
  assert.match(close, /cfg\(target_os = "macos"\)[\s\S]*?AppHandle::hide[\s\S]*?api\.prevent_close\(\)/)
  assert.doesNotMatch(close, /cleanup_gateway_on_exit|bootout/)
})

test('macOS quit unregisters only Knapsack’s named job, never a process identified by port', () => {
  assert.ok(macQuit)
  assert.match(service, /const LAUNCH_AGENT_LABEL: &str = "ai\.knap\.knapsack\.clawdbot";/)
  assert.match(macQuit, /format!\("gui\/\{\}\/\{\}", unsafe \{ libc::getuid\(\) \}, LAUNCH_AGENT_LABEL\)/)
  assert.match(macQuit, /\["bootout", &service\]/)
  assert.match(macQuit, /Duration::from_secs\(3\)/)
  assert.doesNotMatch(macQuit, /kill_process_on_port|kill\(|remove_file|18789/)
})

test('development and isolated QA never unregister the installed service', () => {
  assert.ok(macQuit)
  assert.match(macQuit, /if cfg!\(debug_assertions\) \|\| qa_local_only_mode\(\) \|\| qa_direct_gateway_mode\(\) \{\s*return;\s*\}/)
})
