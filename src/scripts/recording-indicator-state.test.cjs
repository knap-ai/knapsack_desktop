const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')
let ts
try { ts = require('typescript') } catch { ts = require('../src-tauri/resources/clawdbot/node_modules/typescript') }

function mountIndicator(initialStatus, { mac = false, getTranscript = async () => '' } = {}) {
  let status = initialStatus
  const values = [], effects = [], intervals = new Map(), timeouts = new Map(), calls = [], reads = [], listeners = new Map()
  let cursor = 0, effectCursor = 0, intervalId = 0
  const react = {
    useState(initial) {
      const index = cursor++
      if (!(index in values)) values[index] = initial
      return [values[index], value => { values[index] = typeof value === 'function' ? value(values[index]) : value }]
    },
    useRef(value) { const index = cursor++; if (!(index in values)) values[index] = { current: value }; return values[index] },
    useCallback(fn, deps) {
      const index = cursor++, prev = values[index]
      if (!prev || deps.length !== prev.deps.length || deps.some((value, i) => value !== prev.deps[i])) values[index] = { fn, deps }
      return values[index].fn
    },
    useEffect(fn, deps) {
      const index = effectCursor++, prev = effects[index]
      if (!prev || deps.some((value, i) => value !== prev.deps[i])) {
        prev?.cleanup?.()
        effects[index] = { deps, cleanup: fn() }
      }
    },
  }
  const source = fs.readFileSync(path.join(__dirname, '../src/components/molecules/RecordingIndicator/index.tsx'), 'utf8')
  const compiled = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX } }).outputText
  const exports = {}
  vm.runInNewContext(compiled, {
    exports,
    require(name) {
      if (name === 'react') return react
      if (name === 'react/jsx-runtime') return { jsx: (type, props) => ({ type, props }), jsxs: (type, props) => ({ type, props }) }
      if (name === '@tauri-apps/api/tauri') return { invoke: async (command, params) => {
        if (command === 'set_recording_preview_open') {
          calls.push([command, params.open])
          return params.open ? { side: 'left', pillTop: 80, pillHeight: 146 } : null
        }
        calls.push(params ? [command, params.threadId] : command)
        return command === 'take_meeting_snapshot' ? { id: 'synthetic' } : undefined
      } }
      if (name === 'src/components/molecules/MeetingSnapshots') return { SnapshotIcon: () => null, supportsMeetingSnapshots: () => mac }
      if (name === '@tauri-apps/api/event') return { listen: async (event, fn) => { listeners.set(event, fn); return () => listeners.delete(event) } }
      if (name === '@tauri-apps/api/window') return { appWindow: { startDragging() {} } }
      if (name === 'src/api/recording') return {
        isRecordingStatus: async () => status,
        getLiveTranscript: async (id, signal) => { reads.push(id); return getTranscript(id, signal) },
      }
      throw new Error(name)
    },
    setInterval(fn) { intervals.set(++intervalId, fn); return intervalId },
    clearInterval(id) { intervals.delete(id) },
    setTimeout(fn) { timeouts.set(++intervalId, fn); return intervalId },
    clearTimeout(id) { timeouts.delete(id) },
    AbortController,
  })
  const render = () => { cursor = effectCursor = 0; return exports.default() }
  return { calls, intervals, render, listeners, reads, setStatus(next) { status = next },
    runTimers() { for (const [id, fn] of timeouts) { timeouts.delete(id); fn() } },
  }
}
const flush = () => new Promise(resolve => setImmediate(resolve))
function findButton(node, predicate = () => true) {
  if (!node || typeof node !== 'object') return undefined
  if (node.type === 'button' && predicate(node)) return node
  return [node.props?.children].flat(Infinity).map(child => findButton(child, predicate)).find(Boolean)
}

test('an idle backend dismisses a phantom indicator and never starts its timer', async () => {
  const app = mountIndicator({ success: true, isRecording: false })
  app.render(); await flush(); app.render()
  assert.deepEqual(app.calls, ['hide_recording_indicator'])
  assert.equal(app.intervals.size, 1, 'only the status poll runs while idle')
})

test('capture starts the timer; stopping or failed startup hides it and stops ticking', async () => {
  for (const next of [{ isRecording: false }, { isRecording: true, isStarting: true }, { isRecording: false, isStopping: true }]) {
    const app = mountIndicator({ success: true, isRecording: true, threadId: 42 })
    app.render(); await flush(); app.render()
    assert.equal(app.intervals.size, 2)
    assert.deepEqual(app.calls, [])
    app.setStatus({ success: true, ...next })
    await [...app.intervals.values()][0](); app.render()
    assert.deepEqual(app.calls, ['hide_recording_indicator'])
    assert.equal(app.intervals.size, 1)
  }
})

test('Stop invokes the native active-meeting route without a mounted meeting listener', async () => {
  const app = mountIndicator({ success: true, isRecording: true, threadId: 42 })
  app.render(); await flush()
  const button = findButton(app.render(), node => node.props['aria-label'] === 'Stop recording')
  await button.props.onClick({ stopPropagation() {} })
  assert.deepEqual(app.calls, ['emit_stop_events'])
})

test('a status transport failure does not claim an active recording stopped', async () => {
  const app = mountIndicator({ success: true, isRecording: true, threadId: 42 })
  app.render(); await flush(); app.render()
  app.setStatus(false)
  await [...app.intervals.values()][0](); app.render()
  assert.deepEqual(app.calls, [])
  assert.equal(app.intervals.size, 2)
})

test('HTTP capture uses the managed native recording state', () => {
  const source = fs.readFileSync(path.join(__dirname, '../src-tauri/src/server/actix.rs'), 'utf8')
  assert.match(source, /app_handle\.state::<RecordingState>\(\)\.inner\(\)\.clone\(\)/)
  assert.doesNotMatch(source, /let recording_state = RecordingState::default\(\)/)
})


test('an idle response issued before capture starts cannot hide the new recording', async () => {
  let resolveIdle
  const oldResponse = new Promise(resolve => { resolveIdle = resolve })
  const app = mountIndicator(oldResponse)
  app.render()
  app.setStatus({ success: true, isRecording: true, threadId: 42 })
  app.listeners.get('recording-indicator-show')()
  resolveIdle({ success: true, isRecording: false })
  await flush()
  await [...app.intervals.values()][0](); app.render()
  assert.deepEqual(app.calls, [])
  assert.equal(app.intervals.size, 2)
})

test('native recording navigation recovers a missing or stale renderer item by thread identity', async () => {
  const source = fs.readFileSync(path.join(__dirname, '../src/hooks/feed/useFeed.tsx'), 'utf8')
  const body = source.slice(source.indexOf('  const handleClickRecording ='), source.indexOf('  const getRecordingFeedItemTitle ='))
  for (const cached of [false, true]) {
    const active = { id: 9, timestamp: new Date(), threads: [{ id: 42 }] }
    let selected, tab, inventory = { today: cached ? [active] : [] }, reads = 0
    const compiled = ts.transpileModule(`${body}\nexports.open = handleClickRecording`, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText
    const exports = {}
    vm.runInNewContext(compiled, {
      exports,
      feedContent: inventory,
      recordingFeedItem: { id: 8, threads: [{ id: 41 }] },
      getFeedItems: async () => { reads++; return [active] },
      KNDateUtils: { timelineKeyFromTimestamp: () => 'today' },
      setFeedContent: updater => { inventory = updater(inventory) },
      setSelectedFeedItem: item => { selected = item },
      setSubTab: value => { tab = value },
      SubTabChoices: { Workspace: 'workspace' },
    })
    await exports.open(42)
    assert.equal(selected, active)
    assert.equal(tab, 'workspace')
    assert.equal(reads, cached ? 0 : 1)
    assert.equal(inventory.today.length, 1)
    await assert.rejects(exports.open(999), /active recording could not be opened/)
  }
  const app = fs.readFileSync(path.join(__dirname, '../src/App.tsx'), 'utf8')
  assert.match(app, /await feedRef.current.handleClickRecording\(event.payload\?\.threadId\)/)
})

test('snapshot requires an active Mac meeting and forwards its exact thread', async () => {
  const app = mountIndicator({ success: true, isRecording: true, threadId: 42 }, { mac: true })
  const snapshotButton = node => findButton(node, button => button.props['aria-label']?.startsWith('Take meeting snapshot'))
  assert.equal(snapshotButton(app.render()), undefined)
  await flush()
  let stopped = false
  await snapshotButton(app.render()).props.onClick({ stopPropagation() { stopped = true } })
  assert.equal(stopped, true)
  assert.deepEqual(app.calls, [['take_meeting_snapshot', 42]])
  assert.match(snapshotButton(app.render()).props['aria-label'], /snapshot saved/i)
  app.setStatus({ success: true, isRecording: false, threadId: 42 })
  await [...app.intervals.values()][0]()
  assert.equal(snapshotButton(app.render()), undefined)
})


function findNode(node, predicate) {
  if (!node || typeof node !== 'object') return undefined
  if (predicate(node)) return node
  return [node.props?.children].flat(Infinity).map(child => findNode(child, predicate)).find(Boolean)
}
const panel = node => findNode(node, child => child.props?.id === 'recording-live-transcript')
const contains = (node, value) => [node?.props?.children].flat(Infinity).some(child => child === value || containsChild(child, value))
const containsChild = (node, value) => node != null && typeof node === 'object' && contains(node, value)

test('hover opens the adjacent panel and reads only the active meeting, without guessing speaker names', async () => {
  const app = mountIndicator({ isRecording: true, threadId: 42 }, {
    getTranscript: async () => 'Me: Local mic fixture\nThem: Remote audio fixture',
  })
  app.render(); await flush()
  const before = app.render()
  assert.equal(panel(before), undefined)
  assert.deepEqual(app.reads, [])
  before.props.onMouseEnter()
  app.render(); app.runTimers(); await flush()
  const layout = app.render(); await flush()
  assert.match(panel(layout).props.className, /--left$/)
  assert.deepEqual(app.reads, [42])
  const content = panel(app.render())
  assert.ok(contains(content, 'Your mic'))
  assert.ok(contains(content, 'Meeting audio'))
  assert.ok(contains(content, 'Remote audio fixture'))
  app.render().props.onMouseLeave()
  const gap = app.render()
  assert.ok(panel(gap), 'keep panel alive while moving from pill to preview')
  gap.props.onMouseEnter()
  app.render(); app.runTimers(); await flush()
  assert.ok(panel(app.render()), 're-entering keeps the same preview open')
  app.render().props.onMouseLeave()
  app.render(); app.runTimers(); await flush()
  assert.equal(panel(app.render()), undefined)
  assert.equal(app.calls.at(-1)[1], false)
})

test('capture end hides the panel and discards delayed transcript content', async () => {
  let finish
  let activeSignal
  const app = mountIndicator({ isRecording: true, threadId: 42 }, {
    getTranscript: async (_id, signal) => {
      activeSignal = signal
      return await new Promise(resolve => { finish = resolve })
    },
  })
  app.render(); await flush()
  app.render().props.onMouseEnter()
  app.render(); app.runTimers(); await flush(); app.render()
  assert.ok(panel(app.render()))
  app.listeners.get('recording-indicator-hide')()
  assert.equal(panel(app.render()), undefined)
  assert.equal(activeSignal.aborted, true)
  finish('Me: Stale fixture from the previous recording')
  await flush()
  assert.equal(panel(app.render()), undefined)
})

test('recording animation honors reduced motion and the pill keeps keyboard focus affordances', () => {
  const source = fs.readFileSync(path.join(__dirname, '../src/components/molecules/RecordingIndicator/index.tsx'), 'utf8')
  assert.match(source, /isActive \? 'RecordingPillPulse'/)
  assert.match(source, /prefers-reduced-motion: reduce[\s\S]*?RecordingPillPulse, \.RecordingPillWave \{ animation: none/)
  assert.match(source, /button:focus-visible/)
  assert.doesNotMatch(source, /0 0 0 1px rgba\(0,0,0/)
})

test('keyboard focus opens the backpack preview and Escape closes it without stopping capture', async () => {
  const app = mountIndicator({ isRecording: true, threadId: 42 })
  app.render(); await flush()
  const logo = findButton(app.render(), button => button.props['aria-label'] === 'Live recording transcript')
  logo.props.onFocus({ currentTarget: { matches: selector => selector === ':focus-visible' } })
  app.render(); app.runTimers(); await flush()
  const opened = app.render()
  assert.ok(panel(opened))
  assert.ok(findButton(opened, button => button.props['aria-label'] === 'Live recording transcript').props['aria-expanded'])
  let handled = false
  opened.props.onKeyDown({ key: 'Escape', preventDefault() { handled = true } })
  app.render(); app.runTimers(); await flush()
  assert.equal(handled, true)
  assert.equal(panel(app.render()), undefined)
  assert.equal(app.calls.includes('emit_stop_events'), false)
})

test('native preview geometry works on both edges and negative-origin displays', t => {
  const { spawnSync } = require('node:child_process')
  if (spawnSync('rustc', ['--version']).status !== 0) { t.skip('Rust toolchain is not installed'); return }
  const os = require('node:os')
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'recording-preview-geometry-'))
  try {
    const binary = path.join(dir, process.platform === 'win32' ? 'geometry.exe' : 'geometry')
    const source = path.join(__dirname, '../src-tauri/src/recording_preview_geometry.rs')
    const build = spawnSync('rustc', ['--edition=2021', '--test', source, '-o', binary], { encoding: 'utf8' })
    assert.equal(build.status, 0, build.stderr)
    const run = spawnSync(binary, [], { encoding: 'utf8' })
    assert.equal(run.status, 0, run.stdout + run.stderr)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
