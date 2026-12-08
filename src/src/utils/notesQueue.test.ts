import { afterEach, describe, expect, it, vi } from 'vitest'
import { enqueueCompletion, nextCompletion, NotesGeneration } from './notesGeneration'

describe('meeting notes scheduling', () => {
  afterEach(() => vi.useRealTimers())

  it('runs pending notes in order before newer background jobs without sending cancelled work', () => {
    const cancelled = new AbortController()
    const a = { id: 'notes A', diagnosticKind: 'notes' }
    const b = { id: 'notes B', diagnosticKind: 'notes' }
    const c = { id: 'expired', diagnosticKind: 'notes', signal: cancelled.signal }
    const d = { id: 'brief', diagnosticKind: 'brief' }
    const e = { id: 'newer brief', diagnosticKind: 'brief' }
    const pending = [c, a, d, b, e].reduce<typeof a[]>((q, item) => enqueueCompletion(q, item), [])
    cancelled.abort()
    expect(nextCompletion(pending)).toBe(a)
    expect(nextCompletion(pending.filter(item => item !== a))).toBe(b)
    expect(nextCompletion(pending.filter(item => item !== a && item !== b))).toBe(e)
  })

  it('gives a job queued for nearly three minutes a full writing budget', () => {
    vi.useFakeTimers()
    const job = new NotesGeneration(901)
    try {
      vi.advanceTimersByTime(29000)
      job.enterQueue()
      vi.advanceTimersByTime(179000)
      job.startWriting()
      vi.advanceTimersByTime(179999)
      expect(job.signal.aborted).toBe(false)
      vi.advanceTimersByTime(1)
      expect(job.signal.reason.message).toContain('Writing notes timed out.')
    } finally { job.finish() }
  })

  it('expires a stuck queue and cannot restart an aborted request', () => {
    vi.useFakeTimers()
    const job = new NotesGeneration(902)
    try {
      job.enterQueue()
      vi.advanceTimersByTime(180000)
      expect(job.signal.reason.message).toContain('Waiting for the AI queue timed out.')
      expect(() => job.startWriting()).toThrow('Waiting for the AI queue timed out')
    } finally { job.finish() }
  })
  it('does not extend the writing budget or claim loss when a save is unconfirmed', () => {
    vi.useFakeTimers()
    const job = new NotesGeneration(903)
    try {
      job.enterQueue()
      job.startWriting()
      vi.advanceTimersByTime(179999)
      job.startSaving()
      vi.advanceTimersByTime(1)
      expect(job.signal.reason.message).toContain('Saving notes timed out before Knapsack could confirm the save')
    } finally { job.finish() }
  })
})
