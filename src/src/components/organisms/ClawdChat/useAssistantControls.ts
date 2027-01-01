import { useEffect, useLayoutEffect, useRef, type RefObject } from 'react'

/** Non-modal disclosure: normal Tab order, Escape return, and outside dismissal. */
export function useAssistantControls(
  open: boolean,
  panel: RefObject<HTMLDivElement>,
  trigger: RefObject<HTMLButtonElement>,
  close: () => void,
) {
  const returnFocusOnClose = useRef(false)
  const closeRef = useRef(close)
  closeRef.current = close
  // Restore after React removes the focused panel from display. WebKit can
  // otherwise release focus during that commit even if focus() just succeeded.
  useLayoutEffect(() => {
    if (open || !returnFocusOnClose.current) return
    returnFocusOnClose.current = false
    const button = trigger.current
    if (button?.isConnected) button.focus({ preventScroll: true })
  }, [open, trigger])
  useEffect(() => {
    if (!open) return
    const inside = (target: EventTarget | null) =>
      panel.current?.contains(target as Node) || trigger.current?.contains(target as Node)
    panel.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus()
    const pointer = (event: MouseEvent) => {
      if (!inside(event.target)) closeRef.current()
    }
    const focus = (event: FocusEvent) => {
      if (!inside(event.target)) closeRef.current()
    }
    const key = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      event.preventDefault()
      event.stopPropagation()
      returnFocusOnClose.current = true
      closeRef.current()
    }
    document.addEventListener('mousedown', pointer)
    document.addEventListener('focusin', focus)
    document.addEventListener('keydown', key)
    return () => {
      document.removeEventListener('mousedown', pointer)
      document.removeEventListener('focusin', focus)
      document.removeEventListener('keydown', key)
    }
  }, [open, panel, trigger])
}

/**
 * Autofocus on foreground activation, unless an intervening interaction
 * already owns focus. In WebKit the scheduled frame may run after the user
 * opens Scout options; focusing the composer then dismisses the menu through
 * its deliberate outside-focus handler. Do not steal that focus.
 */
export function scheduleForegroundComposerFocus(input: RefObject<HTMLTextAreaElement>) {
  const composerAtSchedule = input.current
  const focusedAtSchedule = document.activeElement
  const frame = requestAnimationFrame(() => {
    const composer = input.current
    if (!composer?.isConnected || composer !== composerAtSchedule) return
    const focused = document.activeElement
    const hasMeaningfulFocus = focused && focused !== document.body && focused !== document.documentElement
    if (focused === composer) return
    if (hasMeaningfulFocus && (
      focused !== focusedAtSchedule || composer.closest('.ClawdChatRoot')?.contains(focused)
    )) return
    composer.focus()
  })
  return () => cancelAnimationFrame(frame)
}
