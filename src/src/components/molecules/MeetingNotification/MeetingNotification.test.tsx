// @vitest-environment jsdom
import React from 'react'
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { afterEach, expect, test, vi } from 'vitest'

import NotificationWindow, { NOTIFICATION_MAX_AGE_MS } from './index'

const fixtures = vi.hoisted(() => ({
  deliver: undefined as ((event: { payload: object }) => void) | undefined,
  invoke: vi.fn(async (_command: string, _args?: object): Promise<void> => undefined),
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
  vi.useRealTimers()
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

async function deliver(title: string) {
  await act(async () => {
    fixtures.deliver?.({ payload: {
      event_id: title, title, time: 'In 5 minutes',
      button_configs: [{ buttonText: 'Join', buttonHandler: 'join' }],
    } })
  })
}

test('an unattended popup closes natively and the same surface can show a later reminder', async () => {
  vi.useFakeTimers()
  render(React.createElement(NotificationWindow))
  await deliver('Old reminder')
  await act(async () => { await vi.advanceTimersByTimeAsync(NOTIFICATION_MAX_AGE_MS - 1) })
  expect(fixtures.invoke).not.toHaveBeenCalled()
  await act(async () => { await vi.advanceTimersByTimeAsync(1) })
  expect(fixtures.invoke).toHaveBeenCalledExactlyOnceWith('close_notification_window')

  await deliver('New reminder')
  expect(screen.getByRole('heading', { name: 'New reminder' })).toBeTruthy()
  expect(screen.queryByRole('heading', { name: 'Old reminder' })).toBeNull()
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Join' })) })
  expect(fixtures.invoke).toHaveBeenCalledWith('emit_event', {
    event: 'notification_handler',
    payload: { meetingId: 'New reminder', buttonHandler: 'join' },
  })
  expect(fixtures.invoke.mock.calls.filter(([command]) => command === 'close_notification_window')).toHaveLength(2)
})

test('reusing the window gives the new notification its full lifetime', async () => {
  vi.useFakeTimers()
  render(React.createElement(NotificationWindow))
  await deliver('First reminder')
  await act(async () => { await vi.advanceTimersByTimeAsync(NOTIFICATION_MAX_AGE_MS - 1) })
  await deliver('Replacement reminder')
  await act(async () => { await vi.advanceTimersByTimeAsync(1) })
  expect(fixtures.invoke).not.toHaveBeenCalled()
  await act(async () => { await vi.advanceTimersByTimeAsync(NOTIFICATION_MAX_AGE_MS - 1) })
  expect(fixtures.invoke).toHaveBeenCalledExactlyOnceWith('close_notification_window')
})

test('expiry never interrupts an action already in progress', async () => {
  vi.useFakeTimers()
  let activate!: () => void
  fixtures.invoke.mockImplementationOnce(() => new Promise<void>(resolve => { activate = resolve }))
  render(React.createElement(NotificationWindow))
  await deliver('Upcoming meeting')
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Join' })) })
  await act(async () => { await vi.advanceTimersByTimeAsync(NOTIFICATION_MAX_AGE_MS) })
  expect(fixtures.invoke).toHaveBeenCalledExactlyOnceWith('activate_main_window_from_notification')
  await act(async () => { activate() })
  expect(fixtures.invoke.mock.calls.map(([command]) => command)).toEqual([
    'activate_main_window_from_notification', 'emit_event', 'close_notification_window',
  ])
})
