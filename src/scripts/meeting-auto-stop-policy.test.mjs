import assert from 'node:assert/strict'
import { test } from 'node:test'
import { newAutoStopState, observeMeetingForAutoStop } from '../src/utils/meetingAutoStopPolicy.ts'

const binding = { attempt: 'attempt-a', threadId: 42, conference: 'conference-a', localSession: 'session-a' }
const sample = (status, sequence, observedAtMs, changes = {}) => ({
  binding, status, sequence, observedAtMs, leftAtMs: 1_800, ...changes,
})
const bound = newAutoStopState(binding)
const apply = (state, observation, active = binding, now = observation.observedAtMs) =>
  observeMeetingForAutoStop(state, observation, active, now)
const joined = apply(bound, sample('joined', 1, 1_000)).state
const left = apply(joined, sample('left', 2, 2_000)).state

test('stops once after two fresh observations of a verified local departure', () => {
  assert.equal(apply(joined, sample('left', 2, 2_000)).stop, false)
  assert.equal(apply(left, sample('left', 3, 9_999)).stop, false)
  const result = apply(left, sample('left', 3, 10_000))
  assert.equal(result.stop, true)
  assert.equal(apply(result.state, sample('left', 4, 11_000)).stop, false)
})

test('a call not seen joined cannot stop a recording', () => {
  const first = apply(bound, sample('left', 2, 2_000))
  assert.equal(apply(first.state, sample('left', 3, 10_000)).stop, false)
})

test('ignores another participant, call occurrence, thread or recording attempt', () => {
  for (const change of [{localSession:'other'}, {conference:'next'}, {threadId:3}, {attempt:'restarted'}]) {
    assert.equal(apply(left, sample('left', 3, 10_000, {binding:{...binding,...change}})).stop, false)
    assert.equal(apply(left, sample('left', 3, 10_000), {...binding,...change}).stop, false)
  }
  assert.equal(apply(left, sample('left', 3, 10_000), null).stop, false)
})

test('rejoin prevents a prior departure from stopping the capture', () => {
  const rejoined = apply(left, sample('joined', 3, 5_000)).state
  assert.equal(apply(rejoined, sample('left', 4, 12_000)).stop, false)
})

test('permission loss or dropped connection does not mean leave', () => {
  const unknown = apply(left, sample('unknown', 3, 5_000)).state
  assert.equal(apply(unknown, sample('left', 4, 12_000)).stop, false)
})

test('does not confirm replayed, stale, future, or excessively delayed evidence', () => {
  assert.equal(apply(left, sample('left', 2, 10_000)).stop, false)
  assert.equal(apply(left, sample('left', 3, 10_000), binding, 30_000).stop, false)
  assert.equal(apply(left, sample('left', 3, 10_000), binding, 9_000).stop, false)
  assert.equal(apply(left, sample('left', 3, 18_000)).stop, false)
})

test('changing departure or missing departure time requires new proof', () => {
  assert.equal(apply(left, sample('left', 3, 10_000, {leftAtMs:9_800})).stop, false)
  assert.equal(apply(left, sample('left', 3, 10_000, {leftAtMs:undefined})).stop, false)
})

test('new ID on verified local rejoin retires an ended session without stopping', () => {
  const replacement = {...binding, localSession:'session-b'}
  const result = apply(left, sample('local-rejoined', 3, 5_000, {binding:replacement}), replacement)
  assert.equal(result.stop, false)
  assert.equal(result.state.binding.localSession, 'session-b')
  assert.equal(apply(result.state, sample('left', 4, 10_000), replacement).stop, false)
  assert.equal(apply(result.state, sample('left', 4, 10_000), binding).stop, false)
  const bLeft = apply(result.state, sample('left', 4, 11_000, {binding:replacement,leftAtMs:10_500}), replacement)
  assert.equal(bLeft.stop, false)
  assert.equal(apply(bLeft.state, sample('left', 5, 19_000, {binding:replacement,leftAtMs:10_500}), replacement).stop, true)
})

test('another same-account device cannot be adopted; ambiguity cancels pending departure', () => {
  const phone = {...binding, localSession:'phone-session'}
  const rejected = apply(left, sample('local-rejoined', 3, 5_000, {binding:phone}), binding)
  assert.equal(rejected.state.binding.localSession, 'session-a')
  const ambiguous = apply(rejected.state, sample('session-ambiguous', 3, 5_000, {binding:phone}))
  assert.equal(ambiguous.state.joinedAtMs, null)
  assert.equal(apply(ambiguous.state, sample('left', 4, 10_000)).stop, false)
})

test('session change cannot rebind across a different capture or conference', () => {
  for (const change of [{attempt:'other'}, {conference:'other'}, {threadId:3}]) {
    const other = {...binding, localSession:'session-b', ...change}
    assert.deepEqual(apply(left, sample('local-rejoined', 3, 5_000, {binding:other}), other), { state:left, stop:false })
  }
})

test('changed active session invalidates old departure even without a fresh rejoin observation', () => {
  const replacement = {...binding, localSession:'session-b'}
  const result = apply(left, sample('left', 2, 5_000), replacement)
  assert.equal(result.state.joinedAtMs, null)
  assert.equal(apply(result.state, sample('left', 4, 10_000), binding).stop, false)
})
