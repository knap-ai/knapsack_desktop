// A template selection belongs to future generation, not the existing note.
type Scope = { uuid: string; email: string; threadId: number }
type Storage = Pick<globalThis.Storage, 'getItem' | 'setItem'>
type Digest = (body: string) => Promise<string>

const key = (scope: Scope) =>
  'kn-notes-template-v1:' + JSON.stringify([scope.uuid, scope.email.toLowerCase(), scope.threadId])

const validScope = ({ uuid, email, threadId }: Scope) =>
  !!uuid && !!email && Number.isSafeInteger(threadId) && threadId > 0

const digestBody: Digest = async body => {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(body))
  return Array.from(new Uint8Array(digest), value => value.toString(16).padStart(2, '0')).join('')
}

export async function rememberSavedMeetingTemplate(
  store: Storage, scope: Scope, template: string, body: string, current: () => boolean,
  digest = digestBody,
): Promise<void> {
  if (!validScope(scope) || !template || !body.trim() || !current()) return
  try {
    const hash = await digest(body)
    if (current()) store.setItem(key(scope), JSON.stringify({ template, hash }))
  } catch {
    // Missing provenance must never veto a completed notes save.
  }
}

export async function findSavedMeetingTemplate(
  store: Storage, scope: Scope, body: string, digest = digestBody,
): Promise<string | null> {
  if (!validScope(scope) || !body.trim()) return null
  try {
    const storageKey = key(scope)
    const value = store.getItem(storageKey)
    if (!value) return null
    const { template, hash } = JSON.parse(value)
    if (typeof template !== 'string' || !template || typeof hash !== 'string') return null
    const actual = await digest(body)
    if (hash !== actual || store.getItem(storageKey) !== value) return null
    return template
  } catch {
    return null
  }
}
