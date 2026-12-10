import { describe, expect, it } from 'vitest'

import { isReadOnlyMeetingPrep, shouldUseDirectMeetingContext } from './meetingContextRouting'

describe('meeting context routing', () => {
  it.each([
    'tell me about our chat with xerpa on 9/24',
    'summarize the meeting notes for Bankaya',
    'what did we decide about the pilot?',
    'what happened in our latest call?',
    'read yesterday\'s transcript',
  ])('routes local meeting-history requests to the direct tool loop: %s', prompt => {
    expect(shouldUseDirectMeetingContext(prompt)).toBe(true)
  })

  it.each([
    'draft a Slack message to the team',
    'search the web for Xerpa',
    'what is on my calendar tomorrow?',
    'schedule a meeting with the team',
    'change my recording settings',
    'how do meeting reminders work?',
  ])('keeps unrelated requests on the selected harness: %s', prompt => {
    expect(shouldUseDirectMeetingContext(prompt)).toBe(false)
  })
  it.each([
    'what did i miss?',
    'What’s happened so far?',
    'Catch me up.',
    'Can you catch me up on this meeting?',
    'Summarize this meeting so far.',
  ])('routes shorthand only in a scoped meeting: %s', prompt => {
    expect(shouldUseDirectMeetingContext(prompt, 'meeting:123')).toBe(true)
    expect(shouldUseDirectMeetingContext(prompt, 'main')).toBe(false)
    expect(shouldUseDirectMeetingContext(prompt, 'meeting:')).toBe(false)
  })

  it('keeps unrelated actions in the meeting panel on the selected harness', () => {
    expect(shouldUseDirectMeetingContext('send the team a Slack message', 'meeting:123')).toBe(false)
  })
})

describe('read-only meeting prep', () => {
  it.each(['prepare me for my upcoming Uber meeting', 'Can you prep me for tomorrow’s call?', 'help me prepare for the QBR'])('matches %s', prompt => {
    expect(isReadOnlyMeetingPrep(prompt)).toBe(true)
  })
  it.each(['prepare me for my Uber meeting and email the team', 'schedule a meeting', 'prepare me for my exam'])('does not redirect %s', prompt => {
    expect(isReadOnlyMeetingPrep(prompt)).toBe(false)
  })
})
