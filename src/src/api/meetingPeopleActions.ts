/** The renderer supplies only exact meeting locators. Native resolves owner and grant. */
export interface MeetingPeopleLocator { threadId: number; feedId: number; eventId: number; start: number }
export interface MeetingPeoplePreview { scopeKey: string; ownerEmail: string; participants: { email: string; saved: boolean }[] }

const BASE = 'http://127.0.0.1:8897/api/knapsack/owned-people/meeting-action-'

export const exactMeetingPeopleLocator = (
  threadId?: number, feedId?: number, eventId?: number, start?: number,
): MeetingPeopleLocator | null => {
  if (threadId === undefined || feedId === undefined || eventId === undefined || start === undefined ||
      ![threadId, feedId, eventId, start].every(v => Number.isSafeInteger(v) && v > 0)) return null
  return { threadId, feedId, eventId, start }
}

async function post(path: 'preview'|'save', body: unknown, signal: AbortSignal) {
  // installDesktopApiAuth supplies loopback transport authentication. That
  // token alone cannot authorize an action; the native receipt/grant is needed.
  const result = await fetch(BASE + path, {
    method:'POST', headers:{'Content-Type':'application/json'}, cache:'no-store', redirect:'error',
    body: JSON.stringify(body), signal,
  })
  if (!result.ok) return null
  const envelope = await result.json()
  return envelope?.success === true ? envelope.data : null
}
const validKey = (s: unknown): s is string => typeof s==='string' && /^[a-f0-9]{64}$/.test(s)

export async function previewMeetingPeople(location: MeetingPeopleLocator, signal: AbortSignal): Promise<MeetingPeoplePreview|null> {
  const data = await post('preview',location,signal)
  if (!validKey(data?.scopeKey) || typeof data.ownerEmail !== 'string' || !data.ownerEmail.trim() || !Array.isArray(data.participants) || data.participants.length > 1000) return null
  const seen=new Set<string>()
  const participants: MeetingPeoplePreview['participants']=[]
  for (const row of data.participants) {
    if (typeof row?.email!=='string' || typeof row.saved!=='boolean') return null
    const email=row.email.trim().toLowerCase()
    if (!email || seen.has(email)) return null
    seen.add(email); participants.push({email,saved:row.saved})
  }
  return {scopeKey:data.scopeKey,ownerEmail:data.ownerEmail.trim().toLowerCase(),participants}
}

export async function saveMeetingPerson(location: MeetingPeopleLocator, scopeKey: string, email: string, signal: AbortSignal): Promise<boolean> {
  const data=await post('save',{location,scopeKey,email},signal)
  return data?.scopeKey===scopeKey && data.email===email && data.saved===true
}
