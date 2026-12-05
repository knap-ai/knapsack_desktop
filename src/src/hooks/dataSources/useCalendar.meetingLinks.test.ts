import { describe, expect, it, vi } from 'vitest'

import { getEventUrl } from 'src/utils/meetingUtils'
import { serializeCalendarEventToMeeting, type CalendarEvents } from './useCalendar'

vi.mock('src/utils/data_fetch', () => ({ getCalendarEvents: vi.fn() }))
vi.mock('src/utils/KNAnalytics', () => ({ default: { trackEvent: vi.fn() } }))

const fixture: CalendarEvents = {
  id: 1, title: 'Test meeting', description: '', location: '', start: 100, end: 200,
  attendees_json: '[]', creator_email: 'organizer@example.invalid', google_meet_url: '',
  event_id: 'test', calendar_account_email: 'user@example.invalid',
}

describe('serialized calendar event join link', () => {
  it('opens modern Teams links embedded in the invite and preserves query keys', () => {
    const meeting = serializeCalendarEventToMeeting({ ...fixture, description:
      '<a href="https://teams.cloud.microsoft/meet/123?p=abc&amp;t=x">Join</a>' })
    expect(meeting.meeting_platform).toBe('teams')
    expect(getEventUrl(meeting)).toBe('https://teams.cloud.microsoft/meet/123?p=abc&t=x')
  })

  it('finds a Meet video URL in location when a structured link is missing', () => {
    const meeting = serializeCalendarEventToMeeting({ ...fixture,
      location: 'Meeting (https://meet.google.com/abc-defg-hij)',
      description: 'Alternate https://zoom.us/j/123456789',
    })
    expect(getEventUrl(meeting)).toBe('https://meet.google.com/abc-defg-hij')
  })

  it('does not confuse a non-meeting or lookalike URL for a join destination', () => {
    const meeting = serializeCalendarEventToMeeting({ ...fixture,
      description: 'https://teams.cloud.microsoft.example.invalid/meet/123 https://zoom.us/signin https://meet.google.com/',
    })
    expect(getEventUrl(meeting)).toBeUndefined()
  })

  it('does not let malformed or partially missing attendee cache hide a valid event', () => {
    const google_meet_url = 'https://meet.google.com/abc-defg-hij'
    expect(getEventUrl(serializeCalendarEventToMeeting({ ...fixture, google_meet_url, attendees_json: '{' }))).toBe(google_meet_url)
    const event = serializeCalendarEventToMeeting({ ...fixture, attendees_json: '[null, {"email":"a@example.invalid"}]' })
    expect(event.participants).toEqual([{ name: '', email: 'a@example.invalid' }])
  })

  it('uses the structured invite URL before any prose candidate', () => {
    const google_meet_url = 'https://calls.example.invalid/fictional'
    expect(getEventUrl(serializeCalendarEventToMeeting({ ...fixture, google_meet_url,
      description: 'https://teams.cloud.microsoft/meet/123',
    }))).toBe(google_meet_url)
  })
})
