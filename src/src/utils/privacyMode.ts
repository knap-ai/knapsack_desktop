import { selectPrivacyProvider } from './privacyProviderSelection'
import * as Sentry from '@sentry/react'

import { invoke } from '@tauri-apps/api/tauri'

import KNAnalytics from './KNAnalytics'

export type PrivacyModeStatus = {
  enabled: boolean
  policy_version: number
  inference: 'local-only' | 'zero-retention' | 'normal'
  selected_mode?: 'local-only' | 'zero-retention'
  groq_zdr_confirmed?: boolean
  telemetry: 'disabled' | 'normal'
  provider_selection?: string | null
  manifest_sha256: string
}

let status: PrivacyModeStatus = {
  enabled: true,
  policy_version: 1,
  inference: 'local-only',
  telemetry: 'disabled',
  manifest_sha256: '',
}

let transitionPending = false
function restoreInferenceBoundary(): { id: string; startedAt: number } | null {
  try {
    const key = localStorage.getItem('knap.inference-boundary')
    const saved = key ? JSON.parse(key) : null
    return saved && typeof saved.id === 'string' && /^[\da-f-]{36}$/i.test(saved.id)
      && Number.isFinite(saved.startedAt) && saved.startedAt > 0 ? saved : null
  } catch { return null }
}
let inferenceBoundary = restoreInferenceBoundary()
export const privacyInferenceBoundary = () => inferenceBoundary
export const privacyModeIsChanging = () => transitionPending
export const privacyModeStatus = () => status
export const telemetryAllowed = () => !status.enabled

export async function initializePrivacyMode(): Promise<PrivacyModeStatus> {
  try {
    status = await invoke<PrivacyModeStatus>('get_privacy_mode_status')
  } catch {
    // Fail closed until the native policy can be read.
  }
  KNAnalytics.setPrivacyMode(status.enabled)
  if (status.enabled) Sentry.close()
  window.dispatchEvent(new Event('privacy-mode-changed'))
  return status
}

export async function setPrivacyMode(enabled: boolean, mode?: 'local-only' | 'zero-retention', confirmGroqZdr?: boolean, autoSelect = true, explicitSelection?: () => Promise<string>): Promise<PrivacyModeStatus> {
  if (transitionPending) throw new Error('Privacy settings are already updating.')
  transitionPending = true
  inferenceBoundary = { id: crypto.randomUUID(), startedAt: Date.now() }
  try { localStorage.setItem('knap.inference-boundary', JSON.stringify(inferenceBoundary)) } catch { /* live boundary still applies */ }
  window.dispatchEvent(new Event('privacy-mode-changing'))
  try {
    try {
      const previousProvider = localStorage.getItem('moltbot_active_provider')
      if (previousProvider && status.manifest_sha256) {
        localStorage.setItem(`knap.last-provider.${status.inference}`, previousProvider)
      }
    } catch { /* selection still works without saved preferences */ }
    status = await invoke<PrivacyModeStatus>('set_privacy_mode', { enabled, mode, confirmGroqZdr })
    KNAnalytics.setPrivacyMode(status.enabled)
    if (status.enabled) Sentry.close()
    // Existing listeners stop disallowed work as soon as native policy changes.
    window.dispatchEvent(new Event('privacy-mode-changed'))
    if (explicitSelection) status = { ...status, provider_selection: await explicitSelection() }
    else if (autoSelect) status = { ...status, provider_selection: await selectPrivacyProvider(status.inference) }
    return status
  } finally {
    transitionPending = false
    window.dispatchEvent(new Event('privacy-mode-changed'))
  }
}
