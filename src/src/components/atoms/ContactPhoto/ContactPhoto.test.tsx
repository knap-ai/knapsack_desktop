// @vitest-environment jsdom
import React from 'react'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it } from 'vitest'
import ContactPhoto from './index'
import { contactPhotoOwner } from 'src/utils/contactPhoto'
import { PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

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
