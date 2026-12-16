// Fixture adapter. Do not connect this to capture until provider DOM contracts
// are verified in supported browsers. Trust comes from the extension/native
// sender binding, not from a URL or a boolean supplied by a page.
import type { MeetingObservation, RecordingAttempt } from './meetingAutoStopPolicy'

export type BrowserMeetingProvider = 'meet' | 'zoom' | 'teams'
export type Surface = {
  provider: BrowserMeetingProvider
  origin: string
  tabId: number
  documentId: string
}
type Signal = Surface & {
  now: number
  // Opaque identity proven independently by the provider adapter for this sample.
  conference: string | null
  phase: 'joined' | 'leave-activated' | 'post-call' | 'rejoining' | 'unknown'
  // Only set by the trusted extension on native click/keyboard activation of
  // the provider's exact confirmed Leave control (not a menu opener).
  trustedActivation?: boolean
}

export function meetingProvider(url: string): BrowserMeetingProvider | undefined {
  try {
    const parsed = new URL(url)
    if (parsed.protocol !== 'https:' || parsed.port || parsed.username || parsed.password) return
    switch (parsed.hostname) {
      case 'meet.google.com': return 'meet'
      case 'zoom.us':
      case 'app.zoom.us': return 'zoom'
      case 'teams.microsoft.com':
      case 'teams.live.com':
      case 'teams.cloud.microsoft': return 'teams'
    }
  } catch { /* Unsupported surface. */ }
}

export function browserDepartureObserver(surface: Readonly<Surface>, attempt: Readonly<RecordingAttempt>) {
  const bound = { ...surface }
  const binding = { ...attempt }
  let joined = false
  let clicked: number | null = null
  let left: number | null = null
  let sequence = 0
  let latest = -Infinity
  const validOrigin = meetingProvider(bound.origin) === bound.provider && new URL(bound.origin).origin === bound.origin
  return (signal: Signal): MeetingObservation | undefined => {
    if (!validOrigin || signal.provider !== bound.provider || signal.origin !== bound.origin ||
        signal.tabId !== bound.tabId || signal.documentId !== bound.documentId ||
        !Number.isFinite(signal.now) || signal.now <= latest) return
    latest = signal.now
    const sample = (status: MeetingObservation['status'], leftAtMs?: number): MeetingObservation => ({
      status, binding: { ...binding }, sequence: ++sequence, observedAtMs: signal.now, leftAtMs,
    })
    const reset = () => {
      joined = false; clicked = null; left = null
      return sample('unknown')
    }
    if (signal.conference !== binding.conference || signal.phase === 'rejoining') return reset()
    if (signal.phase === 'joined') {
      // The app may still show the call while a valid leave click settles.
      if (left !== null || (clicked !== null && signal.now - clicked > 5_000)) clicked = null
      joined = true; left = null
      return sample('joined')
    }
    if (signal.phase === 'leave-activated') {
      if (joined && left === null && signal.trustedActivation) clicked = signal.now
      return
    }
    if (signal.phase !== 'post-call' || !joined || clicked === null) return reset()
    if (left === null) {
      if (signal.now - clicked > 5_000) return reset()
      left = signal.now
    }
    return sample('left', left)
  }
}
