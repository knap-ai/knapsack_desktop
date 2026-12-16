import assert from 'node:assert/strict'
import { test } from 'node:test'
import { browserDepartureObserver, meetingProvider } from '../src/utils/browserMeetingDeparture.ts'
import { newAutoStopState, observeMeetingForAutoStop } from '../src/utils/meetingAutoStopPolicy.ts'

const binding = { attempt: 'attempt-a', threadId: 42, conference: 'conference-a', localSession: 'session-a' }
const surfaces = [
  ['meet', 'https://meet.google.com'],
  ['zoom', 'https://app.zoom.us'],
  ['teams', 'https://teams.microsoft.com'],
]

function setup(provider, origin) {
  const surface = { provider, origin, tabId: 7, documentId: 'document-a' }
  const observe = browserDepartureObserver(surface, binding)
  let state = newAutoStopState(binding)
  return (phase, now, override = {}, active = binding) => {
    const observation = observe({ ...surface, conference: binding.conference, phase, now, ...override })
    if (!observation) return false
    const result = observeMeetingForAutoStop(state, observation, active, now)
    state = result.state
    return result.stop
  }
}

for (const [provider, origin] of surfaces) {
  test(provider + ': only confirmed local hang-up stops once', () => {
    const s = setup(provider, origin)
    assert.equal(s('joined', 100), false)
    assert.equal(s('leave-activated', 200, { trustedActivation: true }), false)
    assert.equal(s('post-call', 500), false)
    assert.equal(s('post-call', 8_499), false)
    assert.equal(s('post-call', 8_500), true)
    assert.equal(s('post-call', 8_501), false)
  })
  test(provider + ': no end on remote departure, dropped connection, or simulated click', () => {
    for (const phase of ['unknown', 'post-call']) {
      const s = setup(provider, origin)
      s('joined', 100)
      s('leave-activated', 200, { trustedActivation: false })
      assert.equal(s(phase, 500), false)
      assert.equal(s('post-call', 9_000), false)
    }
  })
  test(provider + ': rejoin, stale intent, replacement document and tab cannot stop', () => {
    const s = setup(provider, origin)
    s('joined', 100)
    s('leave-activated', 200, { trustedActivation: true })
    assert.equal(s('post-call', 300, { documentId: 'another' }), false)
    assert.equal(s('post-call', 400, { tabId: 8 }), false)
    s('post-call', 500)
    s('joined', 750)
    assert.equal(s('post-call', 9_000), false)
    s('joined', 10_000)
    s('leave-activated', 10_100, { trustedActivation: true })
    assert.equal(s('post-call', 16_000), false)
    assert.equal(s('post-call', 24_000), false)
  })
  test(provider + ': a slow rejoin disarms before joined returns', () => {
    const s = setup(provider, origin)
    s('joined', 100)
    s('leave-activated', 200, { trustedActivation: true })
    s('post-call', 500)
    assert.equal(s('rejoining', 8_490), false)
    assert.equal(s('post-call', 8_500), false)
    assert.equal(s('rejoining', 10_000), false)
    assert.equal(s('post-call', 17_000), false)
  })
  test(provider + ': switching rooms within the same document invalidates old evidence', () => {
    const s = setup(provider, origin)
    s('joined', 100)
    s('leave-activated', 200, { trustedActivation: true })
    s('post-call', 500)
    assert.equal(s('joined', 1_000, { conference: 'room-b' }), false)
    assert.equal(s('post-call', 8_500), false)
  })
}
test('origin must be a known HTTPS host, not a look-alike', () => {
  for (const [provider, origin] of surfaces) assert.equal(meetingProvider(origin), provider)
  for (const url of ['https://meet.google.com.example.com','http://meet.google.com','https://zoom.us:1234','https://teams.microsoft.com@other.test','https://somecompany.zoom.us']) assert.equal(meetingProvider(url),undefined)
})
