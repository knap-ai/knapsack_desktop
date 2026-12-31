import { useCallback, useEffect, useState } from 'react'
import { invoke } from '@tauri-apps/api/tauri'
import { listen } from '@tauri-apps/api/event'
import { appWindow } from '@tauri-apps/api/window'
import { isRecordingStatus } from 'src/api/recording'
import { SnapshotIcon, supportsMeetingSnapshots } from 'src/components/molecules/MeetingSnapshots'

function RecordingIndicator() {
  const [elapsed, setElapsed] = useState(0)
  const [isDragging, setIsDragging] = useState(false)
  const [isActive, setIsActive] = useState(false)
  const [stopPending, setStopPending] = useState(false)
  const [captureId, setCaptureId] = useState<string | null>(null)
  const [warning, setWarning] = useState<{ captureId: string; seconds: number } | null>(null)
  const [continuePending, setContinuePending] = useState(false)
  const [stopError, setStopError] = useState<string | null>(null)

  const [snapshotThread, setSnapshotThread] = useState<number | null>(null)
  const [snapshotBusy, setSnapshotBusy] = useState(false)
  const [snapshotStatus, setSnapshotStatus] = useState('')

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
        setCaptureId(active && status.captureId ? status.captureId : null)
        setWarning(active && status.captureId && status.safetyWarningSeconds
          ? { captureId: status.captureId, seconds: status.safetyWarningSeconds } : null)
        setSnapshotThread(active && typeof status.threadId === 'number' ? status.threadId : null)
        if (!active) await invoke('hide_inactive_recording_indicator')
      } catch {
        // A transient status failure is not evidence that capture stopped.
      } finally {
        checking = false
      }
    }
    const unlistenStart = listen('recording-indicator-show', () => {
      captureEpoch += 1
      setElapsed(0)
      setCaptureId(null)
      setWarning(null)
      setStopError(null)
      setSnapshotStatus('')
      void refresh()
    })
    const unlistenStop = listen('recording-indicator-hide', () => {
      // A queued event is only a hint: native status determines visibility.
      void refresh()
    })
    void refresh()
    const statusInterval = setInterval(refresh, 1000)
    return () => {
      disposed = true
      clearInterval(statusInterval)
      unlistenStart.then(fn => fn())
      unlistenStop.then(fn => fn())
    }
  }, [])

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
    if ((e.target as HTMLElement).closest('button')) return
    setIsDragging(true)
    appWindow.startDragging()
  }, [])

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
      const snapshot = await invoke('take_meeting_snapshot', { threadId: snapshotThread })
      setSnapshotStatus(snapshot ? 'Snapshot saved to this meeting on this Mac.' : '')
    } catch (error) {
      setSnapshotStatus(String(error))
    } finally {
      setSnapshotBusy(false)
    }
  }

  const handleContinue = async (e: React.MouseEvent) => {
    e.stopPropagation()
    if (!warning || continuePending) return
    setContinuePending(true)
    try {
      await invoke('continue_recording', { captureId: warning.captureId })
    } catch (error) {
      setStopError(String(error))
    } finally {
      setContinuePending(false)
    }
  }

  const handleStop = useCallback(async (e: React.MouseEvent) => {
    e.stopPropagation()
    if (stopPending || !captureId) return
    setStopPending(true)
    setStopError(null)
    try {
      // The native command resolves the active thread and opens it before
      // requesting Stop. A chat/sidebar route need not have a meeting listener.
      await invoke('emit_stop_events', { captureId })
    } catch (error) {
      setStopError(`Could not stop recording: ${String(error)}`)
    } finally {
      setStopPending(false)
    }
  }, [stopPending, captureId])

  return (
    <div
      style={{
        display: 'flex',
        width: '100%',
        height: '100%',
        alignItems: 'center',
        justifyContent: 'center',
        background: 'transparent',
        cursor: 'grab',
      }}
      onMouseDown={handleMouseDown}
      onClick={handleClick}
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
          boxShadow: '0 4px 20px rgba(0,0,0,0.12), 0 1px 4px rgba(0,0,0,0.08), 0 0 0 1px rgba(0,0,0,0.04)',
          fontFamily: "'Inter', -apple-system, sans-serif",
          userSelect: 'none',
        }}
      >
        {/* Knapsack logo */}
        <img
          src="/assets/images/knap-logo-medium.png"
          alt="Knapsack"
          style={{ width: 25, height: 25, flexShrink: 0, objectFit: 'contain' }}
        />

        {/* Replace only the waveform with the safety action; preserve pill size. */}
        {warning ? (
          <button type="button" aria-label="Continue recording for another 12 hours"
            title={`Stops in ${Math.ceil(warning.seconds / 60)} min unless continued`}
            disabled={continuePending || stopPending}
            onClick={handleContinue}
            style={{ height: 14, padding: 0, border: 0, fontSize: 10, color: '#456421', background: 'transparent', cursor: 'pointer' }}>
            Keep
          </button>
        ) : <div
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
              style={{
                width: 3,
                borderRadius: 2,
                background: '#6B7A2F',
                animation: `waveform-bounce 2s ease-in-out ${delay}ms infinite`,
              }}
            />
          ))}
        </div>}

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
          {warning ? `${Math.ceil(warning.seconds / 60)}m left` : formatElapsed(elapsed)}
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
          onClick={handleStop}
          aria-label="Stop recording"
          disabled={stopPending || !captureId}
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

      <style>{`
        @keyframes waveform-bounce {
          0%, 100% { height: 4px; }
          50% { height: 10px; }
        }
      `}</style>
    </div>
  )
}

export default RecordingIndicator
