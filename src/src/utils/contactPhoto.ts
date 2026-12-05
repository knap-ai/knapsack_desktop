import { getProfileRevision } from './profileScope'

const LIMIT = 512 * 1024
export const CONTACT_CARD_LIMIT = 2 * 1024 * 1024

export function normalizePhotoEmail(email?: string | null) {
  const value = email?.trim().toLowerCase() ?? ''
  return /^[^\s@,;<>]+@[^\s@,;<>]+$/.test(value) ? value : ''
}

function photoData(value: string) {
  if (value.length > LIMIT) return undefined
  const match = /^data:image\/(jpeg|png|gif|webp);base64,([A-Za-z0-9+/]+=*)$/.exec(value)
  if (!match) return undefined
  try {
    const bytes = atob(match[2].slice(0, 16))
    const valid = match[1] === 'jpeg' ? bytes.startsWith('\xff\xd8\xff')
      : match[1] === 'png' ? bytes.startsWith('\x89PNG\r\n\x1a\n')
      : match[1] === 'gif' ? /^GIF8[79]a/.test(bytes)
      : bytes.startsWith('RIFF') && bytes.slice(8, 12) === 'WEBP'
    return valid ? value : undefined
  } catch { return undefined }
}

/** Only use embedded raster photos of exact email matches. Never follow a PHOTO URL. */
export function findContactPhoto(card: string, email?: string | null) {
  const target = normalizePhotoEmail(email)
  if (!target || card.length > CONTACT_CARD_LIMIT) return undefined
  const rows = card.replace(/\r\n|\r/g, '\n').replace(/\n[ \t]/g, '').split('\n')
  let emails: Set<string> | undefined
  let photos = new Set<string>()
  const candidates = new Set<string>()
  for (const row of rows) {
    if (/^BEGIN:VCARD$/i.test(row)) { emails = new Set(); photos = new Set(); continue }
    if (!emails) continue
    if (/^END:VCARD$/i.test(row)) {
      if (emails.has(target)) for (const photo of photos) candidates.add(photo)
      emails = undefined
      continue
    }
    const sep = row.indexOf(':')
    if (sep < 0) continue
    const props = row.slice(0, sep).toLowerCase().split(';')
    const name = props.shift()?.split('.').pop()
    const value = row.slice(sep + 1).trim()
    if (name === 'email') emails.add(normalizePhotoEmail(value.replace(/^mailto:/i, '')))
    if (name === 'photo') {
      let data = value
      if (props.some(p => /^encoding=(b|base64)$/.test(p))) {
        const type = props.find(p => /^type=(jpeg|jpg|png|gif|webp)$/.test(p))?.slice(5)
        if (type) data = 'data:image/' + (type === 'jpg' ? 'jpeg' : type) + ';base64,' + value
      }
      const accepted = photoData(data)
      if (accepted) photos.add(accepted)
    }
  }
  return candidates.size === 1 ? candidates.values().next().value : undefined
}

export function contactPhotoOwner(uuid?: string, email?: string) {
  const address = normalizePhotoEmail(email)
  return uuid && address ? JSON.stringify([uuid, address]) : ''
}

function storageKey(owner: string, person?: string | null) {
  const b = normalizePhotoEmail(person)
  return owner && b ? 'knap.library.contactPhoto.' + JSON.stringify([owner, b]) : ''
}

export function readContactPhoto(owner: string, person?: string | null) {
  const key = storageKey(owner, person)
  try { return key ? photoData(localStorage.getItem(key) ?? '') : undefined } catch { return undefined }
}

export function writeContactPhoto(owner: string, person: string, revision: number, value?: string) {
  const key = storageKey(owner, person)
  if (!key || getProfileRevision() !== revision || (value && !photoData(value))) return false
  try {
    if (value) localStorage.setItem(key, value)
    else localStorage.removeItem(key)
    return true
  } catch { return false }
}
