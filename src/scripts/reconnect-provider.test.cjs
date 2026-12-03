const assert = require('node:assert/strict')
const { test } = require('node:test')
const { readFileSync } = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')
const ts = require('typescript')
const folder = path.join(__dirname, '../src/components/templates/Home')
const home = readFileSync(path.join(folder, 'Home.tsx'), 'utf8')
const dialog = readFileSync(path.join(folder, 'components/SigninDialog/index.tsx'), 'utf8')
const offset = home.indexOf('  const onReconnectAccountClick =')
const candidate = home.slice(offset, home.indexOf('  const handleSigninGoogleButtonClick', offset))

test('reconnect routes only exact requested scopes through the selected provider', async () => {
  assert.ok(offset >= 0, 'Missing explicit reconnect callback')
  const microsoft = { profile: { scopes: ['profile'] }, outlook: { scopes: ['outlook'] } }
  const google = { gmail: { scopes: ['gmail'] } }
  const calls = []
  const exportsObject = {}
  vm.runInNewContext(ts.transpileModule(candidate + '\nexports.callback = onReconnectAccountClick', { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 } }).outputText, {
    exports: exportsObject, useCallback: fn => fn,
    googleConnections: google, microsoftConnections: microsoft, ConnectionKeys: { MICROSOFT_PROFILE: 'profile' },
    openGoogleAuthScreen: (...args) => calls.push(['Google', args[0], args[2]?.rejectOnLaunchFailure]),
    openMicrosoftAuthScreen: (...args) => calls.push(['Microsoft', args[0], JSON.stringify(args[1])]),
  })
  await exportsObject.callback(['gmail'], 'Google')
  await exportsObject.callback(['outlook'], 'Microsoft')
  await assert.rejects(exportsObject.callback(['gmail'], 'Microsoft'))
  await assert.rejects(exportsObject.callback([], 'Google'))
  assert.deepEqual(calls, [['Google','gmail',true], ['Microsoft','profile outlook','["outlook"]']])
  assert.match(home, /onConnectAccountClick=\{onReconnectAccountClick\}/)
})

test('desktop dialog offers exact provider actions and handles async launch failure', () => {
  assert.match(dialog, /Reconnect Google now/)
  assert.match(dialog, /Reconnect Microsoft now/)
  assert.match(dialog, /await onConnectAccountClick\(keys, provider\)/)
  assert.match(dialog, /Could not open \$\{provider\} sign-in/)
  assert.match(dialog, /locked.current/)
})
