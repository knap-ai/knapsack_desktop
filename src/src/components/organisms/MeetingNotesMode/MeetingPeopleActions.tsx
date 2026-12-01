import React, { useEffect, useRef, useState } from 'react'
import { previewMeetingPeople, saveMeetingPerson } from 'src/api/meetingPeopleActions'
import type { MeetingPeopleLocator, MeetingPeoplePreview } from 'src/api/meetingPeopleActions'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

type Visible = MeetingPeoplePreview & { view: string }
const clean = (email: string) => email.trim().toLowerCase()

/** UI state is only a hint. Both preview and Save require fresh native proof. */
export function useMeetingPeopleActions(open: boolean, locator: MeetingPeopleLocator|null, signedInEmail?: string) {
  const [revision, setRevision] = useState(getProfileRevision)
  const [visible, setVisible] = useState<Visible|null>(null)
  const [busy, setBusy] = useState<Set<string>>(new Set())
  const working = useRef(new Set<string>())
  const controller = useRef<AbortController|null>(null)
  const encoded = locator ? JSON.stringify(locator) : ''
  const account = signedInEmail?.trim().toLowerCase() || ''
  const view = open && encoded && account ? JSON.stringify([encoded, account, revision]) : ''
  const liveView = useRef(view)
  liveView.current = view
  const current = (v: string, signal: AbortSignal) => !signal.aborted && liveView.current === v && getProfileRevision() === revision
  const clear = () => {
    controller.current?.abort()
    controller.current = null
    working.current.clear()
    setVisible(null)
    setBusy(new Set())
  }

  useEffect(() => {
    const profileChanged = () => { clear(); setRevision(getProfileRevision()) }
    window.addEventListener(PROFILE_CHANGED_EVENT,profileChanged)
    return () => window.removeEventListener(PROFILE_CHANGED_EVENT,profileChanged)
  }, [])

  useEffect(() => {
    clear()
    if (!view) return
    const request = new AbortController()
    controller.current = request
    void previewMeetingPeople(JSON.parse(encoded) as MeetingPeopleLocator,request.signal).then(preview => {
      if (preview?.ownerEmail === account && current(view, request.signal)) setVisible({...preview,view})
    }).catch(() => {})
    return () => { request.abort(); working.current.clear() }
    // The encoded locator and global profile revision are in the view key.
  }, [view])

  const proof = visible?.view === view && view && getProfileRevision() === revision ? visible : null
  const eligible = (email: string) => !!proof?.participants.some(p => p.email === clean(email) && !p.saved)
  const add = async (rawEmail: string) => {
    const email = clean(rawEmail)
    const request = controller.current
    if (!proof || !locator || !request || !current(view,request.signal) ||
        !eligible(email) || working.current.has(email)) return
    working.current.add(email)
    setBusy(new Set(working.current))
    try {
      const saved = await saveMeetingPerson(locator,proof.scopeKey,email,request.signal)
      if (!current(view,request.signal)) return
      if (!saved) { clear(); return }
      setVisible(old => old?.view === view
        ? {...old,participants:old.participants.map(p => p.email === email ? {...p,saved:true} : p)} : old)
    } catch {
      if (current(view,request.signal)) clear()
    } finally {
      if (current(view,request.signal)) {
        working.current.delete(email)
        setBusy(new Set(working.current))
      }
    }
  }
  return { eligible, add, known: (email: string) => !!proof?.participants.some(p => p.email === clean(email)), saved: (email: string) => !!proof?.participants.some(p => p.email === clean(email) && p.saved), pending: (email: string) => busy.has(clean(email)) }
}

export function MeetingPeopleAddButton({ email, label, actions }: {
  email: string; label: string; actions: ReturnType<typeof useMeetingPeopleActions>
}) {
  if (!actions.eligible(email)) return null
  return (
    <button type="button" aria-label={`Add ${label} to Library`} title="Add to Library"
      className="shrink-0 rounded p-2" disabled={actions.pending(email)}
      onClick={() => { void actions.add(email) }}>
      <svg width="15" height="15" viewBox="0 0 24 24" stroke="currentColor" fill="none"
        strokeWidth="2" strokeLinecap="round" aria-hidden="true" focusable="false">
        <path d="M12 5v14M5 12h14" />
      </svg>
    </button>
  )
}
