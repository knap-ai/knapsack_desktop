// @vitest-environment jsdom
import { act, cleanup, renderHook } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { useScheduledMeetingBriefs } from './useScheduledMeetingBriefs'
import { requestMeetingBrief } from 'src/utils/meetingBriefPreparation'

vi.mock('src/pages/onboarding', () => ({ getHasOnboarded: async () => true }))
vi.mock('src/utils/meetingBriefPreparation', async importOriginal => ({
  ...(await importOriginal<typeof import('src/utils/meetingBriefPreparation')>()),
  requestMeetingBrief: vi.fn(async () => ({ content: 'Prepared', sources: ['Calendar'], savedAt: Date.now() })),
}))

const initialTime = 1_000_000_000_000
const owner = 'alice@example.com'
function stub(paused = false) {
  const now = initialTime / 1000
  const event = { event_id: '1', start: now + 31 * 60, end: now + 60 * 60, title: 'Synthetic meeting',
    calendar_account_email: owner, participants: [{ email: owner }, { email: 'bob@public.org' }],
  }
  return {
    userEmail: owner, userEmails: [owner], userName: 'Alice', paused, addToLLMQueue: vi.fn(),
    feedContent: { upcoming: [{ calendarEvent: event }] } as unknown as Parameters<typeof useScheduledMeetingBriefs>[0]['feedContent'],
  }
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(initialTime)
  vi.mocked(requestMeetingBrief).mockClear()
})
afterEach(() => { cleanup(); vi.useRealTimers() })

it('warms the occurrence once when the active desktop reaches the 30 minute window', async () => {
  renderHook(() => useScheduledMeetingBriefs(stub()))
  await act(async () => { await vi.advanceTimersByTimeAsync(59_999) })
  expect(requestMeetingBrief).not.toHaveBeenCalled()
  await act(async () => { await vi.advanceTimersByTimeAsync(1) })
  expect(requestMeetingBrief).toHaveBeenCalledTimes(1)
  await act(async () => { await vi.advanceTimersByTimeAsync(3 * 60_000) })
  expect(requestMeetingBrief).toHaveBeenCalledTimes(1)
})

it('waits instead of starting background work while recording', async () => {
  const { rerender } = renderHook(({ paused }) => useScheduledMeetingBriefs(stub(paused)), { initialProps: { paused: true } })
  await act(async () => { await vi.advanceTimersByTimeAsync(2 * 60_000) })
  expect(requestMeetingBrief).not.toHaveBeenCalled()
  rerender({ paused: false })
  await act(async () => { await vi.advanceTimersByTimeAsync(60_000) })
  expect(requestMeetingBrief).toHaveBeenCalledTimes(1)
})
