// @vitest-environment jsdom
import { describe, expect, it } from 'vitest'
import { findSavedMeetingTemplate, rememberSavedMeetingTemplate } from './meetingTemplateProvenance'

const person = { uuid: 'one', email: 'person@example.com', threadId: 4 }
const digest = async (body: string) => body.length + ':' + body

const storage = () => {
  const values = new Map<string, string>()
  return {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => { values.set(key, value) },
  }
}

describe('saved notes template provenance', () => {
  it('does not label legacy notes, manual edits, or another account or thread', async () => {
    const store = storage()
    expect(await findSavedMeetingTemplate(store, person, 'old note', digest)).toBeNull()
    await rememberSavedMeetingTemplate(store, person, 'TEAM', 'current note', () => true, digest)
    expect(await findSavedMeetingTemplate(store, person, 'current note', digest)).toBe('TEAM')
    expect(await findSavedMeetingTemplate(store, person, 'manual edit', digest)).toBeNull()
    expect(await findSavedMeetingTemplate(store, { ...person, threadId: 5 }, 'current note', digest)).toBeNull()
    expect(await findSavedMeetingTemplate(store, { ...person, uuid: 'two' }, 'current note', digest)).toBeNull()
  })

  it('does not publish receipt when the operation was invalidated during hashing', async () => {
    const store = storage()
    let active = true
    await rememberSavedMeetingTemplate(store, person, 'old', 'note', () => active, async body => {
      active = false
      return digest(body)
    })
    expect(await findSavedMeetingTemplate(store, person, 'note', digest)).toBeNull()
  })

  it('does not read stale provenance after a concurrent generation', async () => {
    const store = storage()
    await rememberSavedMeetingTemplate(store, person, 'old', 'first', () => true, digest)
    const observed = await findSavedMeetingTemplate(store, person, 'first', async body => {
      await rememberSavedMeetingTemplate(store, person, 'new', 'second', () => true, digest)
      return digest(body)
    })
    expect(observed).toBeNull()
    expect(await findSavedMeetingTemplate(store, person, 'second', digest)).toBe('new')
  })

  it('keeps notes usable when provenance storage throws', async () => {
    const store = { getItem: () => { throw Error('disabled') }, setItem: () => { throw Error('disabled') } }
    await expect(rememberSavedMeetingTemplate(store, person, 'old', 'note', () => true, digest)).resolves.toBeUndefined()
    expect(await findSavedMeetingTemplate(store, person, 'note', digest)).toBeNull()
  })
})
