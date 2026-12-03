import assert from 'node:assert/strict'
import fs from 'node:fs'
import test from 'node:test'

const providerModelsPath = new URL('../src-tauri/resources/clawdbot/dist/provider-models-Di4zgFzI.js', import.meta.url)
const providerModelsSource = fs.readFileSync(providerModelsPath, 'utf8')
  .replace(/^import .*;\n/gm, '')
  .replace(/^export \{.*\};\n?$/gm, '')

const resolveGoogleGeminiForwardCompatModel = new Function(`
  const normalizeOptionalLowercaseString = (value) => typeof value === 'string' && value.trim()
    ? value.trim().toLowerCase()
    : undefined;
  const cloneFirstTemplateModel = ({ providerId, modelId, templateIds, ctx, patch }) => {
    for (const templateId of templateIds) {
      const template = ctx.modelRegistry.find(providerId, templateId);
      if (template) return { ...template, id: modelId, name: modelId, ...patch };
    }
  };
  ${providerModelsSource}
  return resolveGoogleGeminiForwardCompatModel;
`)()

const providerStreamPath = new URL('../src-tauri/resources/clawdbot/dist/provider-stream-shared-jI_a6bxx.js', import.meta.url)
const providerStreamSource = fs.readFileSync(providerStreamPath, 'utf8')
const flashModelSource = providerStreamSource.match(/function isGoogleGemini3FlashModel[\s\S]*?(?=function isGoogleGemini3ThinkingLevelModel)/)?.[0]
const thinkingLevelSource = providerStreamSource.match(/function resolveGoogleGemini3ThinkingLevel[\s\S]*?(?=\/\*\* @deprecated Google provider-owned stream helper; do not use from third-party plugins\. \*\/\nfunction stripInvalidGoogleThinkingBudget)/)?.[0]
const thinkingSanitizerSource = providerStreamSource.match(/function isGoogleThinkingRequiredModel[\s\S]*?(?=\/\*\* @deprecated Google provider-owned stream helper; do not use from third-party plugins\. \*\/\nfunction createGoogleThinkingPayloadWrapper)/)?.[0]
assert.ok(flashModelSource)
assert.ok(thinkingLevelSource)
assert.ok(thinkingSanitizerSource)
const resolveGeminiThinkingLevel = new Function(`
  const normalizeLowercaseStringOrEmpty = (value) => typeof value === 'string' ? value.trim().toLowerCase() : '';
  ${flashModelSource}
  const isGoogleGemini3ProModel = () => false;
  ${thinkingLevelSource}
  return resolveGoogleGemini3ThinkingLevel;
`)()

const sanitizeGoogleThinkingPayload = new Function(`
  const normalizeLowercaseStringOrEmpty = (value) => typeof value === 'string' ? value.trim().toLowerCase() : '';
  ${thinkingSanitizerSource}
  return sanitizeGoogleThinkingPayload;
`)()

const template = {
  id: 'gemini-3-flash-preview',
  name: 'Gemini 3 Flash',
  provider: 'google',
  api: 'google-generative-ai',
  contextWindow: 1_000_000,
  maxTokens: 65_536,
  reasoning: true,
  input: ['text', 'image'],
}

function resolve(modelId, providerId = 'google') {
  return resolveGoogleGeminiForwardCompatModel({
    providerId,
    ctx: {
      modelId,
      modelRegistry: {
        find: (_providerId, templateId) => templateId === template.id ? template : undefined,
      },
    },
  })
}

test('bundled runtime resolves Gemini 3.7 Flash from the Gemini Flash family', () => {
  const model = resolve('gemini-3.7-flash')
  assert.equal(model?.id, 'gemini-3.7-flash')
  assert.equal(model?.provider, 'google')
  assert.equal(model?.api, 'google-generative-ai')
})

test('bundled runtime keeps future Gemini 3.x Flash versions forward compatible', () => {
  assert.equal(resolve('gemini-3.8-flash')?.id, 'gemini-3.8-flash')
})

test('bundled runtime does not yet resolve Gemini 4 Argon', () => {
  assert.equal(resolve('gemini-4-argon'), undefined)
})

test('bundled runtime resolves Gemini 3.x Flash Lite when its preview template is absent', () => {
  const model = resolve('gemini-3.5-flash-lite')
  assert.equal(model?.id, 'gemini-3.5-flash-lite')
  assert.equal(model?.provider, 'google')
  assert.equal(model?.api, 'google-generative-ai')
})

test('Gemini 3.7 Flash never sends the unsupported MINIMAL thinking level', () => {
  assert.equal(resolveGeminiThinkingLevel({ modelId: 'gemini-3.7-flash', thinkingLevel: 'minimal' }), 'LOW')
  assert.equal(resolveGeminiThinkingLevel({ modelId: 'gemini-3.7-flash', thinkingLevel: 'off' }), undefined)
  assert.equal(resolveGeminiThinkingLevel({ modelId: 'gemini-3.5-flash', thinkingLevel: 'minimal' }), 'MINIMAL')
})


test('Gemini 3.8 Flash removes the provider MINIMAL default when thinking is off', () => {
  const payload = {
    config: {
      thinkingConfig: {
        includeThoughts: false,
        thinkingLevel: 'MINIMAL',
      },
    },
  }

  sanitizeGoogleThinkingPayload({
    payload,
    modelId: 'gemini-3.8-flash',
    thinkingLevel: 'off',
  })

  assert.deepEqual(payload, {
    config: {
      thinkingConfig: {
        includeThoughts: false,
      },
    },
  })
})

test('Gemini 3.8 Flash preserves a provider thinking default when no override is supplied', () => {
  const payload = {
    config: {
      thinkingConfig: {
        includeThoughts: false,
        thinkingLevel: 'MINIMAL',
      },
    },
  }

  sanitizeGoogleThinkingPayload({
    payload,
    modelId: 'gemini-3.8-flash',
  })

  assert.deepEqual(payload, {
    config: {
      thinkingConfig: {
        includeThoughts: false,
        thinkingLevel: 'MINIMAL',
      },
    },
  })
})

test('Gemini 4 resolves for the Developer API only', () => {
  for (const tier of ['hydrogen', 'neon', 'carbon']) {
    const id = 'gemini-4-' + tier
    assert.equal(resolve(id)?.id, id)
    assert.equal(resolve(id)?.api, 'google-generative-ai')
    assert.equal(resolve(id)?.contextWindow, 1048576)
    assert.equal(resolve(id, 'google-gemini-cli'), undefined)
  }
  assert.equal(resolve('gemini-4-carbon-preview'), undefined)
})
test('Gemini 4 strips legacy budgets, maps effort, and preserves tool history', () => {
  for (const [id, level, expected] of [['gemini-4-hydrogen', 'minimal', 'LOW'], ['gemini-4-neon', 'xhigh', 'XHIGH'], ['gemini-4-carbon', 'xhigh', 'HIGH'], ['gemini-4-carbon', 'off', undefined]]) {
    const contents = [{ parts: [{ thoughtSignature: 'fixture', functionCall: { name: 'weather' } }] }]
    const payload = { config: { thinkingConfig: { thinkingBudget: 0, thinkingLevel: 'MINIMAL', includeThoughts: false } }, contents }
    sanitizeGoogleThinkingPayload({ payload, modelId: id, thinkingLevel: level })
    assert.equal(payload.config.thinkingConfig.thinkingLevel, expected)
    assert.equal(payload.config.thinkingConfig.thinkingBudget, undefined)
    assert.equal(payload.config.thinkingConfig.includeThoughts, false)
    assert.equal(payload.contents, contents)
  }
})
