import { useEffect, useRef, useState } from 'react'

import type { LLMParams } from 'src/App'
import { KNLocalStorage } from 'src/utils/KNLocalStorage'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

import { invoke } from '@tauri-apps/api/tauri'

type Scope = { threadId: number; ownerUuid: string; ownerEmail: string }
type Prepared = {
  scope: Scope
  snapshot: string
  savedNotes: string | null
  transcript: { id: number; filename: string; hash: string; content: string }
}
export type Copy = {
  version: number
  body: string
  savedManual: string | null
  draftManual: string
  transcriptId: number
  transcriptHash: string
  restoredFrom: number | null
  bodyHash: string
}
export type Request = {
  requestId: string
  threadId: number
  expectedUuid: string
  expectedEmail: string
  snapshot: string
  body: string
  draftManual: string
}
export type Receipt = {
  scope: Scope
  requestId: string
  version: number
  bodyHash: string
  desktopOnly: boolean
}
async function hash(text: string) {
  return Array.from(
    new Uint8Array(await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text))),
    b => b.toString(16).padStart(2, '0'),
  ).join('')
}
async function native<T>(command: string, args: Record<string, unknown>): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    return await Promise.race([
      invoke<T>(command, args),
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(Error('Recovery request not confirmed')), 15000)
      }),
    ])
  } finally {
    if (timer) clearTimeout(timer)
  }
}
export default function RecoveredCopy({
  threadId,
  accountEmail,
  manualDraft,
  missingSavedNotes = false,
  disabled,
  queue,
}: {
  threadId: number
  accountEmail: string
  manualDraft: string
  missingSavedNotes?: boolean
  disabled: boolean
  queue: (p: LLMParams) => void
}) {
  const [open, setOpen] = useState(false),
    [copies, setCopies] = useState<Copy[]>([]),
    [selected, setSelected] = useState<number>(),
    [preview, setPreview] = useState<{
      request: Request
      scope: Scope
      editorEpoch: number
    }>(),
    [busy, setBusy] = useState(false),
    [status, setStatus] = useState(''),
    [generating, setGenerating] = useState(false)
  const restorePending = useRef<{ binding: string; requestId: string }>()
  const epoch = useRef({ value: 0 }),
    editor = useRef({ value: manualDraft, epoch: 0 }),
    lock = useRef(false),
    abort = useRef<AbortController>()
  const live = useRef({ threadId, accountEmail })
  live.current = { threadId, accountEmail }
  if (editor.current.value !== manualDraft)
    editor.current = { value: manualDraft, epoch: editor.current.epoch + 1 }
  useEffect(() => {
    const lifecycle = epoch.current
    const clear = () => {
      lifecycle.value++
      abort.current?.abort()
      setOpen(false)
      setCopies([])
      setPreview(undefined)
      setStatus('')
      setBusy(false)
      setGenerating(false)
      restorePending.current = undefined
    }
    clear()
    window.addEventListener(PROFILE_CHANGED_EVENT, clear)
    return () => {
      lifecycle.value++
      abort.current?.abort()
      window.removeEventListener(PROFILE_CHANGED_EVENT, clear)
    }
  }, [threadId, accountEmail])
  const action = async (
    work: (owner: { uuid: string; email: string }, current: () => boolean) => Promise<void>,
  ) => {
    if (lock.current) return
    lock.current = true
    setBusy(true)
    setStatus('')
    const token = epoch.current.value,
      revision = getProfileRevision(),
      thread = threadId,
      email = accountEmail
    const current = () =>
      epoch.current.value === token &&
      getProfileRevision() === revision &&
      live.current.threadId === thread &&
      live.current.accountEmail === email
    try {
      const p = await KNLocalStorage.getItem('KN_PROFILE')
      if (!current() || !p?.uuid || p.email?.toLowerCase() !== email.toLowerCase())
        throw Error('scope')
      await work({ uuid: p.uuid, email: p.email }, current)
    } catch (error) {
      if (current() && error === 'RECOVERY_SOURCE_CHANGED') {
        setPreview(undefined)
        setStatus('Source changed. Preview again before saving; originals are unchanged.')
      } else if (current() && error === 'RECOVERY_OWNER_UNVERIFIED') {
        setPreview(undefined)
        setCopies([])
        setOpen(false)
        setStatus('The meeting account could not be verified. Originals are unchanged.')
      } else if (current())
        setStatus(
          'Not confirmed. Originals are unchanged. You can retry or reload recovered copies.',
        )
    } finally {
      lock.current = false
      if (current()) setBusy(false)
    }
  }
  const args = (o: { uuid: string; email: string }) => ({
    threadId,
    expectedUuid: o.uuid,
    expectedEmail: o.email,
  })
  const validScope = (s: Scope, o: { uuid: string; email: string }) =>
    s.threadId === threadId && s.ownerUuid === o.uuid && s.ownerEmail === o.email.toLowerCase()
  const load = () =>
    action(async (o, current) => {
      const values = await native<Copy[]>('desktop_recovered_list', args(o))
      if (current()) {
        setCopies(values)
        setSelected(values[0]?.version)
        setOpen(true)
      }
    })
  const generate = () =>
    action(async (o, current) => {
      setPreview(undefined)
      const editorEpoch = editor.current.epoch,
        draft = editor.current.value
      const source = await native<Prepared>('desktop_recovered_prepare', args(o))
      if (!current()) return
      if (!validScope(source.scope, o) || !source.transcript.content.trim()) throw Error('source')
      const controller = new AbortController()
      abort.current = controller
      const timeout = setTimeout(() => controller.abort(), 120000)
      setGenerating(true)
      try {
        await new Promise<void>((resolve, reject) => {
          controller.signal.addEventListener('abort', () => reject(Error('cancelled')), {
            once: true,
          })
          queue({
            requestKind: 'notes',
            // Supply only verified source documents; do not attach chat history/routing.
            diagnosticKind: 'notes',
            signal: controller.signal,
            prompt:
              'Create a recovered meeting-note review draft using only the supplied saved transcript and manual notes. Preserve manual priorities and context. Original saved notes may also contain generated text; use the transcript to ground meeting claims, flag conflicts, and do not turn older generated text into new decisions. Agenda questions remain open questions unless the transcript explicitly answers them. Do not invent decisions, owners or deadlines. Do not call tools, research, send, share, schedule or perform follow-ups. This is a separate Desktop-only recovered copy; originals stay unchanged.',
            semanticSearchQuery: '',
            documents: [],
            additionalDocuments: [
              {
                title: 'Verified saved transcript',
                content: source.transcript.content,
              },
              {
                title: 'Original saved notes (may include manual notes)',
                content: source.savedNotes || '',
              },
              { title: 'Current editor manual draft', content: draft },
            ],
            messageFinishCallback: async body => {
              if (!current() || controller.signal.aborted) {
                resolve()
                return body
              }
              if (!body.trim()) {
                reject(Error('empty'))
                return body
              }
              setPreview({
                request: {
                  requestId: crypto.randomUUID(),
                  ...args(o),
                  snapshot: source.snapshot,
                  body,
                  draftManual: draft,
                },
                scope: source.scope,
                editorEpoch,
              })
              resolve()
              return body
            },
            errorCallback: error => reject(error),
          })
        })
      } finally {
        clearTimeout(timeout)
        if (current()) setGenerating(false)
      }
    })
  const save = () =>
    action(async (o, current) => {
      if (!preview || preview.editorEpoch !== editor.current.epoch || !validScope(preview.scope, o))
        throw Error('stale')
      const p = preview,
        receipt = await native<Receipt>('desktop_recovered_save', {
          input: p.request,
        })
      const bodyHash = await hash(p.request.body)
      if (!current()) return
      if (
        receipt.requestId !== p.request.requestId ||
        receipt.bodyHash !== bodyHash ||
        !receipt.desktopOnly ||
        !validScope(receipt.scope, o)
      )
        throw Error('ack')
      const values = await native<Copy[]>('desktop_recovered_list', args(o))
      if (!current()) return
      if (
        !values.some(
          v =>
            v.version === receipt.version && v.bodyHash === bodyHash && v.body === p.request.body,
        )
      )
        throw Error('readback')
      setCopies(values)
      setSelected(receipt.version)
      setPreview(undefined)
      setStatus(
        editor.current.epoch === p.editorEpoch
          ? 'Recovered copy saved on this Desktop. Original notes and transcript unchanged.'
          : 'Recovered copy saved from the reviewed preview. Newer editor edits remain unchanged.',
      )
    })
  const restore = (version: number) =>
    action(async (o, current) => {
      const old = copies.find(v => v.version === version)
      if (!old) throw Error('version')
      const binding = JSON.stringify([threadId, o.uuid, o.email, version])
      if (restorePending.current?.binding !== binding)
        restorePending.current = { binding, requestId: crypto.randomUUID() }
      const requestId = restorePending.current.requestId,
        r = await native<Receipt>('desktop_recovered_restore', {
          ...args(o),
          version,
          requestId,
        })
      if (!current()) return
      if (
        r.requestId !== requestId ||
        r.bodyHash !== old.bodyHash ||
        !r.desktopOnly ||
        !validScope(r.scope, o)
      )
        throw Error('ack')
      const values = await native<Copy[]>('desktop_recovered_list', args(o))
      if (!current()) return
      if (
        !values.some(
          v => v.version === r.version && v.body === old.body && v.restoredFrom === version,
        )
      )
        throw Error('readback')
      setCopies(values)
      setSelected(r.version)
      if (restorePending.current?.requestId === requestId) restorePending.current = undefined
      setStatus('Previous copy restored as a new Desktop-only version. Originals unchanged.')
    })
  const value = copies.find(v => v.version === selected)
  const control = 'inline-flex min-h-8 items-center gap-1.5 rounded-md border border-current/15 px-2.5 py-1.5 text-xs font-medium hover:bg-current/5 focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 disabled:cursor-not-allowed disabled:opacity-50'
  return (
    <section aria-label="Desktop recovered notes" aria-busy={busy} className={open ? "my-1 w-full min-w-0 max-w-xl rounded-xl border border-current/10 p-3 text-sm" : "text-xs"}>
      <button
        type="button"
        disabled={busy || disabled}
        aria-expanded={open}
        className={control}
        onClick={() => (open ? setOpen(false) : void load())}
      >
        <svg aria-hidden="true" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round"><path d="M3 12a9 9 0 1 1 2.6 6.4M3 5v7h7m2-5v5l3 2" /></svg>
        {open ? 'Hide recovery options' : 'Recovery options'}
      </button>
      {open && (
        <>
          <div className="mt-2 flex flex-wrap items-center gap-2">
            <button type="button" className={control + ' bg-current/5'} disabled={busy || disabled} onClick={() => void generate()}>
              <svg aria-hidden="true" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round"><path d="M2 12s3.6-6 10-6 10 6 10 6-3.6 6-10 6-10-6-10-6Zm10-2a2 2 0 1 0 0 4 2 2 0 0 0 0-4Z" /></svg>
              Preview recovered notes
            </button>
            <button type="button" className={control} disabled={busy} onClick={() => void load()}>
              <svg aria-hidden="true" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round"><path d="M20 11a8 8 0 0 0-14-4L3 10m0-5v5h5m-4 3a8 8 0 0 0 14 4l3-3m0 5v-5h-5" /></svg>
              Reload recovered copies
            </button>
          </div>
          <details className="mt-2 text-xs">
            <summary className="cursor-pointer rounded-sm opacity-75 focus-visible:outline focus-visible:outline-2">Desktop only · Originals unchanged</summary>
            <p className="mt-1 max-w-prose opacity-75">
              {missingSavedNotes ? 'Use a separate copy if Retry notes does not work. ' : ''}
              Recovered copies never replace original notes, transcripts, or shared and iOS notes.
              Previews use your current notes model and privacy settings.
            </p>
          </details>
          {copies.length > 0 && (
            <>
              <label className="mt-3 flex flex-wrap items-center gap-2 text-xs font-medium">
                Recovered version{' '}
                <select className="rounded-md border border-current/15 px-2 py-1" value={selected} onChange={e => setSelected(Number(e.target.value))}>
                  {copies.map(v => (
                    <option key={v.version} value={v.version}>
                      Version {v.version}
                    </option>
                  ))}
                </select>
              </label>
              {value && (
                <>
                  <pre className="my-2 max-h-72 overflow-auto whitespace-pre-wrap break-words rounded-lg border border-current/10 p-3 text-xs">{value.body}</pre>
                  <details>
                    <summary>Preserved source notes and transcript provenance</summary>
                    <p>Original saved notes</p>
                    <pre className="whitespace-pre-wrap">
                      {value.savedManual || 'No original saved notes'}
                    </pre>
                    <p>Editor input at preview</p>
                    <pre className="whitespace-pre-wrap">{value.draftManual}</pre>
                    <p>
                      Transcript record {value.transcriptId}; SHA-256 {value.transcriptHash}
                    </p>
                  </details>
                  <button type="button" className={control} disabled={busy} onClick={() => void restore(value.version)}>
                    Restore this as a new recovered copy
                  </button>
                </>
              )}
            </>
          )}
          {preview && (
            <section aria-label="Recovered copy preview" className="mt-3 border-t border-current/10 pt-2">
              <p className="text-xs font-semibold">Recovered copy preview</p>
              <pre className="my-2 max-h-72 overflow-auto whitespace-pre-wrap break-words rounded-lg border border-current/10 p-3 text-xs">{preview.request.body}</pre>
              <button
                type="button"
                className={control + ' bg-current/5 mr-2'}
                disabled={busy || disabled || preview.editorEpoch !== editor.current.epoch}
                onClick={() => void save()}
              >
                Save recovered copy
              </button>
              <button
                type="button"
                className={control}
                onClick={() => {
                  abort.current?.abort()
                  setPreview(undefined)
                }}
              >
                Dismiss preview
              </button>
              {preview.editorEpoch !== editor.current.epoch && (
                <p role="alert">Manual notes changed. Preview again before saving.</p>
              )}
            </section>
          )}
        </>
      )}
      {busy && (
        <>
          <p className="mt-2 text-xs" role="status">Working on recovered copies…</p>
          {generating && (
            <button type="button" className={control} onClick={() => abort.current?.abort()}>
              Cancel recovery preview
            </button>
          )}
        </>
      )}
      {status && <p className="mt-2 text-xs" role="status">{status}</p>}
    </section>
  )
}
