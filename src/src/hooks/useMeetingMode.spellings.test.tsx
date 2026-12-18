// @vitest-environment jsdom
import { act, renderHook, waitFor } from '@testing-library/react'
import type { Meeting } from 'src/hooks/dataSources/useCalendar'
import { NameCorrection, writeCorrections } from 'src/utils/nameCorrections'
import { beforeEach, expect, it, vi } from 'vitest'

import { useMeetingSynthesis } from './useMeetingMode'

vi.mock('src/api/transcripts', () => ({
  getTranscript: vi.fn(async () => ({ content: 'Me: Knapsak met Jhon.\nThem: I own pricing.' })),
  deleteTranscript: vi.fn(),
}))
vi.mock('src/utils/KNLocalStorage', () => ({
  KNLocalStorage: {
    getItem: vi.fn(async (key: string) =>
      key === 'KN_PROFILE' ? { uuid: 'synthetic-user' } : null,
    ),
  },
}))
vi.mock('src/utils/settings', () => ({
  shouldSaveTranscript: vi.fn(async () => true),
  isSharingEnabled: vi.fn(async () => false),
}))
vi.mock('src/utils/KNAnalytics', () => ({ default: { trackEvent: vi.fn() } }))
vi.mock('src/utils/errorHandling', () => ({ logError: vi.fn() }))
const correction: NameCorrection = {
  from: 'Knapsak',
  to: 'Knapsack',
  enabled: true,
  source: 'explicit',
  createdAt: 1,
}
const template = {
  key: 'synthetic',
  title: 'Synthetic',
  prompt: 'Synthetic template',
  user_facing_description: '',
}
beforeEach(() => {
  localStorage.clear()
  vi.stubGlobal(
    'fetch',
    vi.fn(() => {
      throw new Error('No network expected')
    }),
  )
})
it('adds relevant confirmed spellings and first-name attribution on synthesis and regeneration, without changing transcript input', async () => {
  writeCorrections('synthetic-user', [correction])
  const queue = vi.fn()
  const h = renderHook(() =>
    useMeetingSynthesis(null, queue, vi.fn(), template, {
      name: 'Élodie Smith',
      email: 'elodie@example.invalid',
    }),
  )
  let result: Promise<void>
  act(() => {
    result = h.result.current.synthesizeContent(42, '', undefined).catch(() => {})
  })
  await waitFor(() => expect(queue).toHaveBeenCalledOnce())
  const first = queue.mock.calls[0][0]
  expect(first.prompt).toContain('"preferred":"Knapsack"')
  expect(first.prompt).toContain('verified first name "Élodie"')
  expect(first.prompt).toContain('Do not mechanically replace pronouns')
  expect(first.additionalDocuments[0].content).toBe('Local microphone: Knapsak met Jhon.\nRemote/system audio: I own pricing.')
  expect(first.prompt).toContain('first-person commitment must not be assigned to the signed-in user')
  await act(async () => {
    writeCorrections('synthetic-user', [])
    await result!
  })
  expect(first.signal.aborted).toBe(true)
  act(() => {
    result = h.result.current.synthesizeContent(42, '', undefined).catch(() => {})
  })
  await waitFor(() => expect(queue).toHaveBeenCalledTimes(2))
  expect(queue.mock.calls[1][0].prompt).not.toContain('"preferred":"Knapsack"')
  expect(queue.mock.calls[1][0].prompt).toContain('verified first name "Élodie"')
  await act(async () => {
    writeCorrections('synthetic-user', [])
    await result!
  })
  expect(fetch).not.toHaveBeenCalled()
  h.unmount()
})
it('does not reuse another user’s memory or invent a missing first name', async () => {
  writeCorrections('another-user', [correction])
  const queue = vi.fn()
  const h = renderHook(() => useMeetingSynthesis(null, queue, vi.fn(), template))
  let result: Promise<void>
  act(() => {
    result = h.result.current.synthesizeContent(43, '', undefined).catch(() => {})
  })
  await waitFor(() => expect(queue).toHaveBeenCalledOnce())
  expect(queue.mock.calls[0][0].prompt).not.toContain('"preferred":"Knapsack"')
  expect(queue.mock.calls[0][0].prompt).toContain('verified first name null')
  await act(async () => {
    writeCorrections('synthetic-user', [])
    await result!
  })
  h.unmount()
})

it('uses structured calendar spellings without rewriting the source or trusting email domains alone', async () => {
  const queue = vi.fn()
  const h = renderHook(() => useMeetingSynthesis(null, queue, vi.fn(), template))
  const meeting: Meeting = {
    id: '44', event_id: 'synthetic-calendar', calendar_account_email: 'me@example.invalid',
    meeting_platform: 'unknown', teams_url: '', zoom_url: '', google_meet_url: '',
    description: '', start: 100, end: 200, location: '', hasEnded: true,
    title: 'Partner sync: ExampleCo',
    participants: [{ name: 'John', email: 'speaker@exampleco.invalid' }],
    getReadableFormat: () => { throw new Error('Unstructured calendar text should not be used') },
  }
  let result: Promise<void>
  act(() => { result = h.result.current.synthesizeContent(44, '', meeting).catch(() => {}) })
  await waitFor(() => expect(queue).toHaveBeenCalledOnce())
  const request = queue.mock.calls[0][0]
  expect(request.prompt).toContain('"title":"Partner sync: ExampleCo"')
  expect(request.prompt).toContain('"name":"John","email":"speaker@exampleco.invalid"')
  expect(request.prompt).toContain('prefer the spelling in the meeting title')
  expect(request.prompt).toContain('cannot establish a company name, employer, or role on its own')
  expect(request.prompt).toContain('Confirmed user corrections take precedence')
  expect(request.additionalDocuments[0].content).toContain('Knapsak met Jhon')
  expect(request.additionalDocuments[0].content).not.toContain('exampleco.invalid')
  await act(async () => { writeCorrections('synthetic-user', []); await result! })
  expect(fetch).not.toHaveBeenCalled()
  h.unmount()
})
