import React, { useEffect, useRef, useState, type CSSProperties } from 'react'
import { CONTACT_CARD_LIMIT, findContactPhoto, normalizePhotoEmail, readContactPhoto, writeContactPhoto } from 'src/utils/contactPhoto'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

type Props = { name: string; email?: string | null; owner: string; size?: number; editable?: boolean }

export default function ContactPhoto(props: Props) {
  return <ScopedContactPhoto key={JSON.stringify([props.owner, props.email])} {...props} />
}

function ScopedContactPhoto({ name, email, owner, size = 44, editable }: Props) {
  const revision = useRef(getProfileRevision()).current
  const fileInput = useRef<HTMLInputElement>(null)
  const inputRequest = useRef(0)
  const [validProfile, setValidProfile] = useState(true)
  const [photo, setPhoto] = useState(() => readContactPhoto(owner, email))
  const [message, setMessage] = useState('')
  const [broken, setBroken] = useState(false)
  useEffect(() => {
    const invalidate = () => { setValidProfile(false); setPhoto(undefined); setMessage('') }
    window.addEventListener(PROFILE_CHANGED_EVENT, invalidate)
    if (getProfileRevision() !== revision) invalidate()
    return () => { inputRequest.current++; window.removeEventListener(PROFILE_CHANGED_EVENT, invalidate) }
  }, [revision])
  const initials = name === 'Unnamed contact' || !name.trim() ? '?' :
    name.trim().split(/\s+/).slice(0, 2).map(part => [...part][0]).join('').toLocaleUpperCase()
  const style: CSSProperties = { width: size, height: size, flex: '0 0 ' + size + 'px',
    borderRadius: '50%', display: 'grid', placeItems: 'center', overflow: 'hidden',
    background: '#f4ebe7', color: '#783b36', fontSize: size === 44 ? 14 : 11, fontWeight: 650 }
  return (
    <div className="flex shrink-0 flex-col items-center gap-1">
      <span aria-hidden="true" style={style}>
        {validProfile && revision === getProfileRevision() && photo && !broken
          ? <img alt="" src={photo} onError={() => setBroken(true)} style={{ width: '100%', height: '100%', objectFit: 'cover' }} />
          : initials}
      </span>
      {editable && validProfile && owner && normalizePhotoEmail(email) && (
        <>
          <input ref={fileInput} type="file" tabIndex={-1} hidden accept=".vcf,.vcard,text/vcard,text/x-vcard"
            onChange={async event => {
              const file = event.currentTarget.files?.[0]
              event.currentTarget.value = ''
              if (!file) return
              const request = ++inputRequest.current
              const current = () => request === inputRequest.current && revision === getProfileRevision()
              setMessage('')
              if (file.size > CONTACT_CARD_LIMIT) { setMessage('Choose a contact card under 2 MB.'); return }
              try {
                const next = findContactPhoto(await file.text(), email)
                if (!current()) return
                if (!next) { setMessage('No embedded photo found for this exact email.'); return }
                if (!writeContactPhoto(owner, email!, revision, next)) {
                  setMessage('Could not save the photo on this device.'); return
                }
                setPhoto(next); setBroken(false)
              } catch { if (current()) setMessage('Could not read this contact card.') }
            }}
          />
          <button type="button" className="text-xs underline" title="Import a photo from a contact card (.vcf), kept only on this device"
            onClick={() => fileInput.current?.click()}>{photo ? 'Change photo' : 'Import photo'}</button>
          {photo && (
            <button type="button" className="text-xs underline" onClick={() => {
              inputRequest.current++
              if (writeContactPhoto(owner, email!, revision)) { setPhoto(undefined); setMessage('') }
              else setMessage('Could not remove the photo.')
            }}>Remove photo</button>
          )}
          {message && <span role="status" className="max-w-28 text-center text-xs text-gray-600">{message}</span>}
        </>
      )}
    </div>
  )
}
