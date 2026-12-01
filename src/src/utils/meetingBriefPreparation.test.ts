// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Meeting } from 'src/hooks/dataSources/useCalendar'
import type { LLMParams } from 'src/App'
import { meetingBriefWarmCandidates, requestMeetingBrief } from './meetingBriefPreparation'
import { briefPublicDomains, fetchBriefPublicSources } from './meetingPublicResearch'
import { PROFILE_CHANGED_EVENT } from './profileScope'

const state = vi.hoisted(() => ({
  owner: { uuid: 'owner', email: 'alice@acme.com' },
  mode: { enabled: false, inference: 'normal' },
}))
vi.mock('./KNLocalStorage', () => ({ KNLocalStorage: { getItem: async () => state.owner } }))
vi.mock('./privacyMode', () => ({ privacyModeStatus: () => state.mode }))
vi.mock('./data_fetch', () => ({
  default: class { getGmailSearchResultsByAddresses() { return Promise.resolve([]) } },
}))
vi.mock('src/api/data_source', () => ({
  getDocumentInfos: async () => [], getDriveDocumentsIds: async () => [], getGoogleDriveFileText: async () => undefined,
}))
vi.mock('./constants', () => ({ KN_API_NOTES: 'http://local/notes', KN_SERVER_HOST: 'http://local' }))

const now = 100_000
const meeting = {
  start: now + 1200, end: now + 3600, event_id: 'event', id: '1', calendar_account_email: 'alice@acme.com',
  title: 'Private subject', description: 'Private agenda',
  participants: [{ name: 'Alice Private', email: 'alice@acme.com' }, { name: 'Bob Private', email: 'bob@example.com' }],
} as Meeting
const searchCalls = () => vi.mocked(fetch).mock.calls.filter(([url]) => String(url).includes('/browser/search?'))
const organizationResults = {
  success: true, provider: 'meeting-prep-ddg',
  results: [{ title: 'Company homepage', url: 'https://www.example.com/overview?tracking=1', snippet: 'Public overview' },
    { title: 'Unrelated', url: 'https://example.com.unrelated.org', snippet: 'not a valid result' }],
}
beforeEach(() => {
  localStorage.clear()
  state.owner = { uuid: 'owner', email: 'alice@acme.com' }
  state.mode = { enabled: false, inference: 'normal' }
  vi.stubGlobal('fetch', vi.fn(async input => ({
    ok: true, json: async () => String(input).includes('/browser/search?') ? organizationResults : {},
  })))
})
afterEach(() => {
  window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT))
  vi.useRealTimers()
  vi.unstubAllGlobals()
})

describe('scheduled meeting brief', () => {
  it('selects only future connected events in the warmup window', () => {
    const expiring = { ...meeting, start: now + 60 }
    const solo = { ...meeting, participants: meeting.participants.slice(0, 1) }
    const foreign = { ...meeting, calendar_account_email: 'other@acme.com' }
    const late = { ...meeting, start: now + 1801 }
    expect(meetingBriefWarmCandidates([expiring, solo, foreign, late, meeting], ['alice@acme.com'], now)).toEqual([meeting])
  })
  it('shares one model call between scheduler and open, then reuses after reopening', async () => {
    const queue = vi.fn((params: LLMParams) => params.messageFinishCallback?.('Finished public brief S1.'))
    const prepared = requestMeetingBrief({ meeting, userEmail: state.owner.email, addToLLMQueue: queue })
    const reordered = { ...meeting, participants: [...meeting.participants].reverse() }
    const opened = requestMeetingBrief({ meeting: reordered, userEmail: state.owner.email, threadId: 9, addToLLMQueue: queue })
    expect(await opened).toEqual(await prepared)
    expect(await requestMeetingBrief({ meeting, userEmail: state.owner.email, threadId: 9, addToLLMQueue: queue })).toMatchObject({
      content: 'Finished public brief S1.', publicSources: [{ title: 'Company homepage', url: 'https://www.example.com/overview' }],
    })
    expect(queue).toHaveBeenCalledTimes(1)
    expect(searchCalls()).toHaveLength(1)
    expect(new URL(String(searchCalls()[0][0])).searchParams.get('q')).toBe('example.com')
    expect(String(searchCalls()[0][0])).not.toMatch(/Alice|Bob|Private|%40/)
  })
  it.each(['local-only', 'zero-retention'])('never searches the public web in %s', async inference => {
    state.mode = { enabled: true, inference }
    const queue = vi.fn((params: LLMParams) => params.messageFinishCallback?.('Local context only.'))
    expect(await requestMeetingBrief({ meeting, userEmail: state.owner.email, addToLLMQueue: queue }))
      .not.toHaveProperty('publicSources')
    expect(searchCalls()).toHaveLength(0)
    expect(vi.mocked(fetch).mock.calls.every(([url]) => !String(url).startsWith('https:') && !String(url).includes('slack-search'))).toBe(true)
  })
  it('does not publish results from an old profile', async () => {
    const queue = vi.fn()
    const stale = requestMeetingBrief({ meeting, userEmail: state.owner.email, addToLLMQueue: queue })
    window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT))
    await expect(stale).rejects.toThrow('account changed')
    expect(queue).not.toHaveBeenCalled()
    expect(searchCalls()).toHaveLength(0)
  })
  it('uses a distinct brief for the same recurring event at a different time', async () => {
    const queue = vi.fn((params: LLMParams) => params.messageFinishCallback?.('Finished brief.'))
    await requestMeetingBrief({ meeting, userEmail: state.owner.email, addToLLMQueue: queue })
    await requestMeetingBrief({ meeting: { ...meeting, start: meeting.start + 86400 }, userEmail: state.owner.email, addToLLMQueue: queue })
    expect(queue).toHaveBeenCalledTimes(2)
  })
})

describe('background public evidence', () => {
  it('excludes internal, consumer, malformed and unqualified candidates', () => {
    expect(briefPublicDomains(['gmail.com', 'example.com', 'MY-ORG.ai', 'alice@hidden.io', 'acme.com', 'only.local', 'foo.bar.com', 'xxx.onion'], ['alice@mail.acme.com'])).toEqual(['example.com', 'my-org.ai'])
  })
  it('bounds an unresponsive provider', async () => {
    vi.useFakeTimers()
    const never = vi.fn(() => new Promise<Response>(() => {}))
    const result = fetchBriefPublicSources(['example.com'], new AbortController().signal, never as typeof fetch)
    await vi.advanceTimersByTimeAsync(4000)
    expect(await result).toEqual([])
  })
  it('does not consume a result from the existing browser or Google fallback', async () => {
    const fetcher = vi.fn(async () => ({ ok: true, json: async () => ({ ...organizationResults, provider: 'browser' }) }))
    expect(await fetchBriefPublicSources(['example.com'], new AbortController().signal, fetcher as unknown as typeof fetch)).toEqual([])
  })
})
