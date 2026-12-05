import { useCallback, useEffect, useState } from 'react'

import { getCalendarEvents } from 'src/utils/data_fetch'
import KNAnalytics from 'src/utils/KNAnalytics'
import { calendarVideoLinkFromText, verifiedCalendarVideoUrl } from 'src/utils/meetingUtils'

export interface Meeting {
  meeting_platform: string
  teams_url: string
  zoom_url: string
  id: string
  title: string
  description: string
  start: number
  end: number
  location: string
  participants: { name: string; email: string }[]
  google_meet_url: string
  hasEnded: boolean
  event_id: string
  calendar_account_email: string

  /**
   * Returns a readable string representation of the meeting
   * with title and participants (names and emails)
   */
  getReadableFormat(): string
}

export interface CalendarEvents {
  id: number
  title: string
  description: string
  start: number
  location: string
  attendees_json: string
  end: number
  creator_email: string
  google_meet_url: string
  event_id: string
  calendar_account_email: string
}

export const serializeCalendarEventToMeeting = (event: CalendarEvents): Meeting => {
  let participants: Meeting['participants'] = []
  try {
    const parsed: unknown = JSON.parse(event.attendees_json)
    if (Array.isArray(parsed)) participants = parsed.flatMap(attendee =>
      attendee && typeof attendee.email === 'string'
        ? [{ name: typeof attendee.name === 'string' ? attendee.name : '', email: attendee.email }]
        : [],
    )
  } catch {
    // A malformed or stale attendee cache must not hide an otherwise valid event.
  }

  const conference = verifiedCalendarVideoUrl(event.google_meet_url)
  const fallback = conference ? undefined : calendarVideoLinkFromText(event.location) ?? calendarVideoLinkFromText(event.description)
  const meetingPlatform = conference ? 'google_meet' : fallback?.platform ?? 'unknown'

  const meeting: Meeting = {
    id: event.id.toString(),
    title: event.title,
    description: event.description,
    start: event.start,
    end: event.end,
    location: event.location,
    participants,
    google_meet_url: conference ?? (fallback?.platform === 'google_meet' ? fallback.url : ''),
    teams_url: fallback?.platform === 'teams' ? fallback.url : '',
    zoom_url: fallback?.platform === 'zoom' ? fallback.url : '',
    meeting_platform: meetingPlatform,
    hasEnded: false,
    event_id: event.event_id,
    calendar_account_email: event.calendar_account_email || '',
    getReadableFormat: function () {
      const participantsText = this.participants
        .map(p => `${p.name || ' '} (${p.email})`)
        .join('\n')

      return `Meeting Title: ${this.title}\n\nParticipants:\n${participantsText}`
    },
  }

  return meeting
}
const useCalendar = () => {
  const [meetings, setMeetings] = useState<Record<string, Meeting>>({})
  const ONE_WEEK_IN_MILLIS = 1000 * 60 * 60 * 24 * 7
  const TWO_WEEKS_IN_MILLIS = 1000 * 60 * 60 * 24 * 16


  const updateMeetingStatuses = useCallback((currentTime: number) => {
    setMeetings(prevMeetings => {
      const updatedMeetings = { ...prevMeetings }
      Object.keys(updatedMeetings).forEach(id => {
        updatedMeetings[id] = {
          ...updatedMeetings[id],
          hasEnded: currentTime >= updatedMeetings[id].end,
        }
      })
      return updatedMeetings
    })
    checkAndTrackEndingMeetings(currentTime)
  }, [])

  const checkAndTrackEndingMeetings = useCallback(
    (currentTime: number) => {
      Object.values(meetings).forEach(meeting => {
        const timeUntilEnd = meeting.end - currentTime
        if (timeUntilEnd > 0 && timeUntilEnd <= 60) {
          // Meeting ending within the next minute
          KNAnalytics.trackEvent('Meeting Ending', {
            meetingId: meeting.id,
          })
        }
      })
    },
    [meetings],
  )

  const getFutureMeetings = useCallback(
    () =>
      getCalendarEvents(
        Math.floor((new Date().getTime() - TWO_WEEKS_IN_MILLIS) / 1000),
        Math.floor((new Date().getTime() + ONE_WEEK_IN_MILLIS) / 1000),
      ),
    [TWO_WEEKS_IN_MILLIS, ONE_WEEK_IN_MILLIS],
  )

  const syncMeetings = useCallback(async () => {
    const meetings = await getFutureMeetings()
    const currentTime = Date.now() / 1000
    const updatedMeetings = meetings.reduce(
      (acc: Record<string, Meeting>, meeting: CalendarEvents) => {
        const serializedMeeting = serializeCalendarEventToMeeting(meeting)
        // Deduplicate by title+start so the same meeting synced from multiple
        // accounts (different event_ids) only appears once.
        const dedupeKey = `${meeting.title}_${meeting.start}`
        if (!acc[dedupeKey]) {
          acc[dedupeKey] = {
            ...serializedMeeting,
            end: meeting.end,
            hasEnded: currentTime >= meeting.end,
            getReadableFormat: serializedMeeting.getReadableFormat,
          }
        }
        return acc
      },
      {},
    )
    setMeetings(updatedMeetings)
    return updatedMeetings
  }, [getFutureMeetings])

  useEffect(() => {
    syncMeetings()
  }, [])

  return {
    meetings,
    syncMeetings,
    updateMeetingStatuses,
  }
}

export default useCalendar
