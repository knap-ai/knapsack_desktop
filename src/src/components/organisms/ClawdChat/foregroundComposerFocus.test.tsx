// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { scheduleForegroundComposerFocus } from './useAssistantControls'

describe('foreground composer focus', () => {
  let host: HTMLDivElement
  let previous: HTMLButtonElement
  let outside: HTMLButtonElement
  let trigger: HTMLButtonElement
  let option: HTMLButtonElement
  let input: HTMLTextAreaElement
  let frame: FrameRequestCallback | undefined

  beforeEach(() => {
    host = document.createElement('div')
    host.innerHTML = '<button data-previous>Open chat</button><button data-outside>Other task</button><section class="ClawdChatRoot"><button data-trigger>Scout options</button><button data-option>Assistant enabled</button><textarea></textarea></section>'
    document.body.append(host)
    previous = host.querySelector('[data-previous]')!
    outside = host.querySelector('[data-outside]')!
    trigger = host.querySelector('[data-trigger]')!
    option = host.querySelector('[data-option]')!
    input = host.querySelector('textarea')!
    previous.focus()
    vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => { frame = callback; return 1 })
    vi.stubGlobal('cancelAnimationFrame', () => { frame = undefined })
  })

  afterEach(() => {
    host.remove()
    vi.unstubAllGlobals()
    frame = undefined
  })

  const flushFrame = () => { const callback = frame; frame = undefined; callback?.(0) }

  it('focuses the composer on ordinary foreground activation', () => {
    scheduleForegroundComposerFocus({ current: input })
    flushFrame()
    expect(document.activeElement).toBe(input)
  })

  it('does not dismiss a disclosure opened before the delayed composer focus', () => {
    scheduleForegroundComposerFocus({ current: input })
    trigger.focus()
    option.focus()
    flushFrame()
    expect(document.activeElement).toBe(option)
  })

  it('preserves existing keyboard focus inside the chat', () => {
    trigger.focus()
    scheduleForegroundComposerFocus({ current: input })
    flushFrame()
    expect(document.activeElement).toBe(trigger)
  })

  it('preserves an explicit focus move outside the chat after scheduling', () => {
    scheduleForegroundComposerFocus({ current: input })
    outside.focus()
    flushFrame()
    expect(document.activeElement).toBe(outside)
  })

  it('cancels the scheduled focus when the chat loses foreground ownership', () => {
    const cancel = scheduleForegroundComposerFocus({ current: input })
    cancel()
    flushFrame()
    expect(document.activeElement).toBe(previous)
  })

  it('does not let a prior frame focus a replacement composer', () => {
    const ref = { current: input }
    scheduleForegroundComposerFocus(ref)
    const replacement = document.createElement('textarea')
    input.replaceWith(replacement)
    ref.current = replacement
    flushFrame()
    expect(document.activeElement).toBe(previous)
  })

  it('does not move focus to a detached composer', () => {
    scheduleForegroundComposerFocus({ current: input })
    input.remove()
    flushFrame()
    expect(document.activeElement).toBe(previous)
  })
})
