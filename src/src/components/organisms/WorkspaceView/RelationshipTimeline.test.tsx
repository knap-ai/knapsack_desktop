// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import type { RelationshipSource, Workspace, WorkspaceDocument } from 'src/api/workspaces'
import { afterEach, expect, it, vi } from 'vitest'

import RelationshipTimeline from './RelationshipTimeline'
import WorkspaceView from './index'
import { PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

const mocks = vi.hoisted(() => ({ open: vi.fn(), get: vi.fn(), timeline: vi.fn() }))
vi.mock('@tauri-apps/api/shell', () => ({ open: mocks.open }))
vi.mock('src/api/workspaces', async original => ({
  ...(await original<typeof import('src/api/workspaces')>()),
  getWorkspace: mocks.get,
  getWorkspaceTimeline: mocks.timeline,
}))
afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})
const documents = [
  {
    id: 1,
    documentName: 'Project kickoff',
    sourceType: 'calendar',
    sourceId: '42',
    summary: 'Agreed scope',
    tags: null,
    autoTags: null,
  },
] as WorkspaceDocument[]
const source = {
  documentId: 1,
  sourceId: '42',
  kind: 'calendar',
  occurredAt: 1700000000,
  dateKind: 'occurred',
  url: null,
  available: true,
  account: 'test@example.test',
} as RelationshipSource
it('opens the exact source only on explicit click', () => {
  const open = vi.fn().mockResolvedValue(undefined)
  render(
    <RelationshipTimeline
      documents={documents}
      evidence={{ displayName: null, sources: [source], truncated: false }}
      loading={false}
      error={false}
      onRetry={vi.fn()}
      onOpenCalendar={open}
    />,
  )
  expect(open).not.toHaveBeenCalled()
  fireEvent.click(screen.getByRole('button', { name: 'Calendar event ↗' }))
  expect(open).toHaveBeenCalledWith(source)
  expect(mocks.open).not.toHaveBeenCalled()
})
it('recovers evidence loading without inventing a story', () => {
  const retry = vi.fn()
  render(
    <RelationshipTimeline
      documents={documents}
      evidence={null}
      loading={false}
      error={true}
      onRetry={retry}
    />,
  )
  expect(screen.queryByRole('heading', { name: 'Project kickoff' })).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: 'Retry timeline' }))
  expect(retry).toHaveBeenCalledOnce()
})

it('uses Timeline for a project rather than a person relationship', () => {
  render(<RelationshipTimeline person={false} documents={documents} evidence={{displayName:null,sources:[source],truncated:false}} loading={false} error={false} onRetry={vi.fn()} />)
  expect(screen.getByRole('region', {name:'Timeline'})).toBeTruthy()
  expect(screen.queryByRole('region', {name:'Relationship timeline'})).toBeNull()
})
it('labels future evidence as upcoming rather than an accomplished milestone', () => {
 render(<RelationshipTimeline person={false} documents={documents} evidence={{displayName:null,sources:[{...source,occurredAt:4102444800}],truncated:false}} loading={false} error={false} onRetry={vi.fn()} />)
 expect(screen.getByText('Upcoming')).toBeTruthy()
 expect(screen.queryByText('Milestone')).toBeNull()
})

it('renders the exact reader-sent opening and later reply in source order', () => {
  const email = {
    ...source, sourceId: '1', kind: 'email', url: 'https://mail.google.com/mail/?authuser=test%40example.test#all/topic',
    readerSenderName: 'Riley Example',
  }
  render(<RelationshipTimeline documents={[
    { ...documents[0], sourceType: 'email', sourceId: '1', summary: 'Riley Example requested 30 minutes.' },
    { ...documents[0], id: 2, sourceType: 'email', sourceId: '2', summary: 'Casey offered a window but did not confirm.' },
  ]} evidence={{ displayName: null, sources: [email, {
    ...email, documentId: 2, sourceId: '2', occurredAt: 1700086400, readerSenderName: null,
  }], truncated: false }} loading={false} error={false} onRetry={vi.fn()} />)
  const beats = screen.getByRole('list', {name: 'Saved progression'})
  expect(beats.textContent).toMatch(/You requested 30 minutes\..*Casey offered a window but did not confirm\./)
  expect(screen.getAllByRole('link', { name: 'Email ↗' })).toHaveLength(2)
  expect(mocks.open).not.toHaveBeenCalled()
})

it('personalizes Library → person → Timeline without leaking the previous profile into the mounted screen', async () => {
  const email = {
    ...source,
    sourceId: '1',
    kind: 'email',
    url: 'https://mail.google.com/mail/?authuser=test%40example.test#all/chapter',
    readerSenderName: 'Riley Example',
  }
  const person = {
    uuid: 'synthetic-lib-person',
    name: 'Casey Example',
    entityType: 'person',
    entityKey: 'casey@example.test',
    documents: [{ ...documents[0], sourceId: '1', sourceType: 'email',
      summary: 'Riley Example is requesting 30 minutes with Casey.' }],
  } as Workspace
  mocks.get.mockResolvedValue({ success: true, data: person })
  mocks.timeline.mockResolvedValue({ displayName: null, sources: [email], truncated: false })
  render(<WorkspaceView workspace={person} onBack={vi.fn()} />)
  fireEvent.click(screen.getByRole('button', { name: 'Timeline' }))
  expect(await screen.findByText('You are requesting 30 minutes with Casey.')).toBeTruthy()
  fireEvent(window, new Event(PROFILE_CHANGED_EVENT))
  await waitFor(() => expect(screen.queryByText('You are requesting 30 minutes with Casey.')).toBeNull())
  expect(person.documents?.[0]?.summary).toBe('Riley Example is requesting 30 minutes with Casey.')
})
