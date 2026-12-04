// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'

import InlineSpellingNotes from './InlineSpellingNotes'
import { readCorrections } from 'src/utils/nameCorrections'
import { PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

const identity = vi.hoisted(() => ({ getItem: vi.fn() }))
vi.mock('src/utils/KNLocalStorage', () => ({ KNLocalStorage: identity }))

const original = 'Met **Jon Doe** and Jon Doe.\n\n"Jon Doe" stays quoted.\n\n[Jon Doe](https://example.org)\n\n> Jon Doe\n\n`Jon Doe`'
const base = {
  accountEmail: 'user@example.org', accountUuid: 'user-uuid', enabled: true, saving: false,
  canUndo: false, undoError: '', onUndo: vi.fn(), markdown: original, names: ['Jon Doe', 'Not Here'],
}
const change = (scope: HTMLElement) => fireEvent.change(within(scope).getByLabelText('Correct spelling'), { target: { value: 'John Doe' } })

beforeEach(() => { localStorage.clear(); identity.getItem.mockResolvedValue({ uuid: base.accountUuid, email: base.accountEmail }) })
afterEach(() => { cleanup(); vi.clearAllMocks() })

test('only highlights actual, editable source occurrences and changes the selected match without memory', async () => {
  const onApply = vi.fn().mockResolvedValue(undefined)
  render(<InlineSpellingNotes {...base} onApply={onApply} />)
  const highlights = screen.getAllByRole('button', { name: 'Correct spelling: Jon Doe' })
  expect(highlights).toHaveLength(2)
  expect(highlights.every(highlight => highlight.classList.contains('meeting-spelling-match'))).toBe(true)
  expect(screen.queryByRole('button', { name: 'Correct spelling: Not Here' })).toBeNull()
  fireEvent.click(highlights[1])
  const form = screen.getByRole('form', { name: 'Correct name spelling' })
  expect(form.classList.contains('meeting-spelling-correction')).toBe(true)
  change(form)
  await act(async () => { fireEvent.submit(form) })
  expect(onApply.mock.calls[0]?.slice(0, 2)).toEqual([original, original.replace('and Jon Doe.', 'and John Doe.')])
  expect(readCorrections(base.accountUuid)).toEqual([])
})

test('all matches preserve quotes, links, blockquotes, and code; remembers only explicit successful change', async () => {
  const onApply = vi.fn().mockResolvedValue(undefined)
  render(<InlineSpellingNotes {...base} onApply={onApply} />)
  fireEvent.click(screen.getAllByRole('button', { name: 'Correct spelling: Jon Doe' })[0])
  const form = screen.getByRole('form', { name: 'Correct name spelling' })
  change(form)
  fireEvent.click(within(form).getByLabelText('All exact matches'))
  fireEvent.click(within(form).getByLabelText('Remember spelling'))
  await act(async () => { fireEvent.submit(form) })
  expect(onApply.mock.calls[0]?.[1]).toBe(original.replace('**Jon Doe** and Jon Doe', '**John Doe** and John Doe'))
  expect(readCorrections(base.accountUuid)).toMatchObject([{ from: 'Jon Doe', to: 'John Doe' }])
})

test('drops a pending account read after a profile change and routes Undo explicitly', async () => {
  let release!: (value: unknown) => void
  identity.getItem.mockReturnValue(new Promise(resolve => { release = resolve }))
  const onApply = vi.fn().mockResolvedValue(undefined)
  render(<InlineSpellingNotes {...base} canUndo onApply={onApply} />)
  fireEvent.click(screen.getByRole('button', { name: 'Undo spelling correction' }))
  expect(base.onUndo).toHaveBeenCalledOnce()
  fireEvent.click(screen.getAllByRole('button', { name: 'Correct spelling: Jon Doe' })[0])
  const form = screen.getByRole('form', { name: 'Correct name spelling' })
  change(form)
  await act(async () => {
    fireEvent.submit(form)
    window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT))
    release({ uuid: base.accountUuid, email: base.accountEmail })
  })
  expect(onApply).not.toHaveBeenCalled()
  expect(readCorrections(base.accountUuid)).toEqual([])
})
