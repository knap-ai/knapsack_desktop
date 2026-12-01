// @vitest-environment jsdom
import React from 'react'
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'

import NotificationWindow from './index'

const fixtures = vi.hoisted(() => ({
  deliver: undefined as ((event: { payload: object }) => void) | undefined,
  invoke: vi.fn(async () => undefined),
}))

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (_event: string, callback: NonNullable<typeof fixtures.deliver>) => {
    fixtures.deliver = callback
    return () => { fixtures.deliver = undefined }
  }),
}))
vi.mock('@tauri-apps/api/tauri', () => ({ invoke: fixtures.invoke }))

afterEach(async () => {
  cleanup()
  await Promise.resolve()
  fixtures.invoke.mockClear()
})

test('long notification briefs preserve the whole text and keep actions outside the scroll region', async () => {
  render(React.createElement(NotificationWindow))
  const ending = 'Last action: confirm the meeting owner.'
  const lines = Array.from({ length: 18 }, (_, i) => 'Line ' + i + ': review the current plan.')
  await act(async () => {
    fixtures.deliver?.({ payload: {
      event_id: 'meeting-1', title: 'Meeting', time: 'In 15 minutes',
      brief: [...lines, ending].join('\n'),
      button_configs: [{ buttonText: 'Join', buttonHandler: 'join' }],
    } })
  })
  const brief = screen.getByRole('region', { name: 'Meeting notification brief' })
  expect(brief.tabIndex).toBe(0)
  expect(brief.className).toContain('overflow-y-auto')
  expect(within(brief).getByText(/Last action:/).textContent).toBe([...lines, ending].join('\n'))
  expect(brief.contains(screen.getByRole('button', { name: 'Join' }))).toBe(false)
  fireEvent.click(screen.getByRole('button', { name: 'Dismiss notification' }))
  expect(fixtures.invoke).toHaveBeenCalledExactlyOnceWith('close_notification_window')
})
