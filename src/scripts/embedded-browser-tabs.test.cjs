const assert = require('node:assert/strict')
const { test } = require('node:test')
const { readFileSync } = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')
const ts = require('typescript')
const source = path.join(__dirname, '../src/components/organisms/EmbeddedBrowserSidebar')
const browser = readFileSync(path.join(source, 'index.tsx'), 'utf8')
const helpers = readFileSync(path.join(source, 'embeddedPageTabs.ts'), 'utf8')
const exportsObject = {}
vm.runInNewContext(ts.transpileModule(helpers, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText, { exports: exportsObject })
const { embeddedPageTabs, pickEmbeddedPage } = exportsObject
const main = { targetId: 'primary', type: 'page', url: 'https://example.test/' }
const popup = { targetId: 'new-popup', type: 'page', url: 'about:blank' }
const debug = { targetId: 'debug', type: 'page', url: 'devtools://devtools/bundled/inspector.html' }

test('new popup does not hijack current embedded tab', () => {
  assert.equal(pickEmbeddedPage([popup, main], main.targetId, { targetId: popup.targetId }), main)
  assert.match(browser, /pickEmbeddedPage\(pageTabs, currentTargetIdRef.current, saved\)/)
})

test('developer tools, subframes and closed tab observations are excluded', () => {
  const tabs = embeddedPageTabs([main, popup, debug, { targetId: 'child', type: 'iframe' }], new Set([popup.targetId]))
  assert.equal(tabs.length, 1)
  assert.equal(tabs[0], main)
})

test('closing the last tab cannot immediately reopen it or push another system window', () => {
  const close = browser.slice(browser.indexOf('const closeTab ='), browser.indexOf('const initializeBrowser ='))
  const poll = browser.slice(browser.indexOf('const pollTabs ='), browser.indexOf('const pollTabs =') + 800)
  assert.doesNotMatch(close, /openNewTab|focusTab/)
  assert.doesNotMatch(poll, /navigate\(/)
  assert.match(browser, /Open a new tab/)
})
