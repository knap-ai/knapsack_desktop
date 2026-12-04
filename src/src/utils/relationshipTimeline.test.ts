import type { RelationshipSource, WorkspaceDocument } from 'src/api/workspaces'
import { expect, it } from 'vitest'

import {
  buildRelationshipTimeline,
  safeTimelineDestination,
  workspaceDisplayName,
} from './relationshipTimeline'

const doc = (id: number, title: string) =>
  ({
    id,
    documentName: title,
    sourceType: 'email',
    sourceId: String(id),
    createdAt: 1900000000,
    summary: 'Saved summary',
    tags: null,
    autoTags: null,
  }) as WorkspaceDocument
const source = (id: number, occurredAt: number | null, account = 'a@example.test') =>
  ({
    documentId: id,
    sourceId: String(id),
    kind: 'email',
    occurredAt,
    dateKind: 'occurred',
    url: null,
    account,
    available: true,
  }) as RelationshipSource
it('uses proper saved or evidence names for people and project titles', () => {
  expect(
    workspaceDisplayName({ name: 'alex@example.test', entityType: 'person' }, 'Alex Rivera'),
  ).toBe('Alex Rivera')
  expect(workspaceDisplayName({ name: 'Corrected Name', entityType: 'person' }, 'Old Name')).toBe(
    'Corrected Name',
  )
  expect(workspaceDisplayName({ name: 'alex@example.test', entityType: 'person' })).toBe(
    'Unnamed contact',
  )
  expect(workspaceDisplayName({ name: 'North Star', entityType: 'project' })).toBe('North Star')
})
it('orders by evidence date, leaves unknown dates last and suggests size without inventing outcomes', () => {
  const story = buildRelationshipTimeline(
    [doc(1, 'Partnership proposal'), doc(2, 'Check in'), doc(3, 'Undated')],
    [source(1, 1800000000), source(2, 1700000000), source(3, null)],
  )
  expect(story.map(item => item.title)).toEqual(['Check in', 'Partnership proposal', 'Undated'])
  expect(story[1].significance).toBe('major')
  expect(story[2].date).toBeNull()
})
it('groups exact provider threads across weeks but never across inboxes or unrelated equal subjects', () => {
  const start = Date.UTC(2026, 10, 16) / 1000
  const gmail = (id: number, date: number, account: string, thread: string) => ({
    ...source(id, date, account),
    url: `https://mail.google.com/mail/?authuser=${encodeURIComponent(account)}#all/${thread}`,
  })
  const same = 'Project kickoff'
  const notes = {
    ...doc(6, same),
    sourceType: 'meeting',
    summary: 'The team agreed to send the scope for review, not to approve it.',
  }
  const story = buildRelationshipTimeline(
    [doc(1, same), { ...doc(2, `Re: ${same}`), summary: 'A reply with a revised proposal.' }, doc(3, same), doc(4, same), doc(5, same), notes],
    [
      gmail(1, start, 'a@example.test', 'thread1'),
      gmail(2, start + 8 * 86400, 'a@example.test', 'thread1'),
      gmail(3, start + 3600, 'b@example.test', 'thread1'),
      gmail(4, start + 3600, 'a@example.test', 'separate-thread'),
      { ...source(5, start + 3600), kind: 'calendar' },
      { ...source(6, start + 3600), kind: 'meeting' },
    ],
  )
  expect(story).toHaveLength(5)
  const chapter = story.find(item => item.sources.some(item => item.document.id === 1))
  expect(chapter?.sources.map(item => item.document.id)).toEqual([1, 2])

  expect(chapter?.beats.map(beat => beat.summary)).toEqual(['Saved summary', 'A reply with a revised proposal.'])
  expect(story.find(item => item.sources[0].document.id === 6)?.beats[0].summary).toBe(notes.summary)
})
it('rejects executable or credential-bearing source links', () => {
  for (const value of [
    'javascript:alert(1)',
    'data:text/html,x',
    'file:///etc/passwd',
    'https://user:secret@example.test',
    'http://localhost:8897/delete',
    '/tmp/script.sh',
  ])
    expect(safeTimelineDestination(value)).toBeNull()
  expect(
    safeTimelineDestination('https://mail.google.com/mail/?authuser=a%40example.test#all/id')?.kind,
  ).toBe('web')
  expect(safeTimelineDestination('/tmp/report.pdf')?.kind).toBe('file')
})

it('leads with the opening and includes the latest distinct dated changes without rewriting originals', () => {
  const summaries = [
    'Riley Example is requesting a meeting.',
    'Riley Example asked to change the agenda.',
    'Riley Example suggested a Friday call.',
    'Riley Example confirmed only receipt, not a date.',
  ]
  const documents = summaries.map((summary, i) => ({ ...doc(i + 1, 'Topic'), summary })).reverse()
  const sources = summaries.map((_, i) => ({
    ...source(i + 1, 1700000000 + i * 86400),
    url: 'https://mail.google.com/mail/?authuser=a%40example.test#all/abc',
    readerSenderName: i === 0 ? 'Riley Example' : null,
  }))
  const [chapter] = buildRelationshipTimeline(documents, sources)
  expect(chapter.beats.map(beat => [beat.source.evidence.documentId, beat.summary])).toEqual([
    [1, 'You are requesting a meeting.'],
    [3, summaries[2]],
    [4, summaries[3]],
  ])
  expect(chapter.sources).toHaveLength(4)
  expect(chapter.lastDate).toBe(sources[3].occurredAt)
  expect(documents.map(document => document.summary)).toEqual([...summaries].reverse())
})
it('keeps prose unchanged when actor, source, or sentence attribution is ambiguous', () => {
  for (const [meta, summary] of [
    [{ readerSenderName: null }, 'Riley Example asked for numbers.'],
    [{ readerSenderName: 'Riley Example', kind: 'meeting' }, 'Riley Example asked for numbers.'],
    [{ readerSenderName: 'Riley Example', available: false }, 'Riley Example asked for numbers.'],
    [{ readerSenderName: 'Riley Example' }, '“Riley Example asked for numbers.”'],
    [{ readerSenderName: 'Riley Example' }, 'Riley Example and Casey confirmed receipt.'],
    [{ readerSenderName: 'Riley Example' }, 'Casey said Riley Example confirmed receipt.'],
  ] as const) {
    const [chapter] = buildRelationshipTimeline([{ ...doc(1, 'Topic'), summary }],
      [{ ...source(1, 1700000000), ...meta }])
    expect(chapter.beats[0].summary).toBe(summary)
  }
})
