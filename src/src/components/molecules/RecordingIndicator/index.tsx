import { useCallback, useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/tauri'
import { listen } from '@tauri-apps/api/event'
import { appWindow } from '@tauri-apps/api/window'
import { getLiveTranscript, isRecordingStatus } from 'src/api/recording'
import { SnapshotIcon, supportsMeetingSnapshots } from 'src/components/molecules/MeetingSnapshots'

type PreviewPlacement = { side: 'left' | 'right'; pillTop: number; pillHeight: number }
type PreviewLine = { label: string; text: string }
const PREVIEW_OPEN_DELAY = 200
const PREVIEW_CLOSE_DELAY = 220
const LIVE_TRANSCRIPT_POLL_MS = 1800

function toPreviewLines(transcript: string): PreviewLine[] {
  // Keep the existing recorder's source labels; do not infer or name speakers.
  // The existing local endpoint returns Me:/Them: source lines.
  return transcript.split(/\r?\n/).flatMap(line => {
    const value = line.trim()
    if (!value) return []
    const source = /^(Me|Them):\s*(.+)$/.exec(value)
    const label = source?.[1] === 'Me' ? 'Your mic' : source?.[1] === 'Them' ? 'Meeting audio' : 'Transcript'
    return [{ label, text: (source?.[2] ?? value).slice(-800) }]
  }).slice(-12)
}

function RecordingIndicator() {
  const [elapsed, setElapsed] = useState(0)
  const [isDragging, setIsDragging] = useState(false)
  const [isActive, setIsActive] = useState(false)
  const [stopPending, setStopPending] = useState(false)
  const [stopError, setStopError] = useState<string | null>(null)

  const [snapshotThread, setSnapshotThread] = useState<number | null>(null)
  const [snapshotBusy, setSnapshotBusy] = useState(false)
  const [snapshotStatus, setSnapshotStatus] = useState('')
  const [hovering, setHovering] = useState(false)
  const [keyboardFocus, setKeyboardFocus] = useState(false)
  const [previewPinned, setPreviewPinned] = useState(false)
  const [dismissed, setDismissed] = useState(false)
  const [previewPlacement, setPreviewPlacement] = useState<PreviewPlacement | null>(null)
  const [preview, setPreview] = useState<{ threadId: number; generation: number; lines: PreviewLine[] } | null>(null)
  const [captureGeneration, setCaptureGeneration] = useState(0)
  const previewQueue = useRef<Promise<void>>(Promise.resolve())
  const previewScroll = useRef<HTMLDivElement>(null)
  const previewButton = useRef<HTMLButtonElement>(null)
  const followEnd = useRef(true)
  const previewEligible = isActive && snapshotThread !== null && !isDragging && !stopPending && !snapshotBusy
  const wantsPreview = previewEligible && !dismissed && (hovering || keyboardFocus || previewPinned)
  const previewVisible = previewEligible && previewPlacement !== null
  const previewLines = preview && preview.threadId === snapshotThread && preview.generation === captureGeneration ? preview.lines : []

  const dismissPreview = useCallback(() => {
    setDismissed(true)
    setPreviewPinned(false)
  }, [])

  useEffect(() => {
    let cancelled = false
    const enqueue = (update: () => Promise<void>) => {
      previewQueue.current = previewQueue.current.then(update).catch(() => {
        // A window-management failure must never interrupt recording.
        if (!cancelled) setPreviewPlacement(null)
      })
    }
    const timer = setTimeout(() => {
      enqueue(async () => {
        if (cancelled) return
        if (wantsPreview) {
          const next = await invoke<PreviewPlacement | null>('set_recording_preview_open', { open: true })
          if (!cancelled) setPreviewPlacement(next)
        } else {
          setPreviewPlacement(null)
          setPreview(null)
          await invoke('set_recording_preview_open', { open: false })
        }
      })
    }, wantsPreview ? PREVIEW_OPEN_DELAY : previewEligible && !dismissed ? PREVIEW_CLOSE_DELAY : 0)
    return () => { cancelled = true; clearTimeout(timer) }
  }, [wantsPreview, previewEligible, dismissed, snapshotThread, captureGeneration])

  useEffect(() => {
    if (!previewVisible || snapshotThread === null) return
    const controller = new AbortController()
    let pending = false
    followEnd.current = true
    const refresh = async () => {
      if (controller.signal.aborted || pending) return
      pending = true
      try {
        const content = await getLiveTranscript(snapshotThread, controller.signal)
        if (!controller.signal.aborted) setPreview({ threadId: snapshotThread, generation: captureGeneration, lines: toPreviewLines(content) })
      } catch {
        // Keep the last confirmed content on a transient polling error.
      } finally {
        pending = false
      }
    }
    void refresh()
    const interval = setInterval(refresh, LIVE_TRANSCRIPT_POLL_MS)
    return () => { controller.abort(); clearInterval(interval) }
  }, [previewVisible, snapshotThread, captureGeneration])

  useEffect(() => {
    const scroller = previewScroll.current
    if (scroller && followEnd.current) scroller.scrollTop = scroller.scrollHeight
  }, [preview])

  // Listen for recording start/stop events from the main window
  useEffect(() => {
    let disposed = false
    let checking = false
    let captureEpoch = 0
    const refresh = async () => {
      if (checking) return
      checking = true
      const epoch = captureEpoch
      try {
        const status = await isRecordingStatus()
        if (disposed || epoch !== captureEpoch || !status) return
        const active = status.isRecording && !status.isStarting && !status.isStopping
        setIsActive(active)
        setSnapshotThread(active && typeof status.threadId === 'number' ? status.threadId : null)
        if (!active) await invoke('hide_recording_indicator')
      } catch {
        // A transient status failure is not evidence that capture stopped.
      } finally {
        checking = false
      }
    }
    const unlistenStart = listen('recording-indicator-show', () => {
      captureEpoch += 1
      setElapsed(0)
      setCaptureGeneration(generation => generation + 1)
      setPreview(null)
      dismissPreview()
      setStopError(null)
      setSnapshotStatus('')
      void refresh()
    })
    const unlistenStop = listen('recording-indicator-hide', () => {
      captureEpoch += 1
      setIsActive(false)
      setPreview(null)
      dismissPreview()
      void invoke('hide_recording_indicator')
    })
    void refresh()
    const statusInterval = setInterval(refresh, 1000)
    return () => {
      disposed = true
      clearInterval(statusInterval)
      unlistenStart.then(fn => fn())
      unlistenStop.then(fn => fn())
    }
  }, [dismissPreview])

  // Timer that counts up while visible
  useEffect(() => {
    if (!isActive) return
    const interval = setInterval(() => {
      setElapsed(prev => prev + 1)
    }, 1000)
    return () => clearInterval(interval)
  }, [isActive])

  const formatElapsed = (seconds: number) => {
    const m = Math.floor(seconds / 60)
    const s = seconds % 60
    return `${m.toString().padStart(2, '0')}:${s.toString().padStart(2, '0')}`
  }

  // Allow dragging the pill around the screen
  const handleMouseDown = useCallback((e: React.MouseEvent) => {
    if (e.button !== 0 || (e.target as HTMLElement).closest('button')) return
    setIsDragging(true)
    if (previewVisible) {
      dismissPreview()
      setPreviewPlacement(null)
      setPreview(null)
      previewQueue.current = previewQueue.current.then(async () => {
        await invoke('set_recording_preview_open', { open: false })
        await appWindow.startDragging()
      }).catch(() => setIsDragging(false))
    } else {
      void appWindow.startDragging().catch(() => setIsDragging(false))
    }
  }, [dismissPreview, previewVisible])

  const handleClick = useCallback(() => {
    if (!isDragging) {
      invoke('kn_show_app')
    }
    setIsDragging(false)
  }, [isDragging])

  const takeSnapshot = async (e: React.MouseEvent) => {
    e.stopPropagation()
    if (!snapshotThread || snapshotBusy) return
    setSnapshotBusy(true)
    setSnapshotStatus('Select an area. Press Esc to cancel.')
    try {
      if (previewVisible || wantsPreview) {
        dismissPreview()
        setPreviewPlacement(null)
        setPreview(null)
        // The native screenshot picker must never capture this transcript panel.
        const close = previewQueue.current.then(async () => {
          await invoke('set_recording_preview_open', { open: false })
        })
        previewQueue.current = close.catch(() => {})
        await close
      }
      const snapshot = await invoke('take_meeting_snapshot', { threadId: snapshotThread })
      setSnapshotStatus(snapshot ? 'Snapshot saved to this meeting on this Mac.' : '')
    } catch (error) {
      setSnapshotStatus(String(error))
    } finally {
      setSnapshotBusy(false)
    }
  }

  const handleStop = useCallback(async (e: React.MouseEvent) => {
    e.stopPropagation()
    if (stopPending) return
    setStopPending(true)
    setStopError(null)
    try {
      // The native command resolves the active thread and opens it before
      // requesting Stop. A chat/sidebar route need not have a meeting listener.
      await invoke('emit_stop_events')
    } catch (error) {
      setStopError(`Could not stop recording: ${String(error)}`)
    } finally {
      setStopPending(false)
    }
  }, [stopPending])

  return (
    <div
      className="RecordingPillWindow"
      onMouseEnter={() => { setHovering(true); setDismissed(false) }}
      onMouseLeave={() => { setHovering(false); setIsDragging(false) }}
      onBlur={event => {
        if (!event.currentTarget.contains(event.relatedTarget)) {
          setKeyboardFocus(false)
          setPreviewPinned(false)
        }
      }}
      onKeyDown={event => {
        if (event.key === 'Escape' && (previewVisible || wantsPreview)) {
          event.preventDefault()
          previewButton.current?.focus()
          dismissPreview()
        }
      }}
    >
      <div
        className="RecordingPillAnchor"
        onMouseDown={handleMouseDown}
        onClick={handleClick}
        style={previewVisible && previewPlacement ? {
          [previewPlacement.side === 'left' ? 'right' : 'left']: 0,
          top: previewPlacement.pillTop,
          height: previewPlacement.pillHeight,
        } : { inset: 0 }}
      >
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          flexDirection: 'column',
          gap: 4,
          padding: '6px 6px',
          borderRadius: 18,
          background: '#ffffff',
          boxShadow: '0 4px 15px rgba(25,28,32,0.10), 0 1px 3px rgba(25,28,32,0.05)',
          fontFamily: "'Inter', -apple-system, sans-serif",
          userSelect: 'none',
        }}
      >
        {/* Knapsack logo */}
        <button
          ref={previewButton}
          className="RecordingPillLogo"
          type="button"
          aria-label="Live recording transcript"
          aria-expanded={previewVisible}
          aria-controls={previewVisible ? 'recording-live-transcript' : undefined}
          title="Live recording transcript"
          disabled={!previewEligible}
          onFocus={event => {
            if (event.currentTarget.matches(':focus-visible')) {
              setKeyboardFocus(true)
              setDismissed(false)
            }
          }}
          onClick={event => {
            event.stopPropagation()
            if (previewPinned) dismissPreview()
            else { setPreviewPinned(true); setDismissed(false) }
          }}
        >
          <img
            src="/assets/images/knap-logo-medium.png"
            alt=""
            className={isActive ? 'RecordingPillPulse' : undefined}
            style={{ width: 25, height: 25, flexShrink: 0, objectFit: 'contain' }}
          />
        </button>

        {/* Animated waveform bars */}
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            gap: 2,
            height: 14,
          }}
        >
          {[0, 150, 300, 450, 600].map((delay) => (
            <span
              key={delay}
              className="RecordingPillWave"
              style={{
                width: 3,
                borderRadius: 2,
                background: '#6B7A2F',
                animation: `waveform-bounce 2s ease-in-out ${delay}ms infinite`,
              }}
            />
          ))}
        </div>

        {/* Timer */}
        <span
          style={{
            fontSize: 13,
            fontWeight: 500,
            color: '#333333',
            fontVariantNumeric: 'tabular-nums',
            minWidth: 38,
            textAlign: 'center',
          }}
        >
          {formatElapsed(elapsed)}
        </span>

        {supportsMeetingSnapshots() && isActive && snapshotThread !== null && (
          <button
            type="button"
            onClick={takeSnapshot}
            aria-label={snapshotStatus ? `Take meeting snapshot. ${snapshotStatus}` : 'Take meeting snapshot'}
            disabled={snapshotBusy || stopPending}
            title={snapshotStatus || 'Take meeting snapshot'}
            style={{
              display: 'grid', placeItems: 'center', width: 24, height: 24,
              borderRadius: 8, border: 'none', color: '#456421', background: '#EDF3E7',
              cursor: snapshotBusy ? 'wait' : 'pointer', flexShrink: 0, padding: 0,
            }}
          >
            {snapshotStatus.startsWith('Snapshot saved') ? <span aria-hidden="true">✓</span> : <SnapshotIcon />}
          </button>
        )}

        {/* Stop button */}
        <button
          type="button"
          onClick={handleStop}
          aria-label="Stop recording"
          disabled={stopPending}
          style={{
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
            width: 22,
            height: 22,
            borderRadius: '50%',
            border: 'none',
            background: '#ef4444',
            cursor: 'pointer',
            flexShrink: 0,
            padding: 0,
          }}
          title={stopError || (stopPending ? 'Opening recording…' : 'Stop recording')}
        >
          <span
            style={{
              display: 'block',
              width: 8,
              height: 8,
              borderRadius: 1,
              background: '#ffffff',
            }}
          />
        </button>
      </div>
      </div>

      {previewVisible && previewPlacement && (
        <section
          className={`RecordingTranscript RecordingTranscript--${previewPlacement.side}`}
          id="recording-live-transcript"
          aria-labelledby="recording-live-transcript-title"
        >
          <h2 id="recording-live-transcript-title"><span aria-hidden="true" /> Live transcript</h2>
          <div
            ref={previewScroll}
            className="RecordingTranscriptBody"
            tabIndex={0}
            role="region"
            aria-label="Recent transcript lines"
            onFocus={() => setKeyboardFocus(true)}
            onScroll={event => {
              const el = event.currentTarget
              followEnd.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24
            }}
          >
            {previewLines.length ? previewLines.map(({ label, text }, index) => (
              <p key={index}><strong>{label}</strong>{text}</p>
            )) : <p className="RecordingTranscriptEmpty">Waiting for transcribed speech…</p>}
          </div>
        </section>
      )}

      <style>{`
        .RecordingPillWindow { position: relative; width: 100%; height: 100%; }
        .RecordingPillAnchor {
          position: absolute; display: flex; width: 64px; align-items: center;
          justify-content: center; background: transparent; cursor: grab;
        }
        .RecordingPillLogo { border: 0; padding: 0; background: none; cursor: pointer; display: flex; border-radius: 7px; }
        .RecordingPillWindow button:focus-visible, .RecordingTranscriptBody:focus-visible {
          outline: 2px solid #1769d2; outline-offset: 2px;
        }
        .RecordingPillPulse { animation: recording-pill-pulse 2.8s ease-in-out infinite; }
        @keyframes recording-pill-pulse {
          0%, 100% { transform: scale(1); }
          50% { transform: scale(1.09); }
        }
        .RecordingPillWave { height: 5px; }
        .RecordingTranscript {
          position: absolute; inset: 7px 64px 7px 7px; box-sizing: border-box;
          display: flex; flex-direction: column; min-height: 0; overflow: hidden;
          background: rgba(27, 31, 36, 0.96); color: #f3f5f6;
          font: 13px/1.48 -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
          border-radius: 15px; box-shadow: 0 3px 11px rgba(0,0,0,0.17);
          padding: 13px 14px 12px; user-select: text;
        }
        .RecordingTranscript--right { inset: 7px 7px 7px 64px; }
        .RecordingTranscript h2 {
          display: flex; gap: 7px; align-items: center; font-size: 12px; font-weight: 650;
          margin: 0 0 9px; padding: 0 0 9px; border-bottom: 1px solid rgba(255,255,255,0.14);
        }
        .RecordingTranscript h2 span { width: 7px; height: 7px; border-radius: 50%; background: #ff6560; }
        .RecordingTranscriptBody { min-height: 0; overflow-y: auto; overscroll-behavior: contain; scrollbar-color: #7a8591 transparent; }
        .RecordingTranscriptBody p { margin: 0 8px 10px 0; overflow-wrap: anywhere; }
        .RecordingTranscriptBody strong { display: block; font-size: 11px; color: #b8cadb; margin-bottom: 1px; }
        .RecordingTranscriptBody .RecordingTranscriptEmpty { color: #c1c8ce; }
        @media (prefers-reduced-motion: reduce) {
          .RecordingPillPulse, .RecordingPillWave { animation: none !important; }
        }
        @keyframes waveform-bounce {
          0%, 100% { height: 4px; }
          50% { height: 10px; }
        }
      `}</style>
    </div>
  )
}

export default RecordingIndicator
