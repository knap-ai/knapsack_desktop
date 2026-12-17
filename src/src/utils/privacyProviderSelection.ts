import { invoke } from '@tauri-apps/api/tauri'
import { candidatesWithPreferredProvider } from './inferenceSession'
import { isLocalModelTag } from './localModelSetup'

const BASE = 'http://127.0.0.1:8897'
const LOOKUP_TIMEOUT_MS = 30_000
// The native inference-only switch allows up to 90 seconds for a cold gateway.
const SWITCH_TIMEOUT_MS = 115_000

class ProviderSwitchUnconfirmed extends Error {
  constructor() {
    super('Privacy was saved, but the provider did not confirm the switch. Check the selected provider before retrying.')
  }
}

async function api(path: string, body?: object, timeoutMs = LOOKUP_TIMEOUT_MS) {
  let response: Response
  try {
    response = await fetch(BASE + path, {
      ...(body ? { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) } : {}),
      signal: AbortSignal.timeout(timeoutMs),
    })
  } catch (error) {
    if (body) throw new ProviderSwitchUnconfirmed()
    throw error
  }
  // The server may already have saved a selection before reporting a readiness failure.
  if (body && (response.status >= 500 || response.status === 408)) throw new ProviderSwitchUnconfirmed()
  if (!response.ok) throw new Error('This AI provider could not be selected.')
  let result
  try {
    result = await response.json()
  } catch (error) {
    if (body) throw new ProviderSwitchUnconfirmed()
    throw error
  }
  if (body && result?.success === false) throw new Error('This AI provider could not be selected.')
  if (body && result?.success !== true) throw new ProviderSwitchUnconfirmed()
  return result
}

function rememberProvider(provider: string, model?: string) {
  try {
    localStorage.setItem('moltbot_active_provider', provider)
    if (provider === 'ollama' && model) localStorage.setItem('moltbot_ollama_model', model)
  } catch { /* Native selection is already committed. */ }
  window.dispatchEvent(new Event('provider-settings-changed'))
  return provider
}

export async function switchPrivacyInferenceProvider(provider: string, model: string) {
  await api('/api/clawd/service/set-api-key', { provider, model, key: '', inference_only: true }, SWITCH_TIMEOUT_MS)
  return rememberProvider(provider, model)
}

export async function selectPrivacyProvider(inference: string): Promise<string | null> {
  if (import.meta.env.VITE_KNAPSACK_LOCAL_QA_SAFE === '1') return null
  const candidates = await invoke<Array<{ provider: string; model: string }>>('privacy_provider_candidates')
  const eligible = inference === 'local-only'
    ? candidates.filter(c => c.provider === 'ollama' && isLocalModelTag(c.model))
    : candidates
  if (inference === 'local-only' && eligible.length === 0) {
    try {
      const catalog = await api('/api/knapsack/ollama/models?cloud=false')
      for (const item of catalog.models || []) {
        if (typeof item.name === 'string' && isLocalModelTag(item.name)) eligible.push({ provider: 'ollama', model: item.name })
      }
    } catch { /* Setup UI offers installation/download when Ollama is absent. */ }
  }
  let preferred: string | null = null
  try { preferred = localStorage.getItem(`knap.last-provider.${inference}`) } catch { /* Use normal ordering. */ }
  for (const candidate of candidatesWithPreferredProvider(eligible, preferred)) {
    try {
      if (inference === 'local-only') {
        // Configure and activate in one native operation. A second provider
        // switch would restart the same gateway again and race its warmup.
        await api('/api/knapsack/ollama/configure', {
          enabled: true, cloud: false, model: candidate.model, base_url: 'http://127.0.0.1:11434', activate: true,
        }, SWITCH_TIMEOUT_MS)
        return rememberProvider('ollama', candidate.model)
      }
      return await switchPrivacyInferenceProvider(candidate.provider, candidate.model)
    } catch (error) {
      // Do not switch to another provider if the previous request may have committed.
      if (error instanceof ProviderSwitchUnconfirmed) throw error
    }
  }
  return null
}
