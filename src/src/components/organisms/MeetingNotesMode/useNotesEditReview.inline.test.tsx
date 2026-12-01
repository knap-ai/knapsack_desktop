// @vitest-environment jsdom
import { useState } from 'react'
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'
import { useNotesEditReview } from './useNotesEditReview'

const original = 'Met **Jon Doe**.'
const changed = 'Met **John Doe**.'
const state = vi.hoisted(() => ({ read: vi.fn() }))
vi.mock('src/api/meetingNotesRead', () => ({ getSavedMeetingNotes: state.read }))

function Harness() {
  const [notes, setNotes] = useState(original)
  const [status, setStatus] = useState('')
  const editor = useNotesEditReview({
    accountScope: 'test-owner', threadId: 947, completed: true, notes, context: 'fixture',
    flush: async () => {}, saved: setNotes, queue: () => { throw new Error('No model allowed') },
  })
  return <>
    <button onClick={() => void editor.applyInline(original, changed, () => true, { uuid: 'test-owner', email: 'owner@example.org' }).catch(e => setStatus(e.message))}>Apply inline</button>
    {editor.inlineUndo && <button onClick={editor.undoInline}>Undo inline</button>}
    <output>{notes}</output><span>{status}</span>
  </>
}

afterEach(() => { cleanup(); vi.unstubAllGlobals(); localStorage.clear() })

test('writes an expected revision and can undo its durable receipt', async () => {
  let revision = 'before'
  let notes = original
  const request = vi.fn(async (_url: string, init?: RequestInit) => {
    let revisionId = ''
    if (init?.method === 'POST') {
      const payload = JSON.parse(String(init.body))
      expect(payload.expected_revision).toBe(revision)
      expect(payload.thread_id).toBe(947)
      if (payload.restore_revision) {
        expect(payload.restore_revision).toBe('saved-correction')
        revision = 'restored'; notes = original; revisionId = 'restored-correction'
      } else {
        expect(payload.source.context).toBe('')
        revision = 'after'; notes = payload.notes; revisionId = 'saved-correction'
      }
    }
    return { ok: true, json: async () => ({
      success: true, data: { exists: true, thread_id: 947, revision, revision_id: revisionId, notes },
    }) }
  })
  state.read.mockImplementation(async (id, owner) => {
    expect(id).toBe(947)
    expect(owner).toEqual({ uuid: 'test-owner', email: 'owner@example.org' })
    return { success: true, data: { exists: true, thread_id: 947, notes, revision } }
  })
  vi.stubGlobal('fetch', request)
  render(<Harness />)
  await act(async () => { fireEvent.click(screen.getByText('Apply inline')) })
  expect(screen.getByText(changed)).toBeTruthy()
  expect(request).toHaveBeenCalledTimes(1)
  await act(async () => { fireEvent.click(screen.getByText('Undo inline')) })
  expect(screen.getByText(original)).toBeTruthy()
  expect(request).toHaveBeenCalledTimes(2)
  expect(screen.queryByText('Undo inline')).toBeNull()
})

test('readback divergence prevents revise', async () => {
  const request = vi.fn()
  state.read.mockResolvedValue({ success: true, data: { exists: true, thread_id: 947, revision: 'r2', notes: 'Newer concurrent content' } })
  vi.stubGlobal('fetch', request)
  render(<Harness />)
  fireEvent.click(screen.getByText('Apply inline'))
  await waitFor(() => expect(screen.getByText(/Saved notes changed/)).toBeTruthy())
  expect(request).not.toHaveBeenCalled()
  expect(screen.queryByText('Undo inline')).toBeNull()
})
