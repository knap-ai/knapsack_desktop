import { useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/tauri'
import { listen } from '@tauri-apps/api/event'

export const supportsMeetingSnapshots = () =>
  typeof navigator !== 'undefined' && /Mac/.test(navigator.platform)

type Snapshot = { id: string; capturedAtMs: number }

export function SnapshotIcon() {
  return (
    <svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.55" strokeLinecap="round" strokeLinejoin="round">
      <path d="M6 2.5H4A1.5 1.5 0 0 0 2.5 4v2m7.5-3.5h2A1.5 1.5 0 0 1 13.5 4v2M6 13.5H4A1.5 1.5 0 0 1 2.5 12v-2m7.5 3.5h2a1.5 1.5 0 0 0 1.5-1.5v-2" />
      <rect x="6" y="6" width="4" height="4" rx=".5" />
    </svg>
  )
}

const clock = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit', second: '2-digit' })

export function MeetingSnapshots({ threadId, profileEmail, active }: { threadId: number; profileEmail: string; active: boolean }) {
  const [items, setItems] = useState<Snapshot[]>([])
  const [preview, setPreview] = useState<{ id: string; png: string } | null>(null)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState('')
  const alive = useRef(false)
  const previewRequest = useRef(0)
  const listRequest = useRef(0)
  const scope = { threadId, profileEmail }
  const available = supportsMeetingSnapshots() && !!profileEmail.trim() && threadId > 0

  const refresh = async () => {
    const request = ++listRequest.current
    try {
      const next = await invoke<Snapshot[]>('list_meeting_snapshots', scope)
      if (alive.current && request === listRequest.current) setItems(next)
    } catch {
      if (alive.current && request === listRequest.current) {
        setItems([])
        setPreview(null)
      }
    }
  }

  useEffect(() => {
    if (!available) return
    alive.current = true
    const subscription = listen<number>('meeting-snapshots-changed', ({ payload }) => {
      if (payload === threadId) void refresh()
    }).catch(() => null)
    // Register before reading so a snapshot taken while opening Notes isn't missed.
    void subscription.then(() => { if (alive.current) void refresh() })
    return () => {
      alive.current = false
      listRequest.current++
      previewRequest.current++
      void subscription.then(unlisten => unlisten?.())
    }
  }, [available, threadId, profileEmail])

  if (!available || (!active && items.length === 0)) return null

  const take = async () => {
    if (busy) return
    setBusy(true)
    setMessage('Select an area. Press Esc to cancel.')
    try {
      const item = await invoke<Snapshot | null>('take_meeting_snapshot', scope)
      if (alive.current) {
        setMessage(item ? 'Snapshot saved on this Mac.' : '')
        if (item) void refresh()
      }
    } catch (error) {
      if (alive.current) setMessage(String(error))
    } finally {
      if (alive.current) setBusy(false)
    }
  }

  const open = async (id: string) => {
    const request = ++previewRequest.current
    if (preview?.id === id) { setPreview(null); return }
    setPreview(null)
    try {
      const png = await invoke<string>('read_meeting_snapshot', { ...scope, id })
      if (alive.current && request === previewRequest.current) setPreview({ id, png })
    } catch {
      if (alive.current && request === previewRequest.current) setMessage('Could not open that snapshot.')
    }
  }

  const remove = async () => {
    if (!preview || busy) return
    const { id } = preview
    setBusy(true)
    try {
      await invoke('remove_meeting_snapshot', { ...scope, id })
      if (alive.current) {
        previewRequest.current++
        setPreview(null)
        setMessage('Snapshot removed from this Mac.')
        void refresh()
      }
    } catch {
      if (alive.current) setMessage('Could not remove that snapshot.')
    } finally {
      if (alive.current) setBusy(false)
    }
  }

  return (
    <section aria-label="Meeting snapshots" className="mt-4 rounded-lg border border-gray-200 px-3 py-2 dark:border-neutral-700">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2 text-sm font-medium">
          <SnapshotIcon />
          <span>Snapshots{items.length > 0 ? ` (${items.length})` : ''}</span>
          <span className="text-xs font-normal opacity-70">On this Mac</span>
        </div>
        {active && (
          <button type="button" onClick={take} disabled={busy} className="rounded-md border border-gray-300 px-2 py-1 text-xs dark:border-neutral-600">
            Take snapshot
          </button>
        )}
      </div>
      {message && <p role="status" className="mt-1 text-xs">{message}</p>}
      {items.length > 0 && (
        <ul className="mt-2 flex flex-wrap gap-2">
          {items.map(item => (
            <li key={item.id}>
              <button type="button" onClick={() => void open(item.id)} aria-pressed={preview?.id === item.id}
                className="rounded-md border border-gray-300 px-2 py-1 text-xs aria-pressed:bg-gray-100 dark:border-neutral-600 dark:aria-pressed:bg-neutral-700">
                {clock.format(item.capturedAtMs)}
              </button>
            </li>
          ))}
        </ul>
      )}
      {preview && (
        <figure className="mt-2">
          <img alt="Captured meeting snapshot" className="max-h-96 max-w-full rounded-md object-contain"
            src={`data:image/png;base64,${preview.png}`} />
          <figcaption className="mt-2 text-right">
            <button type="button" onClick={() => void remove()} disabled={busy} className="text-xs underline">Remove snapshot</button>
          </figcaption>
        </figure>
      )}
    </section>
  )
}
