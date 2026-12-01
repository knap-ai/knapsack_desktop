const assert = require('node:assert/strict')
const { test } = require('node:test')
const { readFileSync } = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')
const ts = require('typescript')
const source = readFileSync(path.join(__dirname, '../src/components/molecules/SendEmailButton/index.tsx'), 'utf8')
const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, esModuleInterop: true } }).outputText

function harness(implementation = () => Promise.resolve()) {
  const fixture = { calls: [], successes: 0, errors: 0, effects: [] }
  const keys = { GOOGLE_PROFILE: 'gmail', MICROSOFT_PROFILE: 'outlook' }
  const actions = { SEND_REPLY: 'send', REPLY_ARCHIVE: 'archive', REPLY_DELETE: 'delete' }
  const states = []
  let cursor = 0
  const jsx = (type, props) => ({ type, props })
  const mocks = {
    react: {
      useState(value) {
        const i = cursor++
        const slot = states[i] ??= { value }
        return [slot.value, next => { slot.value = next }]
      },
      useRef(current) { return states[cursor++] ??= { current } },
      useEffect(effect, deps) {
        const i = cursor++
        const old = states[i]
        if (old && deps?.length === old.length && deps.every((value, index) => value === old[index])) return
        states[i] = deps
        fixture.effects.push(effect)
      },
    },
    'react/jsx-runtime': { jsx, jsxs: jsx },
    '../../../utils/gmailService': {
      sendGmailReply(payload) { fixture.calls.push(['gmail', payload.accountEmail, payload.threadId]); return implementation() },
    },
    'src/utils/data_fetch': class DataFetcher {
      postOutlookSendReply(sender, uid) { fixture.calls.push(['outlook', sender, uid]); return implementation() }
    },
    'src/hooks/dataSources/useEmailAutopilot': { AutopilotActions: actions },
    'src/api/connections': { ConnectionKeys: keys },
    'src/utils/KNLocalStorage': { KNLocalStorage: { getItem: async () => null } },
  }
  const exports = {}
  vm.runInNewContext(code, {
    exports, Error, Object, console,
    setInterval() {}, clearInterval() {},
    document: { addEventListener() {}, removeEventListener() {} },
    require: id => { assert.ok(id in mocks, id); return mocks[id] },
  })
  function find(value, matches) {
    if (Array.isArray(value)) return value.map(child => find(child, matches)).find(Boolean)
    if (value == null || typeof value !== 'object') return
    if (matches(value)) return value
    return find(value.props?.children, matches)
  }
  const defaultProps = {
    userEmail: 'profile@example.test',
    accountEmail: 'work@example.test',
    userName: 'Sample',
    previousEmail: { provider: keys.GOOGLE_PROFILE },
    profileProvider: keys.GOOGLE_PROFILE,
    body: 'Synthetic draft',
    threadId: 'fixture-thread',
    emailUid: 'fixture-email',
    shouldSend: false,
    action: actions.SEND_REPLY,
    updateAction() {},
    onSuccess() { fixture.successes++ },
    onError() { fixture.errors++ },
  }
  return {
    fixture,
    render(props = {}) {
      cursor = 0
      const tree = exports.default({ ...defaultProps, ...props })
      for (const effect of fixture.effects.splice(0)) effect()
      return {
        primary: find(tree, item => item.type === 'button')?.props,
        notice: find(tree, item => ['alert', 'status'].includes(item.props?.role))?.props,
        retry: find(tree, item => item.props?.children === 'Enable retry after checking Sent')?.props,
      }
    },
  }
}

test('an Outlook message routes to Outlook for a Gmail profile', async () => {
  const { render, fixture } = harness()
  const props = { previousEmail: { provider: 'outlook' } }
  await render(props).primary.onClick()
  assert.deepEqual(fixture.calls, [['outlook', 'work@example.test', 'fixture-email']])
  assert.equal(fixture.successes, 1)
  assert.equal(render(props).notice.children, 'Reply sent.')
})

test('two same-frame sends and a later duplicate dispatch only once', async () => {
  let complete
  const pending = new Promise(resolve => { complete = resolve })
  const { render, fixture } = harness(() => pending)
  const { primary } = render()
  const first = primary.onClick()
  const second = primary.onClick()
  complete()
  await Promise.all([first, second])
  assert.equal(fixture.calls.length, 1)
  await render().primary.onClick()
  assert.equal(fixture.calls.length, 1)
  assert.equal(render().primary.disabled, true)
})

test('ambiguous send failure is visible and requires explicit retry', async () => {
  const { render, fixture } = harness(() => Promise.reject(new Error('network failure')))
  await render().primary.onClick()
  const failed = render()
  assert.match(failed.notice.children, /Check Sent/)
  assert.equal(failed.primary.disabled, true)
  await failed.primary.onClick()
  assert.equal(fixture.calls.length, 1)
  assert.equal(fixture.errors, 1)
  failed.retry.onClick()
  await render().primary.onClick()
  assert.equal(fixture.calls.length, 2)
  assert.equal(fixture.successes, 0)
})

test('empty draft, missing original thread, or unsupported account are rejected visibly before send', async () => {
  for (const props of [{ body: ' ' }, { threadId: undefined }, { previousEmail: { provider: 'other' } }]) {
    const { render, fixture } = harness()
    await render(props).primary.onClick()
    assert.equal(fixture.calls.length, 0)
    assert.ok(render(props).notice.children)
  }
})

test('keyboard send effect and mouse click share the same in-flight guard', async () => {
  let complete
  const pending = new Promise(resolve => { complete = resolve })
  const { render, fixture } = harness(() => pending)
  const { primary } = render({ shouldSend: true })
  const click = primary.onClick()
  complete()
  await click
  await Promise.resolve()
  assert.equal(fixture.calls.length, 1)
  assert.equal(fixture.successes, 1)
})
