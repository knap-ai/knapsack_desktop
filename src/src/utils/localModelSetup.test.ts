import { afterEach, describe, expect, it, vi } from 'vitest'

import { readyLocalAiModel } from './localModelSetup'

afterEach(() => vi.unstubAllGlobals())

function mockState(running = true, model = 'qwen3.5:35b', installed = ['qwen3.5:35b'], cloud = false) {
  vi.stubGlobal('fetch', vi.fn(async (url: string) => ({
    ok: true,
    json: async () => url.includes('api-key-status')
      ? { ollama_enabled: true, ollama_cloud_enabled: cloud, ollama_model: model }
      : url.includes('/status') ? { running } : { models: installed.map(name => ({ name })) },
  })))
}

describe('confirmed On-device route', () => {
  it('returns exactly the ready installed model', async () => {
    mockState()
    expect(await readyLocalAiModel()).toBe('qwen3.5:35b')
  })

  it('rejects stopped, absent and hosted models without choosing a cloud fallback', async () => {
    mockState(false)
    expect(await readyLocalAiModel()).toBeNull()
    mockState(true, 'qwen3.5:35b', [])
    expect(await readyLocalAiModel()).toBeNull()
    mockState(true, 'gpt-oss:cloud', ['gpt-oss:cloud'])
    expect(await readyLocalAiModel()).toBeNull()
    mockState(true, 'qwen3.5:35b', ['qwen3.5:35b'], true)
    expect(await readyLocalAiModel()).toBeNull()
  })
})
