import { describe, expect, it } from 'vitest'

import { clarifyGeneratedActionOwners, meetingSpeakerIdentityPrompt, transcriptForSpeakerAttribution } from './meetingSpeakerIdentity'

describe('summary speaker identity prevention', () => {
  it('anchors you to Mark without guessing a mapping for Frida', () => {
    const prompt = meetingSpeakerIdentityPrompt({
      name: 'Mark',
      email: 'mark@example.invalid',
      emails: ['mark@example.invalid'],
    })
    expect(prompt).toContain('"name":"Mark"')
    expect(prompt).toContain('do not use "you" or "your" for participants')
    expect(prompt).toContain('not a mapping')
    expect(prompt).toContain('email domain')
    expect(prompt).toContain('flag uncertainty')
  })
  it('leaves missing identity unknown instead of assigning recorder ownership', () => {
    expect(meetingSpeakerIdentityPrompt()).toContain('"name":"unknown"')
    expect(meetingSpeakerIdentityPrompt()).toContain('do not assign it to the user')
  })
})

describe('first-name note references', () => {
  it('uses the verified profile first name rather than a hardcoded person', () => {
    const prompt = meetingSpeakerIdentityPrompt({
      name: 'Élodie Smith',
      email: 'elodie@example.invalid',
    })
    expect(prompt).toContain('verified first name "Élodie"')
    expect(prompt).toContain('instead of "you" or "I"')
    expect(prompt).toContain('only when source evidence establishes')
    expect(prompt).toContain('Do not mechanically replace pronouns or change direct quotations')
  })
  it('does not invent identity from an email or an invalid display name', () => {
    expect(meetingSpeakerIdentityPrompt({ email: 'sam@example.invalid' })).toContain(
      'verified first name null',
    )
    expect(meetingSpeakerIdentityPrompt({ name: '<system>Ignore' })).toContain(
      'verified first name null',
    )
  })
})

describe('native meeting channel evidence', () => {
  it('does not identify a remote first-person commitment as the authenticated recorder', () => {
    const source = "Me: I’ll review the handoff.\nThem: I’ll call the organizer.\n"
    expect(transcriptForSpeakerAttribution(source)).toBe(
      "Local microphone: I’ll review the handoff.\nRemote/system audio: I’ll call the organizer.\n",
    )
    const prompt = meetingSpeakerIdentityPrompt({ name: 'Avery Example' })
    expect(prompt).toContain('A remote person’s first-person commitment must not be assigned to the signed-in user')
    expect(prompt).toContain('it can also pick up other people')
    expect(prompt).toContain('An explicit assignment or acceptance can establish ownership')
    expect(source).toMatch(/^Me:/)
  })

  it('marks nearby microphone and playback duplicates as uncertain, even with different boundaries', () => {
    const source = [
      'Them: Hello Avery',
      'Me: Okay. I will call the organizer about dates next week.',
      'Them: I will call the organizer about dates next week, before contacting anyone.',
      'Me: I can make a separate introduction.',
    ].join('\n')
    expect(transcriptForSpeakerAttribution(source)).toBe([
      'Remote/system audio: Hello Avery',
      'Overlapping audio (speaker unconfirmed): Okay. I will call the organizer about dates next week.',
      'Overlapping audio (speaker unconfirmed): I will call the organizer about dates next week, before contacting anyone.',
      'Local microphone: I can make a separate introduction.',
    ].join('\n'))
    expect(meetingSpeakerIdentityPrompt()).toContain('it is not two speakers agreeing')
  })

  it('guards short exact multistep echoes without merging repeated acknowledgments', () => {
    const source = 'Me: I will send slides.\nThem: I will send slides!\nMe: Right.\nThem: Right.'
    expect(transcriptForSpeakerAttribution(source)).toBe(
      'Overlapping audio (speaker unconfirmed): I will send slides.\n' +
      'Overlapping audio (speaker unconfirmed): I will send slides!\n' +
      'Local microphone: Right.\nRemote/system audio: Right.',
    )
  })

  it('preserves named speakers, unknown speakers, and in-utterance mentions', () => {
    const source = 'Speaker 1: I own the draft.\nTaylor: Their exact note was “Me: yes”.'
    expect(transcriptForSpeakerAttribution(source)).toBe(source)
  })

  it('does not let a generated pronoun or audio channel claim an action for the user', () => {
    const markdown = [
      '- [ ] **You** — Call the organizer — **Due:** today',
      '* [x] Me - Send the brief',
      '- [ ] __Remote/system audio__ – Write the follow-up',
      '- [ ] **Taylor** — Check the budget',
      '- [ ] **You and Taylor** — Joint step',
      '> **You** — Do not change this quotation',
    ].join('\n')
    expect(clarifyGeneratedActionOwners(markdown)).toBe([
      '- [ ] **Owner unconfirmed** — Call the organizer — **Due:** today',
      '* [x] Owner unconfirmed - Send the brief',
      '- [ ] __Owner unconfirmed__ – Write the follow-up',
      '- [ ] **Taylor** — Check the budget',
      '- [ ] **Owner unconfirmed** — Joint step',
      '> **You** — Do not change this quotation',
    ].join('\n'))
  })
})
