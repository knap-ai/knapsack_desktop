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
