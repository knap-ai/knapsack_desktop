import { useEffect, useMemo, useRef, useState, type ComponentProps } from 'react'

import MarkdownDisplay from 'src/components/molecules/MarkdownDisplay'
import { KNLocalStorage } from 'src/utils/KNLocalStorage'
import { readCorrections, spellingMatches, validateCorrection, writeCorrections, CORRECTIONS_CHANGED } from 'src/utils/nameCorrections'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

type Change = { from: number; to: number; text: string }
type Props = ComponentProps<typeof MarkdownDisplay> & {
  accountEmail: string
  accountUuid: string
  names: string[]
  enabled: boolean
  saving: boolean
  canUndo: boolean
  undoError: string
  onUndo: () => void
  onApply: (expected: string, next: string, verify: () => boolean, owner: { email: string; uuid: string }) => Promise<void>
}

export default function InlineSpellingNotes({
  accountEmail, accountUuid, names, enabled, saving, canUndo, undoError, onUndo, onApply, ...props
}: Props) {
  const [selected, setSelected] = useState<(Change & { profileRevision: number }) | null>(null)
  const [replacement, setReplacement] = useState('')
  const [all, setAll] = useState(false)
  const [remember, setRemember] = useState(false)
  const [error, setError] = useState('')
  const [memoryNotice, setMemoryNotice] = useState('')
  const [memoryRevision, setMemoryRevision] = useState(0)
  const applying = useRef(false)
  const live = useRef({ alive: true, markdown: props.markdown, accountEmail, accountUuid, enabled })
  Object.assign(live.current, { markdown: props.markdown, accountEmail, accountUuid, enabled })

  useEffect(() => {
    live.current.alive = true
    const reset = () => { setSelected(null); setError(''); setMemoryNotice('') }
    const refresh = () => setMemoryRevision(v => v + 1)
    window.addEventListener(PROFILE_CHANGED_EVENT, reset)
    window.addEventListener(CORRECTIONS_CHANGED, refresh)
    return () => {
      live.current.alive = false
      window.removeEventListener(PROFILE_CHANGED_EVENT, reset)
      window.removeEventListener(CORRECTIONS_CHANGED, refresh)
    }
  }, [])
  useEffect(() => { setSelected(null); setError('') }, [props.markdown, accountEmail, accountUuid, enabled])
  const candidates = useMemo(() => (enabled && accountUuid && memoryRevision >= 0
    ? [...new Set([...readCorrections(accountUuid).filter(v => v.enabled).map(v => v.from), ...names])]
    : []).slice(0, 24), [enabled, accountUuid, names, memoryRevision])
  const open = (from: number, to: number) => {
    if (!enabled || !accountUuid || saving || applying.current) return
    const text = props.markdown
    setSelected({ from, to, text, profileRevision: getProfileRevision() })
    setReplacement(text.slice(from, to)); setAll(false); setRemember(false); setError(''); setMemoryNotice('')
  }
  const apply = async () => {
    if (!selected || saving || applying.current) return
    const selection = selected
    const current = () => live.current.alive && live.current.enabled &&
      live.current.accountEmail === accountEmail && live.current.accountUuid === accountUuid &&
      selection.profileRevision === getProfileRevision()
    const noteCurrent = () => current() && live.current.markdown === selection.text
    applying.current = true
    setError('')
    try {
      const profile = await KNLocalStorage.getItem('KN_PROFILE')
      if (!noteCurrent() || profile?.uuid !== accountUuid || profile.email?.toLowerCase() !== accountEmail.toLowerCase())
        throw new Error('Meeting or account changed. Reopen the correction.')
      const from = selection.text.slice(selection.from, selection.to)
      const to = replacement.trim()
      const spelling = { from, to, enabled: true, source: 'explicit' as const, createdAt: Date.now() }
      const invalid = validateCorrection(from, to, remember ? readCorrections(accountUuid) : [])
      if (invalid) throw new Error(invalid)
      const edits = spellingMatches(selection.text, [spelling]).filter(v => all || (v.from === selection.from && v.to === selection.to))
      if (!edits.some(v => v.from === selection.from && v.to === selection.to))
        throw new Error('This exact occurrence is no longer editable.')
      let next = selection.text
      for (const edit of edits.reverse()) next = next.slice(0, edit.from) + to + next.slice(edit.to)
      await onApply(selection.text, next, noteCurrent, { email: profile.email, uuid: profile.uuid })
      if (!current()) return
      setSelected(null)
      if (remember) {
        try {
          const latest = readCorrections(accountUuid)
          if (validateCorrection(from, to, latest)) throw new Error()
          writeCorrections(accountUuid, [...latest, spelling])
        } catch { setMemoryNotice('Notes saved. Could not remember this spelling.') }
      }
    } catch (cause) {
      if (current()) setError(cause instanceof Error ? cause.message : 'Could not correct the note.')
    } finally { applying.current = false }
  }
  return <>
    <MarkdownDisplay {...props} spellingNames={candidates} onSpellingClick={candidates.length ? open : undefined} />
    {selected && enabled && <form aria-label="Correct name spelling" className="meeting-spelling-correction flex flex-wrap items-center gap-2 text-sm" onSubmit={e => { e.preventDefault(); void apply() }} onKeyDown={e => { if (e.key === 'Escape' && !saving) setSelected(null) }}>
      <label>Correct spelling <input autoFocus className="rounded border px-2 py-1" value={replacement} maxLength={80} onChange={e => setReplacement(e.target.value)} /></label>
      <label><input type="checkbox" checked={all} onChange={e => setAll(e.target.checked)} /> All exact matches</label>
      <label title="Uses account-scoped spelling memory in future notes on this device"><input type="checkbox" checked={remember} onChange={e => setRemember(e.target.checked)} /> Remember spelling</label>
      <button type="submit" className="underline" disabled={saving || replacement.trim() === selected.text.slice(selected.from, selected.to)}>Save correction</button>
      <button type="button" className="underline" disabled={saving} onClick={() => setSelected(null)}>Cancel</button>
      {all && <small>Use only if every match refers to the same name.</small>}
      {error && <p role="alert">{error}</p>}
    </form>}
    {enabled && canUndo && <button type="button" className="underline text-sm" disabled={saving} onClick={onUndo}>Undo spelling correction</button>}
    {enabled && undoError && <p role="alert">{undoError}</p>}
    {memoryNotice && <p role="status">{memoryNotice}</p>}
  </>
}
