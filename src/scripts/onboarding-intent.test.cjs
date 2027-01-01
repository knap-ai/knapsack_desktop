const assert = require('node:assert/strict')
const fs = require('node:fs/promises')
const test = require('node:test')
const vm = require('node:vm')
const ts = require('typescript')

async function loadModule(initialUrl = null) {
  const filename = new URL('../src/utils/onboardingIntent.ts', `file://${__filename}`)
  const source = (await fs.readFile(filename, 'utf8')).replace(
    "import { listen } from '@tauri-apps/api/event'",
    'const listen = async () => () => {}',
  ).replace(
    "import { invoke } from '@tauri-apps/api/tauri'",
    `const invoke = async () => ${JSON.stringify(initialUrl)}`,
  )
  const compiled = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
  }).outputText
  const storage = new Map()
  const dispatchedEvents = []
  const module = { exports: {} }
  vm.runInNewContext(compiled, {
    module,
    exports: module.exports,
    URL,
    Date,
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key),
    },
    window: { dispatchEvent(event) { dispatchedEvents.push(event) } },
    CustomEvent: class { constructor(type, init) { this.type = type; this.detail = init.detail } },
  })
  return { api: module.exports, storage, dispatchedEvents }
}

test('UTM-only paid activation is reported once', async () => {
  const { api, storage } = await loadModule()
  const intent = api.parseDeepLink(
    'knapsack://onboard?role=executive-assistant&utm_source=google&utm_medium=cpc&utm_campaign=desktop',
  )
  assert.ok(intent)
  storage.set('ks_onboarding_intent', JSON.stringify(intent))

  assert.equal(api.getActivationAttribution().utm_campaign, 'desktop')
  const claim = api.claimActivationAttribution()
  api.markActivationTracked(claim.trackingId)
  assert.equal(api.getActivationAttribution(), null)
})

test('paid activation claim serializes concurrent inference completions', async () => {
  const { api, storage } = await loadModule()
  const intent = api.parseDeepLink(
    'knapsack://onboard?role=executive-assistant&utm_source=google&utm_medium=cpc&utm_campaign=desktop',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(intent))

  const firstClaim = api.claimActivationAttribution()
  assert.ok(firstClaim)
  assert.equal(api.claimActivationAttribution(), null)

  api.releaseActivationClaim(firstClaim.trackingId)
  const retryClaim = api.claimActivationAttribution()
  assert.ok(retryClaim)
  api.markActivationTracked(retryClaim.trackingId)
  assert.equal(api.claimActivationAttribution(), null)
})

test('delivery completion marks its claimed click without suppressing a newer intent', async () => {
  const { api, storage } = await loadModule()
  const firstIntent = api.parseDeepLink(
    'knapsack://onboard?role=investment-research-analyst&gclid=first-click',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(firstIntent))
  const firstClaim = api.claimActivationAttribution()

  const newerIntent = api.parseDeepLink(
    'knapsack://onboard?role=ria-compliance-analyst&gclid=newer-click',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(newerIntent))
  api.savePaidStarter({ role: 'ria-compliance-analyst', title: 'RIA', prompt: 'Review' })
  const newerClaim = api.claimActivationAttribution()
  assert.ok(newerClaim)

  api.markActivationTracked(firstClaim.trackingId)
  assert.equal(api.getActivationAttribution().gclid, 'newer-click')
  assert.equal(api.getSavedPaidStarter().role, 'ria-compliance-analyst')
  assert.equal(api.claimActivationAttribution(), null)

  api.markActivationTracked(newerClaim.trackingId)
  assert.equal(api.getActivationAttribution(), null)
  assert.equal(api.getSavedPaidStarter(), null)
})

test('out-of-order delivery retains both completed attribution IDs', async () => {
  const { api, storage } = await loadModule()
  const olderIntent = api.parseDeepLink(
    'knapsack://onboard?role=investment-research-analyst&gclid=older-click',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(olderIntent))
  const olderClaim = api.claimActivationAttribution()

  const newerIntent = api.parseDeepLink(
    'knapsack://onboard?role=ria-compliance-analyst&gclid=newer-click',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(newerIntent))
  const newerClaim = api.claimActivationAttribution()

  api.markActivationTracked(newerClaim.trackingId)
  api.markActivationTracked(olderClaim.trackingId)

  assert.equal(api.getActivationAttribution(), null)
  assert.deepEqual(JSON.parse(storage.get('ks_paid_activation_tracked')), [
    'newer-click',
    'older-click',
  ])
})

test('organic UTM intent is not reported as a paid activation', async () => {
  const { api, storage } = await loadModule()
  const intent = api.parseDeepLink(
    'knapsack://onboard?role=executive-assistant&utm_source=google&utm_medium=organic',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(intent))
  assert.equal(api.getActivationAttribution(), null)
})

test('paid investment research intent gets a focused starter task', async () => {
  const { api, storage } = await loadModule()
  const intent = api.parseDeepLink(
    'knapsack://onboard?role=investment-research-analyst&gclid=paid-click',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(intent))

  const starter = api.getPaidStarter()
  assert.equal(starter.title, 'Investment Research Analyst')
  assert.match(starter.prompt, /attach a filing or earnings release/i)

  api.savePaidStarter(starter)
  assert.deepEqual(api.getSavedPaidStarter(), starter)
  const claim = api.claimActivationAttribution()
  api.markActivationTracked(claim.trackingId)
  assert.equal(api.getSavedPaidStarter(), null)
})

test('organic investment research intent keeps the standard onboarding', async () => {
  const { api, storage } = await loadModule()
  const intent = api.parseDeepLink('knapsack://onboard?role=investment-research-analyst')
  storage.set('ks_onboarding_intent', JSON.stringify(intent))
  assert.equal(api.getPaidStarter(), null)
})

test('paid privacy variants carry experiment metadata and a safe starter', async () => {
  const { api, storage } = await loadModule()
  const intent = api.parseDeepLink(
    'knapsack://onboard?role=privacy-lawyer&gclid=privacy-click&utm_source=google&utm_medium=cpc',
  )
  storage.set('ks_onboarding_intent', JSON.stringify(intent))

  assert.equal(api.isPrivacyExperimentIntent(), true)
  assert.equal(api.getPrivacyExperimentTrackingId(), 'privacy-click')
  assert.equal(api.getPrivacyExperimentWeek(), 0)
  assert.deepEqual(
    {
      experiment_id: api.getOnboardingAnalyticsProps().experiment_id,
      landing_variant: api.getOnboardingAnalyticsProps().landing_variant,
    },
    { experiment_id: 'privacy-openclaw-2026-09', landing_variant: 'lawyer' },
  )
  assert.match(api.getPaidStarter().prompt, /non-sensitive material/i)
  assert.match(api.getPaidStarter().prompt, /do not claim/i)
})

test('cold-start protocol URL is consumed from the initial process argument', async () => {
  const initialUrl =
    'knapsack://onboard?role=investment-research-analyst&gclid=cold-start-click'
  const { api, storage, dispatchedEvents } = await loadModule(initialUrl)

  await api.initOnboardingIntent()

  const stored = JSON.parse(storage.get('ks_onboarding_intent'))
  assert.equal(stored.role, 'investment-research-analyst')
  assert.equal(stored.gclid, 'cold-start-click')
  assert.equal(dispatchedEvents[0].type, 'knapsack-onboarding-intent')
})

test('paid starter opens the no-key Knapsack provider path first', async () => {
  const filename = new URL(
    '../src/components/organisms/ClawdChat/index.tsx',
    `file://${__filename}`,
  )
  const source = await fs.readFile(filename, 'utf8')

  assert.match(source, /return getSavedPaidStarter\(\) \? 'knapsack' : 'openai'/)
  assert.match(source, /setSelectedProvider\('knapsack'\)/)
  assert.match(source, /Connect your Knapsack account to run your first analysis — no API key needed/)
  assert.match(source, /onboarding_paid_provider_prompt_viewed/)
})

async function loadFirstValueStarter() {
  const source = await fs.readFile(new URL('../src/utils/firstValueStarter.ts', `file://${__filename}`), 'utf8')
  const compiled = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
  }).outputText
  const exports = {}
  vm.runInNewContext(compiled, { exports, URLSearchParams })
  return exports
}

test('sample-first takes the existing inference setup to home without optional integrations', async () => {
  const api = await loadFirstValueStarter()
  assert.equal(api.firstValueDestination(false, true), '/home?onboarding=sample')
  assert.equal(api.isFirstValueSampleRoute('?onboarding=sample'), true)
  assert.equal(api.firstValueDestination(false, false), null)
  assert.equal(api.firstValueDestination(true, true), '/home?onboarding=paid-role')
  assert.equal(api.isFirstValueSampleRoute('?onboarding=paid-role'), false)
})

test('sample-first never auto-dispatches even with other onboarding context', async () => {
  const api = await loadFirstValueStarter()
  const input = { sampleFirst: true, paidStarter: true, teamIntro: true, nativeEmailConnected: true, assistMode: true }
  assert.equal(api.shouldAutoStartFirstChat(input), false)
  assert.equal(api.shouldAutoStartFirstChat({ ...input, sampleFirst: false }), true)
  assert.equal(api.shouldAutoStartFirstChat({ ...input, sampleFirst: false, paidStarter: false, teamIntro: false, nativeEmailConnected: false }), false)
  assert.equal(api.shouldAutoStartFirstChat({ ...input, sampleFirst: false, paidStarter: false, nativeEmailConnected: false }), true)
  assert.equal(api.shouldAutoStartFirstChat({ ...input, sampleFirst: false, paidStarter: false, assistMode: false }), false)
})

test('sample action is fictional and wired to normal chat with no connector prefetch', async () => {
  const api = await loadFirstValueStarter()
  assert.match(api.FIRST_VALUE_SAMPLE_PROMPT, /fictional project note/)
  assert.match(api.FIRST_VALUE_SAMPLE_PROMPT, /do not use tools/)
  const read = path => fs.readFile(new URL(path, `file://${__filename}`), 'utf8')
  const [template, onboarding, home, chat] = await Promise.all([
    read('../src/pages/onboarding/template.tsx'),
    read('../src/pages/onboarding/index.tsx'),
    read('../src/components/templates/Home/Home.tsx'),
    read('../src/components/organisms/ClawdChat/index.tsx'),
  ])
  assert.match(template, /onClick=\{onTrySampleClick\}/)
  assert.match(template, /Try with fictional sample data/)
  assert.match(onboarding, /onTrySampleClick=\{onTrySampleClick\}/)
  assert.match(onboarding, /firstValueDestination\(/)
  assert.match(home, /sampleFirst=\{mountedChatId === 'main' && sampleFirst\}/)
  assert.match(chat, /label: 'Turn sample notes into action items', prompt: FIRST_VALUE_SAMPLE_PROMPT/)
  assert.match(chat, /shouldAutoStartFirstChat\(\{/)
  assert.match(chat, /if \(!isFirstValueSample && !isSmartPrompt/)
  assert.match(chat, /isFirstValueSample \? \[\] : linkedDriveUrls/)
  assert.match(chat, /!gatewayErrorReply && !isFirstValueSample/)
  assert.match(chat, /out.ok === true && !isFirstValueSample/)
  assert.match(chat, /!isFirstValueSample && !sharedScopeRef.current && !inferenceSession/)
  assert.match(chat, /inferenceSession \|\| isFirstValueSample \? \[\]/)
})

test('rendered onboarding actions select the sample explicitly and leave account handlers independent', async () => {
  const source = await fs.readFile(new URL('../src/pages/onboarding/template.tsx', `file://${__filename}`), 'utf8')
  const component = source.slice(source.indexOf('const DataSourcePermissionsScreen ='), source.indexOf('// type NotificationPermissionScreenProps'))
  const output = ts.transpileModule(component + '\nexports.Screen = DataSourcePermissionsScreen', {
    compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.React, target: ts.ScriptTarget.ES2020 },
  }).outputText
  const React = require('react')
  const { JSDOM } = require('jsdom')
  const dom = new JSDOM('<div id="root"></div>', { url: 'http://localhost' })
  const globals = { window: global.window, document: global.document, IS_REACT_ACT_ENVIRONMENT: global.IS_REACT_ACT_ENVIRONMENT }
  global.window = dom.window
  global.document = dom.window.document
  global.IS_REACT_ACT_ENVIRONMENT = true
  const { createRoot } = require('react-dom/client')
  const root = createRoot(document.getElementById('root'))
  const exports = {}
  vm.runInNewContext(output, {
    React, exports,
    OnboardingScreenContainer: props => React.createElement('section', null, props.children),
    OnboardingPrimaryButton: props => React.createElement('button', { onClick: props.onClick, disabled: props.disabled }, props.label),
    OnboardingError: props => React.createElement('p', null, props.children),
    LoadingIcon: () => React.createElement('span', null, 'Loading'),
  })
  let tries = 0, google = 0, microsoft = 0, skipped = 0
  const props = {
    index: 2, currentSlideInScreen: 2, isLoading: false, error: '',
    onTrySampleClick: () => tries++,
    onGrantClick: () => google++,
    onMicrosoftGrantClick: () => microsoft++,
    onSkipClick: () => skipped++,
    googlePermissions: {}, onChangeGooglePermissions: () => {},
  }
  const act = React.act || require('react-dom/test-utils').act
  const button = label => [...document.querySelectorAll('button')].find(el => el.textContent.trim() === label)
  try {
    await act(async () => root.render(React.createElement(exports.Screen, props)))
    assert.equal(document.querySelector('button').textContent, 'Try with fictional sample data')
    await act(async () => button('Try with fictional sample data').click())
    assert.deepEqual([tries, google, microsoft, skipped], [1, 0, 0, 0])
    await act(async () => button('Connect with Google').click())
    await act(async () => button('Connect with Microsoft').click())
    await act(async () => button('Skip for now').click())
    assert.deepEqual([tries, google, microsoft, skipped], [1, 1, 1, 1])
    await act(async () => root.render(React.createElement(exports.Screen, { ...props, isLoading: true })))
    assert.equal(button('Try with fictional sample data').disabled, true)
    await act(async () => button('Try with fictional sample data').click())
    assert.equal(tries, 1)
  } finally {
    await act(async () => root.unmount())
    dom.window.close()
    for (const [k, v] of Object.entries(globals)) {
      if (v === undefined) delete global[k]
      else global[k] = v
    }
  }
})
