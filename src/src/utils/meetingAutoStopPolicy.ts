// Pure decision policy. Not wired to capture until a trusted provider adapter is available.
// Inputs must come from a verified, local adapter, never page data or a general IPC event.
export type RecordingAttempt = {
  attempt: string
  threadId: number
  conference: string
  localSession: string
}

export type MeetingObservation = {
  binding: RecordingAttempt
  sequence: number
  observedAtMs: number
  status: 'joined' | 'left' | 'unknown'
  // When the verified provider reports that the watched local session ended.
  leftAtMs?: number
}

export type AutoStopState = {
  binding: RecordingAttempt
  sequence: number
  joinedAtMs: number | null
  leftAtMs: number | null
  firstLeftObservedAtMs: number | null
  issued: boolean
}

const MIN_CONFIRMATION_MS = 8_000
const MAX_SAMPLE_AGE_MS = 15_000

function sameAttempt(a: RecordingAttempt, b: RecordingAttempt) {
  return a.attempt === b.attempt && a.threadId === b.threadId &&
    a.conference === b.conference && a.localSession === b.localSession
}

export function newAutoStopState(binding: RecordingAttempt): AutoStopState {
  return {
    binding: { ...binding }, sequence: -1, joinedAtMs: null,
    leftAtMs: null, firstLeftObservedAtMs: null, issued: false,
  }
}

export function observeMeetingForAutoStop(
  state: AutoStopState,
  sample: MeetingObservation,
  active: RecordingAttempt | null,
  nowMs: number,
): { state: AutoStopState; stop: boolean } {
  const ignore = { state, stop: false }
  if (state.issued || !active || !sameAttempt(state.binding, active) ||
      !sameAttempt(state.binding, sample.binding)) return ignore
  if (!Number.isSafeInteger(sample.sequence) || sample.sequence <= state.sequence) return ignore
  const cleared = {
    ...state, sequence: sample.sequence, leftAtMs: null, firstLeftObservedAtMs: null,
  }
  if (!Number.isFinite(nowMs) || !Number.isFinite(sample.observedAtMs) ||
      sample.observedAtMs > nowMs || nowMs - sample.observedAtMs > MAX_SAMPLE_AGE_MS ||
      sample.status === 'unknown') return { state: { ...cleared, joinedAtMs: null }, stop: false }
  if (sample.status === 'joined') {
    return { state: { ...cleared, joinedAtMs: sample.observedAtMs }, stop: false }
  }
  const ended = sample.leftAtMs
  if (state.joinedAtMs === null || ended === undefined || !Number.isFinite(ended) ||
      ended < state.joinedAtMs || ended > sample.observedAtMs) return { state: cleared, stop: false }
  const first = state.leftAtMs === ended ? state.firstLeftObservedAtMs : null
  if (first === null || sample.observedAtMs < first ||
      sample.observedAtMs - first > MAX_SAMPLE_AGE_MS) {
    return { state: { ...cleared, leftAtMs: ended, firstLeftObservedAtMs: sample.observedAtMs }, stop: false }
  }
  if (sample.observedAtMs - first < MIN_CONFIRMATION_MS) {
    return { state: { ...cleared, leftAtMs: ended, firstLeftObservedAtMs: first }, stop: false }
  }
  return { state: { ...cleared, issued: true }, stop: true }
}
