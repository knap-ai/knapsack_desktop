import { useEffect, useRef } from 'react'
import type { LLMParams } from 'src/App'
import type { IFeed } from 'src/hooks/feed/useFeed'
import { meetingBriefAuthority } from 'src/utils/meetingBriefCache'
import { meetingBriefWarmCandidates, requestMeetingBrief } from 'src/utils/meetingBriefPreparation'
import { getHasOnboarded } from 'src/pages/onboarding'

type ScheduledBriefInput = {
  feedContent: IFeed['feedContent']
  userEmail: string
  userEmails: string[]
  userName: string
  addToLLMQueue: (params: LLMParams) => void
  paused: boolean
}

export function useScheduledMeetingBriefs(input: ScheduledBriefInput) {
  const latest = useRef(input)
  latest.current = input
  useEffect(() => {
    if (!input.userEmail || import.meta.env.VITE_KNAPSACK_LOCAL_QA_SAFE === '1') return
    let disposed = false
    let working = false
    const attempted = new Map<string, number>()
    const tick = async () => {
      if (working || disposed || latest.current.paused) return
      working = true
      try {
        if (!(await getHasOnboarded()) || disposed || latest.current.paused) return
        const { feedContent, userEmail, userEmails, userName, addToLLMQueue } = latest.current
        const authority = meetingBriefAuthority()
        const isCurrent = () => !disposed && authority === meetingBriefAuthority() &&
          latest.current.userEmail === userEmail && !latest.current.paused
        const now = Date.now() / 1000
        const meetings = Object.values(feedContent).flatMap(items => items.flatMap(item => item.calendarEvent ? [item.calendarEvent] : []))
        const candidates = meetingBriefWarmCandidates(meetings, [userEmail, ...userEmails], now)
        for (const [key, expiry] of attempted) if (expiry < now) attempted.delete(key)
        for (const meeting of candidates) {
          const key = JSON.stringify([authority, userEmails, meeting.calendar_account_email, meeting.event_id, meeting.start, meeting.end, meeting.title, meeting.description, meeting.participants])
          if (!isCurrent()) return
          if (attempted.has(key)) continue
          // At most one admitted attempt each tick; an unavailable model backs
          // off rather than spinning up requests every minute.
          attempted.set(key, meeting.start)
          try {
            await requestMeetingBrief({ meeting, userEmail, userName, userEmails, addToLLMQueue }, { isCurrent })
          } catch {
            attempted.set(key, now + 300)
          }
          return
        }
      } finally {
        working = false
      }
    }
    const run = () => { void tick().catch(() => undefined) }
    const timer = setInterval(run, 60_000)
    run()
    return () => { disposed = true; clearInterval(timer) }
  }, [input.userEmail])
}
