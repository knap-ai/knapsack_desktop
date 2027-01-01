import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { invoke } from '@tauri-apps/api/tauri'
import { selectPrivacyProvider, switchPrivacyInferenceProvider } from './privacyProviderSelection'

vi.mock('@tauri-apps/api/tauri', () => ({ invoke: vi.fn() }))
const fetchMock = vi.fn()
const dispatch = vi.fn()
const prefs = new Map<string, string>()
const local = { provider: 'ollama', model: 'qwen3:0.6b' }
const hosted = { provider: 'knapsack', model: 'auto' }
const alt = { provider: 'trustedrouter', model: 'trustedrouter/zdr' }
const result = (status = 200, body = { success: true }) => ({
  ok: status >= 200 && status < 300, status, json: async () => body,
})
const posted = (i = 0) => JSON.parse(fetchMock.mock.calls[i][1].body)
beforeEach(() => {
  prefs.clear()
  fetchMock.mockReset().mockResolvedValue(result())
  dispatch.mockClear()
  vi.mocked(invoke).mockReset()
  vi.stubGlobal('fetch', fetchMock)
  vi.stubGlobal('window', { dispatchEvent: dispatch })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => prefs.get(key) ?? null,
    setItem: (key: string, value: string) => prefs.set(key, value),
  })
})
afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('privacy provider handoff', () => {
  it('switches to the installed local model in one native operation even from a hosted prior route', async () => {
    vi.mocked(invoke).mockResolvedValue([hosted, local])
    expect(await selectPrivacyProvider('local-only')).toBe('ollama')
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(fetchMock.mock.calls[0][0]).toContain('/ollama/configure')
    expect(posted()).toEqual({ enabled: true, cloud: false, model: local.model, base_url: 'http://127.0.0.1:11434', activate: true })
    expect(prefs.get('moltbot_ollama_model')).toBe(local.model)
    expect(dispatch).toHaveBeenCalledTimes(1)
  })

  it('uses the installed catalog without selecting a cloud-backed model in local-only mode', async () => {
    vi.mocked(invoke).mockResolvedValue([hosted, { provider: 'ollama', model: 'qwen:cloud' }])
    fetchMock.mockResolvedValueOnce({ ok: true, status: 200, json: async () => ({ models: [{ name: 'qwen:cloud' }, { name: local.model }] }) })
    expect(await selectPrivacyProvider('local-only')).toBe('ollama')
    expect(fetchMock.mock.calls[0][0]).toContain('/ollama/models?cloud=false')
    expect(posted(1).model).toBe(local.model)
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('waits past the old timeout for inference readiness without waiting on channels', async () => {
    const timeout = vi.spyOn(AbortSignal, 'timeout')
    vi.mocked(invoke).mockResolvedValue([hosted])
    expect(await selectPrivacyProvider('zero-retention')).toBe('knapsack')
    expect(timeout).toHaveBeenCalledWith(115_000)
    expect(posted()).toEqual({ ...hosted, key: '', inference_only: true })
    expect(prefs.get('moltbot_active_provider')).toBe('knapsack')
  })

  it.each([503, 500])('does not try another provider when the first may have committed (%s)', async status => {
    vi.mocked(invoke).mockResolvedValue([hosted, alt])
    fetchMock.mockResolvedValueOnce(result(status))
    await expect(selectPrivacyProvider('zero-retention')).rejects.toThrow(/did not confirm/)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(dispatch).not.toHaveBeenCalled()
  })

  it('does not silently try a second provider after a timeout', async () => {
    vi.mocked(invoke).mockResolvedValue([hosted, alt])
    fetchMock.mockRejectedValueOnce(new DOMException('Timed out', 'TimeoutError'))
    await expect(selectPrivacyProvider('zero-retention')).rejects.toThrow(/did not confirm/)
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('can use another eligible provider after a definitive rejection', async () => {
    vi.mocked(invoke).mockResolvedValue([hosted, alt])
    fetchMock.mockResolvedValueOnce(result(400))
    expect(await selectPrivacyProvider('zero-retention')).toBe('trustedrouter')
    expect(posted(1).provider).toBe('trustedrouter')
  })

  it('manual selection also uses inference-only readiness', async () => {
    expect(await switchPrivacyInferenceProvider('knapsack', 'auto')).toBe('knapsack')
    expect(posted()).toEqual({ ...hosted, key: '', inference_only: true })
  })
})
