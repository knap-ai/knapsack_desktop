const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs/promises')
const { transform } = require('esbuild')
const { readFileSync } = require('node:fs')
const { stripTypeScriptTypes } = require('node:module')
const path = require('node:path')
async function getVoice(synth) {
  const source = await fs.readFile(`${__dirname}/../src/utils/localSpeech.ts`, 'utf8')
  const { code } = await transform(source.slice(source.indexOf('export async function localSystemVoice')).replace('export ', ''), { loader: 'ts', format: 'cjs' })
  return new Function('window', 'navigator', code + '\nreturn localSystemVoice();')({ speechSynthesis: synth }, { language: 'en-US' })
}
test('private spoken replies exclude network voices even when they match the language', async () => {
  const remote = { localService: false, lang: 'en-US' }
  const local = { localService: true, lang: 'es-MX' }
  assert.equal(await getVoice({ getVoices: () => [remote, local] }), local)
  assert.equal(await getVoice({ getVoices: () => [remote] }), undefined)
})
test('first voice use waits for the device voice list to load', async () => {
  const local = { localService: true, lang: 'en-US' }
  let voices = [], removed = false
  const synth = {
    getVoices: () => voices,
    addEventListener(name, cb) { assert.equal(name, 'voiceschanged'); setTimeout(() => { voices = [local]; cb() }, 5) },
    removeEventListener() { removed = true },
  }
  assert.equal(await getVoice(synth), local)
  assert.equal(removed, true)
})

const directory = path.join(__dirname, '..', 'src/components/organisms/ClawdChat')
const chat = readFileSync(path.join(directory, 'index.tsx'), 'utf8')
const styles = readFileSync(path.join(directory, 'style.scss'), 'utf8')

function extract(source, startMarker, endMarker) {
  const normalized = source.replace(/\r\n/g, '\n')
  const start = normalized.indexOf(startMarker)
  const end = normalized.indexOf(endMarker, start + startMarker.length)
  assert.ok(start >= 0 && end > start, `Could not isolate ${startMarker}`)
  return normalized.slice(start, end)
}
const extractPlayback = source => extract(source,
  '  const pushAssistant = useCallback',
  '  useEffect(() => {\n    if (ownsForeground) return\n    endVoiceCapture()',
)
const declaration = extractPlayback(chat)

test('playback test extractor handles Windows CRLF and rejects missing bounds', () => {
  assert.equal(extractPlayback(chat.replace(/\r?\n/g, '\r\n')), declaration)
  assert.throws(() => extractPlayback('  const pushAssistant = useCallback'), /Could not isolate/)
})
const pause = () => new Promise(resolve => setImmediate(resolve))
const ref = current => ({ current })

function setup(options = {}) {
  const state = { stored: [], spoken: [], cloud: [], errors: [], played: [], notifications: [], speaking: false }
  const playbackToken = ref(0)
  const session = ref(true)
  const currentSpeech = ref(null)
  const localVoice = { localService: true, name: 'System fixture' }
  const dependencies = {
    useCallback: callback => callback,
    chatMountedRef: ref(true),
    surfaceMissingStudioConnector: () => {},
    setMsgs: update => { state.stored = update(state.stored) },
    crypto: { randomUUID: () => 'reply-fixture' },
    onAssistantMessage: id => state.notifications.push(id),
    chatId: 'chat-fixture',
    privacyModeIsChanging: () => Boolean(options.changing),
    privacyModeStatus: () => ({ enabled: Boolean(options.private) }),
    activeRef: ref(true),
    voiceSessionOpenRef: session,
    localStorage: { getItem: key => key === 'provider-fixture' ? options.provider || 'knapsack' : options.muted ? 'false' : 'true' },
    VOICE_MODE_STORAGE: 'voice-fixture',
    ACTIVE_PROVIDER_STORAGE: 'provider-fixture',
    meetingQuietModeRef: ref(Boolean(options.quiet)),
    stopCurrentAudio: () => { playbackToken.current++; state.errors.push(null) },
    voicePlaybackTokenRef: playbackToken,
    setVoicePlaybackError: error => { state.errors.push(error) },
    setIsSpeaking: speaking => { state.speaking = speaking },
    window: { speechSynthesis: { cancel: () => {}, speak: utterance => {
      state.spoken.push(utterance)
      if (options.speechError) utterance.onerror()
      else if (!options.noStart) utterance.onstart()
    } } },
    setTimeout: callback => { state.watchdog = callback; return 1 },
    clearTimeout: () => { state.watchdog = null },
    SpeechSynthesisUtterance: class { constructor(text) { this.text = text } },
    localSystemVoice: async () => options.noLocalVoice ? undefined : localVoice,
    currentSpeechRef: currentSpeech,
    currentAudioRef: ref(null),
    selectedOutputDevice: null,
    getOpenAIKey: options.getKey || (async () => options.key || null),
    fetch: async (url, init) => {
      state.cloud.push({ url, input: JSON.parse(init.body).input })
      return options.networkError
        ? { ok: false } : { ok: true, blob: async () => new Blob(['audio-fixture']) }
    },
    console: { error: () => {} },
    Audio: class {
      constructor(src) { this.src = src }
      async play() {
        state.played.push(this)
        if (options.playError) throw Error('fixture: playback rejected')
      }
    },
  }
  const fn = new Function(...Object.keys(dependencies), stripTypeScriptTypes(declaration) + '\nreturn pushAssistant')
  return { push: fn(...Object.values(dependencies)), state, session, localVoice }
}

test('real gateway and direct model replies use one append-and-speak entry point', () => {
  assert.match(chat, /void pushAssistant\(\s*displayText,\s*agentOut.harness[\s\S]*?!gatewayErrorReply,/)
  assert.match(chat, /if \(out.reply\) \{\s*void pushAssistant\(out.reply, out.model, out.ok !== false, providerAtSend\)/)
})

test('voice overlay renders the complete latest reply with scroll room', () => {
  const declaration = extract(chat, '  const latestVoiceContext = useMemo(', '\n\n  return (\n    <div className={`ClawdChatRoot')
  const value = new Function('msgs', 'useMemo', declaration + '\nreturn latestVoiceContext')
  const longReply = 'A long reply. '.repeat(36) + '\n\nLast paragraph with [a source](https://example.test). Final sentence.'
  assert.equal(value([{ role: 'assistant', text: longReply }], run => run()), longReply.replace('[a source](https://example.test)', 'a source'))
  assert.match(styles, /\.ClawdVoiceSessionContext\s*\{[\s\S]*?span\s*\{[^}]*max-height:[^}]*overflow-y: auto;[^}]*white-space: pre-wrap;/)
})

test('model reply persists once and plays the full fixture via native speech when no key exists', async () => {
  const { push, state } = setup()
  const response = 'Read all of this. '.repeat(28) + 'End of reply.'
  await push(response, 'fixture-model')
  assert.equal(state.stored.length, 1)
  assert.equal(state.stored[0].model, 'fixture-model')
  assert.equal(state.stored[0].text, response)
  assert.deepEqual(state.notifications, ['chat-fixture'])
  assert.equal(state.spoken.length, 1)
  assert.equal(state.spoken[0].text, response)
  assert.equal(state.speaking, true)
  state.spoken[0].onend()
  assert.equal(state.speaking, false)
  assert.deepEqual(state.cloud, [])
})

test('private speech uses a local voice only and missing/failed audio is shown', async () => {
  const getKey = () => { throw Error('must not request a key in Privacy Mode') }
  const good = setup({ private: true, provider: 'openai', getKey })
  await good.push('Local only', 'fixture-model', true, 'openai')
  await pause()
  assert.equal(good.state.spoken[0].voice, good.localVoice)
  assert.deepEqual(good.state.cloud, [])
  const missing = setup({ private: true, noLocalVoice: true, getKey })
  await missing.push('Keep the text')
  await pause()
  assert.deepEqual(missing.state.spoken, [])
  assert.match(missing.state.errors.at(-1), /Install a system voice/)
  assert.equal(missing.state.stored[0].text, 'Keep the text')
  const error = setup({ speechError: true })
  await error.push('Text is still available')
  assert.match(error.state.errors.at(-1), /Couldn’t play/)
})

test('billed voice fallback works on HTTP or playback errors without duplicate speech', async () => {
  for (const failure of ['networkError', 'playError']) {
    const { push, state } = setup({ provider: 'openai', key: 'fixture-key', [failure]: true })
    await push('Fallback sentence', 'fixture-model', true, 'openai')
    await pause()
    assert.deepEqual(state.cloud, [{ url: 'https://api.openai.com/v1/audio/speech', input: 'Fallback sentence' }])
    assert.equal(state.spoken.length, 1)
    assert.equal(state.spoken[0].text, 'Fallback sentence')
  }
})

test('closing, muting, switching privacy, and failed gateway replies don’t start playback', async () => {
  const closed = setup({ provider: 'openai', getKey: async () => { closed.session.current = false; return 'fixture-unused' } })
  await closed.push('Don’t read after closing', 'fixture-model', true, 'openai')
  const muted = setup({ muted: true })
  await muted.push('Don’t read muted replies')
  const switching = setup({ changing: true, key: 'fixture-unused' })
  await switching.push('Don’t read during a privacy switch')
  const suppressed = setup()
  await suppressed.push('Informational gateway error', 'gateway', false)
  for (const result of [closed, muted, switching, suppressed]) {
    assert.deepEqual(result.state.spoken, [])
    assert.deepEqual(result.state.cloud, [])
    assert.equal(result.state.stored.length, 1)
  }
})

test('voice credentials retry startup, preserve cached providers and distinguish warmup from missing providers', async () => {
  const source = extract(chat, 'class SpeechCredentialServiceStartingError', 'const OPENAI_MODEL_STORAGE')
  let outcomes = [], calls = 0
  const waits = []
  const apiGet = async () => {
    calls++
    const value = outcomes.shift()
    if (value instanceof Error) throw value
    return value
  }
  const compile = new Function('apiGet', 'speechCandidates', 'window',
    'let _cachedSpeechToTextAuth = null, _cachedSpeechToTextAuthCandidates = [];\n' +
    stripTypeScriptTypes(source) + '\nreturn { getSpeechToTextAuthCandidates, SpeechCredentialServiceStartingError }')
  const { getSpeechToTextAuthCandidates: get, SpeechCredentialServiceStartingError } = compile(
    apiGet, value => value, { setTimeout: (resume, ms) => { waits.push(ms); resume() } },
  )
  const transient = new Error('fixture startup failure')
  const saved = [{ provider: 'openai' }]
  outcomes = [transient, transient, saved]
  assert.deepEqual(await get(), saved)
  assert.equal(calls, 3)
  assert.deepEqual(waits, [250, 500])

  outcomes = [transient, transient, transient]
  assert.deepEqual(await get(), saved)
  assert.equal(calls, 6)
  outcomes = [[]]
  assert.deepEqual(await get(), [])
  outcomes = [transient, transient, transient]
  await assert.rejects(get, SpeechCredentialServiceStartingError)
  assert.equal(calls, 10)

  const entry = extract(chat, '  const transcribeAudio = useCallback', '  // Check whether the currently selected model supports vision')
  assert.match(entry, /e instanceof SpeechCredentialServiceStartingError[\s\S]*?Try again in a moment, or type instead/)
})

test('Knapsack speech stays with an installed voice even if an unrelated OpenAI key exists', async () => {
  const fixture = setup({ provider: 'knapsack', getKey: async () => { throw Error('unrelated credential must not be requested') } })
  await fixture.push('Knapsack speaks locally', 'openclaw', true, 'knapsack')
  assert.deepEqual(fixture.state.cloud, [])
  assert.equal(fixture.state.spoken[0].voice, fixture.localVoice)
  const switched = setup({ provider: 'knapsack', key: 'fixture-unused' })
  await switched.push('Provider changed', 'openclaw', true, 'openai')
  assert.deepEqual(switched.state.cloud, [])
  const missing = setup({ provider: 'knapsack', noLocalVoice: true })
  await missing.push('Full reply remains available', 'openclaw', true, 'knapsack')
  assert.match(missing.state.errors.at(-1), /Install a system voice/)
  assert.deepEqual(missing.state.spoken, [])
})

test('silent system voice startup reports a bounded diagnostic, not false speaking', async () => {
  const fixture = setup({ noStart: true })
  await fixture.push('The full reply is still visible', 'openclaw', true, 'knapsack')
  assert.equal(fixture.state.speaking, false)
  assert.equal(typeof fixture.state.watchdog, 'function')
  fixture.state.watchdog()
  assert.match(fixture.state.errors.at(-1), /System speech did not start/)
  assert.equal(fixture.state.speaking, false)
  assert.equal(fixture.state.stored.length, 1)
  assert.equal(fixture.state.watchdog, null)
})

test('actual voice session state reaches both model routes without claiming playback success', () => {
  assert.match(chat, /const voiceSessionAtSend = activeRef\.current && voiceSessionOpenRef\.current && !meetingQuietModeRef\.current/)
  assert.match(chat, /voiceEnabledAtSend = voiceSessionAtSend && localStorage\.getItem\(VOICE_MODE_STORAGE\) === 'true'/)
  assert.match(chat, /if \(voiceSessionAtSend\) \{[\s\S]*?Knapsack Desktop will attempt to speak your reply[\s\S]*?Sound is muted[\s\S]*?You cannot verify whether the user actually heard audio/)
  const gateway = extract(chat, "const agentRes = await fetch(apiUrl('/api/clawd/agent-chat')", 'const agentOut =')
  assert.match(gateway, /text: requestBody\.text/)
  assert.match(gateway, /voiceMode: voiceEnabledAtSend/)
  assert.match(gateway, /userText: visibleText/)
  assert.match(chat, /voiceMode: voiceEnabledAtSend/)
})
