import { afterEach, describe, expect, it, vi } from 'vitest'

import { readyLocalAiModel, recommendLocalModel } from './localModelSetup'

afterEach(() => vi.unstubAllGlobals())

const hardware = (gb: number, platform?: string) => ({
  memory_bytes: gb * 2 ** 30,
  available_memory_bytes: gb * 2 ** 29,
  architecture: 'x86_64',
  cpu: 'Test CPU',
  platform,
})

describe('local model starting point', () => {
  const gib = 2 ** 30
  it.each([15.4, 16, 32, 64])('does not use %s GiB of RAM alone to pick a large Windows model', gb => {
    expect(recommendLocalModel(hardware(gb, 'windows'), '')).toBe('qwen3:0.6b')
  })

  it.each([
    [15.4, 10, 8, 0, 'qwen3:0.6b'],
    [32, 16, 16, 0, 'qwen3:1.7b'],
    [16, 8, 8, 4, 'qwen3:4b'],
    [32, 16, 12, 8, 'qwen3:8b'],
    [32, 6, 16, 8, 'qwen3:0.6b'],
    [32, 16, 4, 0.5, 'qwen3:0.6b'],
  ] as const)('tiers Windows for total %s, free %s, CPU %s and observed offload %s', (total, free, cores, offload, expected) => {
    expect(recommendLocalModel({
      ...hardware(total, 'windows'),
      available_memory_bytes: free * gib,
      logical_cpus: cores,
      observed_accelerated_model_bytes: offload * gib,
    })).toBe(expected)
  })

  it('starts small in the Windows webview before native hardware is loaded', () => {
    expect(recommendLocalModel(null, 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)')).toBe('qwen3:0.6b')
    expect(recommendLocalModel(hardware(15.4), 'Windows NT 10.0')).toBe('qwen3:0.6b')
  })

  it.each([[8, 'qwen3:4b'], [16, 'qwen3:8b'], [32, 'qwen3:14b']] as const)(
    'keeps the existing Mac tier for %s GiB', (gb, model) => {
      expect(recommendLocalModel(hardware(gb, 'macos'), '')).toBe(model)
    },
  )
})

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
