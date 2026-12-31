import { invoke } from '@tauri-apps/api/tauri'
import React, { useRef, useState } from 'react'
interface HeaderRecordingProps { isPaused: boolean; onOpenMeeting: () => void; compact?: boolean; captureId?: string | null }
const HeaderRecording: React.FC<HeaderRecordingProps> = ({ isPaused, onOpenMeeting, compact = false, captureId }) => {
  const stopping = useRef(false)
  const [stopPending, setStopPending] = useState(false)
  const [stopFailed, setStopFailed] = useState(false)
  const requestStop = async () => {
    if (stopping.current || !captureId) return
    stopping.current = true
    setStopPending(true)
    setStopFailed(false)
    try { await invoke('emit_stop_events', { captureId }) }
    catch { setStopFailed(true) }
    finally { stopping.current = false; setStopPending(false) }
  }
  const status = isPaused ? 'Recording paused' : 'Recording'
  const focus = 'focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-indigo-500'
  return (
    <div className={`flex gap-1 rounded-xl border border-zinc-200 bg-white p-1 text-xs text-zinc-700 ${compact ? 'flex-col items-center' : 'w-full items-center justify-between'}`}>
      <span role="status" className="sr-only">{status}</span>
      <button type="button" onClick={onOpenMeeting}
        className={`inline-flex min-h-7 min-w-7 items-center justify-center gap-2 rounded-lg px-1.5 hover:bg-zinc-100 ${focus}`}
        aria-label={`${status}. Open active meeting`} title={`${status} · Open active meeting`}>
        <span aria-hidden="true" className={`h-2 w-2 shrink-0 rounded-full ${isPaused ? 'bg-zinc-500' : 'bg-[#b7342d]'}`} />
        {!compact && <span aria-hidden="true">{isPaused ? 'Paused' : 'Recording'}</span>}
        {!compact && <span aria-hidden="true" className="text-zinc-500">↗</span>}
      </button>
      <button type="button" aria-label={stopFailed ? 'Retry stopping recording' : stopPending ? 'Stopping recording' : 'Stop recording'}
        title={stopFailed ? 'Could not stop. Try again.' : 'Stop recording'}
        className={`inline-flex min-h-7 min-w-7 items-center justify-center gap-1.5 rounded-lg px-1.5 font-medium text-[#a52d28] hover:bg-red-50 disabled:opacity-60 ${focus}`}
        disabled={stopPending || !captureId} aria-busy={stopPending} onClick={() => void requestStop()}>
        <span aria-hidden="true" className="h-2 w-2 rounded-[1px] bg-current" />
        {!compact && <span aria-hidden="true">{stopPending ? 'Stopping…' : 'Stop'}</span>}
      </button>
      {stopFailed && <span role="alert" className="sr-only">Could not stop recording. Try again.</span>}
    </div>
  )
}
export default HeaderRecording
