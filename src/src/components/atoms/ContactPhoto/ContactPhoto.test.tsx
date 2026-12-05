// @vitest-environment jsdom
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import ContactPhoto from './index'
import { contactPhotoOwner } from 'src/utils/contactPhoto'
import { PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }))
vi.mock('@tauri-apps/api/tauri', () => ({ invoke }))

const image = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMB/6V9VuEAAAAASUVORK5CYII='

it('imports through the person-detail control, displays on the matching card, and hides on profile invalidation', async () => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })
  const el = document.createElement('div')
  const root = createRoot(el)
  const owner = contactPhotoOwner('a', 'me@example.invalid')
  const props = { owner, name: 'Test Person', email: 'person@example.invalid' }
  await act(async () => root.render(<ContactPhoto {...props} editable />))
  const input = el.querySelector('input')!
  const card = 'BEGIN:VCARD\nEMAIL:person@example.invalid\nPHOTO:' + image + '\nEND:VCARD'
  Object.defineProperty(input, 'files', { value: [{ size: card.length, text: async () => card }] })
  await act(async () => input.dispatchEvent(new Event('change', { bubbles: true })))
  expect(el.querySelector('img')?.getAttribute('src')).toBe(image)
  await act(async () => root.render(<ContactPhoto {...props} owner={contactPhotoOwner('b', 'me@example.invalid')} size={28} />))
  expect(el.querySelector('img')).toBeNull()
  expect(el.textContent).toBe('TP')
  await act(async () => root.render(<ContactPhoto {...props} size={28} />))
  expect(el.querySelector('img')?.getAttribute('src')).toBe(image)
  await act(async () => window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT)))
  expect(el.querySelector('img')).toBeNull()
  await act(async () => root.unmount())
  localStorage.clear()
})

it('requests only one exact Mac Contacts photo on explicit click and keeps it under the owner', async () => {
  const platform = vi.spyOn(navigator, 'platform', 'get').mockReturnValue('MacIntel')
  invoke.mockReset().mockResolvedValue({ status: 'found', photo: image })
  const host = document.createElement('div')
  const root = createRoot(host)
  const props = { owner: contactPhotoOwner('a', 'me@example.invalid'), name: 'Test Person', email: 'PERSON@example.invalid' }
  try {
    await act(async () => root.render(<ContactPhoto {...props} editable />))
    expect(invoke).not.toHaveBeenCalled()
    const button = Array.from(host.querySelectorAll('button')).find(x => x.textContent === 'Use Mac Contacts photo')!
    await act(async () => button.click())
    expect(invoke).toHaveBeenCalledExactlyOnceWith('read_mac_contact_photo', {
      ownerUuid: 'a', ownerEmail: 'me@example.invalid', personEmail: 'person@example.invalid',
    })
    expect(host.querySelector('img')?.getAttribute('src')).toBe(image)
    await act(async () => root.render(<ContactPhoto {...props} owner={contactPhotoOwner('b', 'me@example.invalid')} />))
    expect(host.querySelector('img')).toBeNull()
  } finally {
    await act(async () => root.unmount())
    localStorage.clear()
    platform.mockRestore()
  }
})

it('shows a fallback on permission denial and drops a result after profile invalidation', async () => {
  const platform = vi.spyOn(navigator, 'platform', 'get').mockReturnValue('MacIntel')
  invoke.mockReset().mockResolvedValueOnce({ status: 'denied' })
  let accept: (value: { status: string; photo: string }) => void = () => {}
  invoke.mockReturnValueOnce(new Promise(resolve => { accept = resolve }))
  const host = document.createElement('div')
  const root = createRoot(host)
  const props = { owner: contactPhotoOwner('b', 'me@example.invalid'), name: 'Test Person', email: 'person@example.invalid' }
  try {
    await act(async () => root.render(<ContactPhoto {...props} editable />))
    const button = Array.from(host.querySelectorAll('button')).find(x => x.textContent === 'Use Mac Contacts photo')!
    await act(async () => button.click())
    expect(host.querySelector('[role=status]')?.textContent).toContain('Contacts access is off')
    expect(host.querySelector('img')).toBeNull()
    await act(async () => button.click())
    await act(async () => window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT)))
    await act(async () => accept({ status: 'found', photo: image }))
    expect(host.querySelector('img')).toBeNull()
    expect(localStorage.length).toBe(0)
  } finally {
    await act(async () => root.unmount())
    localStorage.clear()
    platform.mockRestore()
  }
})
