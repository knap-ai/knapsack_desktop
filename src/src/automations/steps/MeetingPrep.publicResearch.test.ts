import { afterEach, describe, expect, it, vi } from 'vitest'
import MeetingPrep from './MeetingPrep'

const controls = vi.hoisted(() => ({
  privacy: { enabled: false, inference: 'normal' },
  meeting: { title: 'Synthetic private appointment', participants: [{ email: 'external@public-example.org' }, { email: 'friend@gmail.com' }], start: 123, calendar_account_email: 'owner@my-owner.org' },
}))
vi.mock('../automation', () => ({
  AutomationDataSources: { GOOGLE_CALENDAR: 'calendar', GMAIL: 'gmail' },
  AutomationTrigger: { CLICK: 'click' },
}))
vi.mock('src/utils/privacyMode', () => ({ privacyModeStatus: () => controls.privacy }))
vi.mock('src/utils/data_fetch', () => ({
  default: class { async getCalendarEvent() { return controls.meeting } },
}))
vi.mock('src/api/data_source', () => ({
  getDriveDocumentsIds: vi.fn(async () => []),
  getDocumentInfos: vi.fn(async () => [{ documentId: 9 }]),
}))
const run = async (fetchMock: ReturnType<typeof vi.fn>) => {
  vi.stubGlobal('fetch', fetchMock)
  const legacy = vi.fn(async () => { throw Error('legacy web endpoint must not be called') })
  const complete = vi.fn(async (_args: any) => {})
  await new MeetingPrep().execute({ userEmail: 'owner@my-owner.org', event_id: 1 }, {
    getIsAutomationReadyPolling: vi.fn(async () => {}),
    dataFetcher: { getGmailSearchResultsByAddresses: async () => [] } as any,
    submitWebSearch: legacy,
    handleChatbotAutomationRun: complete,
  })
  expect(legacy).not.toHaveBeenCalled()
  expect(complete).toHaveBeenCalledOnce()
  return complete.mock.calls[0][0]
}
afterEach(() => { controls.privacy = { enabled: false, inference: 'normal' }; vi.unstubAllGlobals() })
describe('legacy meeting prep public research', () => {
  it('uses only a public company domain and keeps private text out of the request', async () => {
    const lookup = vi.fn(async (_url: string) => new Response(JSON.stringify({ success: true, provider: 'meeting-prep-ddg', results: [
      { title: 'Company', url: 'https://public-example.org/company?tracking=1', snippet: 'Public snippet' },
      { title: 'Wrong domain', url: 'https://other-example.org/company', snippet: 'Not relevant' },
    ] })))
    const inputs = await run(lookup)
    expect(lookup).toHaveBeenCalledOnce()
    const url = new URL(String(lookup.mock.calls[0]?.[0]))
    expect(url.origin).toBe('http://127.0.0.1:8897')
    expect([...url.searchParams]).toEqual([['q','public-example.org'],['count','2'],['meeting_prep','true']])
    expect(inputs.additionalDocuments).toHaveLength(1)
    expect(inputs.additionalDocuments[0].content).toContain('https://public-example.org/company')
    expect(inputs.additionalDocuments[0].content).not.toContain('tracking')
  })
  it('continues generating with local context when public search rejects', async () => {
    const result = await run(vi.fn(async () => new Response(null, { status: 401 })))
    expect(result.documents).toEqual([9])
    expect(result.additionalDocuments).toEqual([])
  })
  it.each(['local-only','zero-retention'])('does not request public sources in %s mode', async inference => {
    controls.privacy = { enabled: true, inference }
    const lookup = vi.fn()
    expect((await run(lookup)).additionalDocuments).toEqual([])
    expect(lookup).not.toHaveBeenCalled()
  })
})
