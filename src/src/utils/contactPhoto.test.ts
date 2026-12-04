// @vitest-environment jsdom
import { beforeEach, expect, it } from 'vitest'
import { contactPhotoOwner, findContactPhoto, readContactPhoto, writeContactPhoto } from './contactPhoto'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from './profileScope'

const png = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMB/6V9VuEAAAAASUVORK5CYII='
const photo = 'data:image/png;base64,' + png
const file = (address: string, property: string) => 'BEGIN:VCARD\r\nVERSION:3.0\r\nitem1.EMAIL;TYPE=INTERNET:' + address + '\r\n' + property + '\r\nEND:VCARD'
beforeEach(() => localStorage.clear())

it('finds the exact normalized email on a folded vCard, not similar emails', () => {
  const card = file(' person@Example.invalid ', 'PHOTO;ENCODING=b;TYPE=PNG:' + png.slice(0, 40) + '\r\n ' + png.slice(40))
  expect(findContactPhoto(card, 'PERSON@example.invalid')).toBe(photo)
  expect(findContactPhoto(card, 'person+alias@example.invalid')).toBeUndefined()
  expect(findContactPhoto(card, 'Person')).toBeUndefined()
})

it('ignores unrelated cards, remote URLs, SVG, and a mislabeled raster', () => {
  const cards = file('other@example.invalid', 'PHOTO:' + photo) + '\n' + file('person@example.invalid', 'PHOTO;VALUE=URI:https://example.invalid/a.png')
  expect(findContactPhoto(cards, 'person@example.invalid')).toBeUndefined()
  expect(findContactPhoto(file('person@example.invalid', 'PHOTO:data:image/svg+xml;base64,' + png), 'person@example.invalid')).toBeUndefined()
  expect(findContactPhoto(file('person@example.invalid', 'PHOTO:data:image/jpeg;base64,' + png), 'person@example.invalid')).toBeUndefined()
})

it('isolates by UUID and exact person email and rejects a late write after profile change', () => {
  const profileA = contactPhotoOwner('a', 'me@example.invalid')
  const profileB = contactPhotoOwner('b', 'me@example.invalid')
  const revision = getProfileRevision()
  expect(writeContactPhoto(profileA, 'person@example.invalid', revision, photo)).toBe(true)
  expect(readContactPhoto(profileA, 'PERSON@example.invalid')).toBe(photo)
  expect(readContactPhoto(profileB, 'person@example.invalid')).toBeUndefined()
  expect(readContactPhoto(profileA, 'similar@example.invalid')).toBeUndefined()
  window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT))
  expect(writeContactPhoto(profileB, 'person@example.invalid', revision, photo)).toBe(false)
  expect(writeContactPhoto(profileA, 'person@example.invalid', getProfileRevision())).toBe(true)
  expect(readContactPhoto(profileA, 'person@example.invalid')).toBeUndefined()
})
