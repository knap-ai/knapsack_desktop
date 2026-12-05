import type { Meeting } from 'src/hooks/dataSources/useCalendar'

export function verifiedCalendarVideoUrl(value: string | undefined): string | undefined {
  if (!value || /[\u0000-\u001f\u007f]/.test(value)) return undefined
  try {
    const url = new URL(value.trim())
    if (url.protocol !== 'https:' || !url.hostname || url.username || url.password) return undefined
    return url.href
  } catch { return undefined }
}

const TEAMS_HOSTS = new Set(['teams.microsoft.com', 'teams.live.com', 'teams.cloud.microsoft'])
const ZOOM_DOMAINS = ['zoom.us', 'zoom.com']
const isZoomHost = (host: string) => ZOOM_DOMAINS.some(domain => host === domain || host.endsWith(`.${domain}`))

/** Fallback only for recognized meeting links in an invite's location or body. */
export function calendarVideoLinkFromText(value?: string | null) {
  for (const match of (value ?? '').matchAll(/https:\/\/[^\s<>"'\\]+/gi)) {
    const previous = match.index === undefined || match.index === 0 ? '' : value?.[match.index - 1] ?? ''
    if (previous && !/[\s<>"'=(\[]/.test(previous)) continue
    const url = verifiedCalendarVideoUrl(match[0].replace(/&(?:amp|#38);/gi, '&').replace(/[)\],.;]+$/, ''))
    if (!url) continue
    const { hostname: host, pathname } = new URL(url)
    if (host === 'meet.google.com' && /^\/(?:[a-z]{3}-[a-z]{4}-[a-z]{3}\/?$|lookup\/[^/]+)/i.test(pathname)) {
      return { url, platform: 'google_meet' as const }
    }
    if (TEAMS_HOSTS.has(host) && /^\/(?:l\/meetup-join|meet|v2)\//i.test(pathname)) {
      return { url, platform: 'teams' as const }
    }
    if (isZoomHost(host) && /^\/(?:j|my|wc|s|meeting\/register|webinar\/register)\//i.test(pathname)) {
      return { url, platform: 'zoom' as const }
    }
  }
  return undefined
}

export const getEventUrl = (meeting: Meeting | undefined): string | undefined => {
  if (!meeting) return undefined
  const conferenceUrl = verifiedCalendarVideoUrl(meeting.google_meet_url)
  if (conferenceUrl) return conferenceUrl
  const value = meeting.meeting_platform === 'teams' ? meeting.teams_url
    : meeting.meeting_platform === 'zoom' ? meeting.zoom_url : meeting.google_meet_url
  return verifiedCalendarVideoUrl(value)
}

export function calendarMeetingLinkLabel(value: string | undefined): string {
  const verified = verifiedCalendarVideoUrl(value)
  if (!verified) return 'Join meeting'
  const host = new URL(verified).hostname.toLowerCase()
  if (host === 'meet.google.com') return 'Join Meet'
  if (isZoomHost(host)) return 'Join Zoom'
  if (TEAMS_HOSTS.has(host)) return 'Join Teams'
  return 'Join meeting'
}
