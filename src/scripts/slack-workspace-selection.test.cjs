const assert = require('node:assert/strict')
const { test } = require('node:test')
const { readFileSync } = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')
const ts = require('typescript')
const root = path.join(__dirname, '../src/components/molecules/SlackNotesShare')
const ui = readFileSync(path.join(root, 'index.tsx'), 'utf8')
const source = readFileSync(path.join(root, 'workspaceSelection.ts'), 'utf8')
const exportsObject = {}
vm.runInNewContext(ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText, { exports: exportsObject })
const { selectSlackWorkspace, uniqueSlackWorkspaces } = exportsObject
const a = { accountId: 'acct-a', teamId: 'T1', name: 'Synthetic A' }
const b = { accountId: 'acct-b', teamId: 'T2', name: 'Synthetic B' }
const aSaved = { owner: 'synthetic-owner', accountId: a.accountId, teamId: a.teamId, channelId: 'C1' }

test('a single eligible workspace can be selected, never a channel by display name', () => {
  assert.equal(selectSlackWorkspace([a]).account, a)
  assert.equal(selectSlackWorkspace([a]).useSaved, false)
  assert.equal(selectSlackWorkspace([a,b]).account, undefined)
  assert.match(ui, /const selection = selectSlackWorkspace\(data.accounts, saved\)/)
})

test('previously confirmed target must still be an exact unique match', () => {
  assert.equal(selectSlackWorkspace([a,b], aSaved).account, a)
  assert.equal(selectSlackWorkspace([a,b], aSaved).useSaved, true)
  assert.equal(selectSlackWorkspace([b], aSaved).account, undefined)
  assert.equal(selectSlackWorkspace([{...a, teamId:'T9'}], aSaved).account, undefined)
  assert.equal(uniqueSlackWorkspaces([a,{...a, teamId:'T9'}]).length, 0)
  assert.equal(uniqueSlackWorkspaces([{...a, unavailable: true}]).length, 0)
})

test('inventory has a bounded deadline with explicit retry and no automatic send', () => {
  assert.match(ui, /slackNotesWorkspaces\(abort.signal\)/)
  assert.match(ui, /void load[\s\S]+clearTimeout\(deadline\)/)
  assert.match(ui, /Retry workspaces/)
  assert.match(ui, /Manage Slack connections/)
  assert.match(ui, /Nothing posts automatically/)
})
