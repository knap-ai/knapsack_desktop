import { describe, expect, it } from 'vitest'
import { candidatesWithPreferredProvider, configuredInferenceDescription, inferenceSessionContext, isGatewayContextOverflowReply, isInferenceQuestion, isWebCapabilityQuestion, nextInferenceSession, webCapabilityDescription } from './inferenceSession'

describe('foreground inference context', () => {
  const history = [{ ts: 10, id: 'old' }, { ts: 20, id: 'boundary' }, { ts: 30, id: 'new' }]

  it('rotates the runtime ID and only seeds messages after the boundary', () => {
    const first = inferenceSessionContext('scout', history, nextInferenceSession('a', 20))
    expect(first).toEqual({ sessionId: 'fresh-a-scout', history: [history[2]] })
    const second = inferenceSessionContext('scout', history, nextInferenceSession('b', 30))
    expect(second).toEqual({ sessionId: 'fresh-b-scout', history: [] })
    expect(inferenceSessionContext('scout', history, null)).toEqual({ sessionId: 'scout', history })
  })

  it('describes the configured cloud bridge without inventing an upstream model', () => {
    expect(configuredInferenceDescription('zero-retention', 'knapsack', 'knapsack-local/default'))
      .toMatch(/ZDR.*Knapsack cloud.*does not identify/)
    expect(configuredInferenceDescription('normal', 'knapsack', 'knapsack-local/default')).toContain('Knapsack cloud')
    expect(configuredInferenceDescription('local-only', 'knapsack', 'knapsack-local/default')).toContain('Cloud inference is blocked')
  })

  it('distinguishes a local provider from the chosen ZDR policy', () => {
    expect(configuredInferenceDescription('zero-retention', 'ollama', 'ollama/qwen3.5:35b')).toContain('configured on-device')
    expect(configuredInferenceDescription('local-only', 'ollama', 'ollama/qwen3.5:35b')).toContain('blocks cloud fallback')
  })

  it('answers exact model questions without consuming a model turn', () => {
    expect(isInferenceQuestion('What model are you using?')).toBe(true)
    expect(isInferenceQuestion('Which AI model are you running on?')).toBe(true)
    expect(isInferenceQuestion('What model are you using for my meeting notes?')).toBe(false)
  })
})

it('remembers a route only if native policy still lists it as eligible', () => {
 const local = { provider: 'ollama' }
 const hosted = { provider: 'knapsack' }
 expect(candidatesWithPreferredProvider([local, hosted], 'knapsack')).toEqual([hosted, local])
 expect(candidatesWithPreferredProvider([local], 'knapsack')).toEqual([local])
})

it('puts the nonce before a long base so gateway truncation cannot restore the previous session', () => {
  const base = 'long-session-'.repeat(32)
  const a = inferenceSessionContext(base, [], nextInferenceSession('first', 10)).sessionId.slice(0, 128)
  const b = inferenceSessionContext(base, [], nextInferenceSession('second', 10)).sessionId.slice(0, 128)
  expect(a).not.toBe(b)
})


describe('capability questions and gateway diagnostics', () => {
  it.each(['Do you have internet access?', 'Can you browse the web?', 'Can you go online?'])(
    'answers the exact capability question locally: %s',
    text => expect(isWebCapabilityQuestion(text)).toBe(true),
  )
  it.each(['Do you have internet access? Compare these releases online.', 'Can you search the web for benchmarks?', 'Please browse the web'])(
    'does not intercept a real task: %s',
    text => expect(isWebCapabilityQuestion(text)).toBe(false),
  )
  it('separates inference policy from browser availability and does not claim a live lookup', () => {
    expect(webCapabilityDescription('local-only', true)).toMatch(/local and blocks cloud fallback.*Web access is separate.*reports that it’s ready.*No web request/)
    expect(webCapabilityDescription('zero-retention', false)).toMatch(/ZDR.*isn’t reporting ready/)
    expect(webCapabilityDescription('normal')).toMatch(/Privacy Off.*haven’t checked/)
  })
  it('recognizes the raw overflow envelope without classifying ordinary explanations', () => {
    expect(isGatewayContextOverflowReply('Context overflow: prompt too large for the model. Try /reset.')).toBe(true)
    expect(isGatewayContextOverflowReply('Prompt is too large for this model.')).toBe(true)
    expect(isGatewayContextOverflowReply('The term context overflow is used for a model limit.')).toBe(false)
  })
})
