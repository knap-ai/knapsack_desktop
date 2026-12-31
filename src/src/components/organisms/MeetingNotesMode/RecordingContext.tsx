import { postMeetingSourceId } from 'src/utils/postMeetingSource'
import { privacyModeStatus } from 'src/utils/privacyMode'
import { getLocalSpeechStatus } from 'src/utils/localSpeech'
import React, { createContext, ReactNode, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react'

import { isRecordingStatus, pauseRecord, startRecord, stopRecord } from 'src/api/recording'
import { Meeting } from 'src/hooks/dataSources/useCalendar'
import { logError } from 'src/utils/errorHandling'
import KNAnalytics from 'src/utils/KNAnalytics'

import { emit } from '@tauri-apps/api/event'
import { invoke } from '@tauri-apps/api/tauri'

export interface RecordingContextProps {
  isRecording: (threadId: number) => boolean
  setIsRecording: (threadId: number, isRecording: boolean) => void
  activeRecordingThreadId: number | null
  startingRecordingThreadId: number | null
  isLoadingNotes: (threadId: number) => boolean
  startRecording: (
    setFeedIsRecording: (isRecording: boolean | undefined) => void,
    saveTranscript: boolean,
    threadId: number,
    feedItemId?: number,
    eventId?: number,
    _eventUrl?: string,
    isStart?: boolean,
  ) => Promise<void>
  stopRecording: (
    fetchNotes: () => Promise<string | null>,
    setFeedIsRecording: (isRecording: boolean | undefined) => void,
    synthesizeContent: (
      threadId: number,
      userNotes: string,
      meeting: Meeting | undefined,
    ) => Promise<void>,
    _saveNotes: (threadId: number, notes: string) => Promise<void>,
    checkTranscriptSaved: () => Promise<void>,
    notesMarkdown: string,
    threadId: number,
    saveTranscript: boolean,
    meeting: Meeting | undefined,
    eventId?: number,
    onConfirmedStop?: () => void,
    captureId?: string,
  ) => Promise<void>
  isAnyRecording: boolean
  activeCaptureId?: string | null
  captureSafetyWarning?: { captureId: string; seconds: number } | null
  pauseRecording: () => Promise<void>
  isPaused: boolean
  generateNotes: (
    threadId: number,
    synthesizeContent: (
      threadId: number,
      userNotes: string,
      meeting: Meeting | undefined,
    ) => Promise<void>,
    _saveNotes: (threadId: number, notes: string) => Promise<void>,
    notesMarkdown: string,
    meeting: Meeting | undefined
  ) => Promise<void>
  hasSynthesized: (threadId: number) => boolean
}

interface RecordingProviderProps {
  children: ReactNode
}

const RecordingContext = createContext<RecordingContextProps | undefined>(undefined)

export const RecordingProvider: React.FC<RecordingProviderProps> = ({ children }) => {
  const [isRecordingStates, setIsRecordingStates] = useState<Map<number, boolean>>(new Map())
  const [loadingStates, setLoadingStates] = useState<Map<number, boolean>>(new Map())
  const [hasSynthesizedState, setHasSynthesizedState] = useState<Map<number, boolean>>(new Map())
  const [isAnyRecording, setIsAnyRecording] = useState(false)
  const [activeCaptureId, setActiveCaptureId] = useState<string | null>(null)
  const [captureSafetyWarning, setCaptureSafetyWarning] = useState<{ captureId: string; seconds: number } | null>(null)
  const [activeRecordingThreadId, setActiveRecordingThreadId] = useState<number | null>(null)
  const activeRecordingThreadIdRef = useRef<number | null>(null)
  const [isPaused, setIsPaused] = useState(false)
  const isStartingRef = useRef(false)
  const [startingRecordingThreadId, setStartingRecordingThreadId] = useState<number | null>(null)

  const hasSynthesized = useCallback((threadId: number) => {
    return hasSynthesizedState.get(threadId) || false
  }, [hasSynthesizedState])

  const setHasSynthesized = useCallback((threadId: number, isSynthesizing: boolean) => {
    setHasSynthesizedState(prev => new Map(prev).set(threadId, isSynthesizing))
  }, [])

  const isLoadingNotes = useCallback((threadId: number) => {
    return loadingStates.get(threadId) || false
  }, [loadingStates])

  const setLoadingState = useCallback((threadId: number, isLoading: boolean) => {
    setLoadingStates(prev => new Map(prev).set(threadId, isLoading))
  }, [])

  const isRecording = useCallback((threadId: number) => {
    return isRecordingStates.get(threadId) || false
  }, [isRecordingStates])

  const setIsRecording = useCallback((threadId: number, isRecording: boolean) => {
    setIsRecordingStates(prev => {
      if ((prev.get(threadId) || false) === isRecording) return prev
      const newMap = new Map(prev)
      if (isRecording) {
        // The native capture service supports one active recording. If capture
        // moved to another thread, clear every stale CTA before marking it.
        newMap.forEach((_value, key) => newMap.set(key, false))
      }
      newMap.set(threadId, isRecording)
      setIsAnyRecording(Array.from(newMap.values()).some(Boolean))
      return newMap
    })
    setActiveRecordingThreadId(prev => {
      const next = isRecording ? threadId : prev === threadId ? null : prev
      activeRecordingThreadIdRef.current = next
      return next
    })
  }, [])

  // Native capture is authoritative. Recording can start from the calendar
  // sidebar or an automatic capture path that does not call this provider's
  // startRecording method. Reconcile active native capture into the shared UI
  // state so every Start/Join CTA becomes Stop/Pause and the correct event is
  // highlighted. Stop remains owned by stopRecording to preserve synthesis.
  useEffect(() => {
    let disposed = false
    let checking = false
    const reconcile = async () => {
      if (checking) return
      checking = true
      try {
        const native = await isRecordingStatus()
        if (!disposed && native) {
          setActiveCaptureId(native.isRecording && native.captureId ? native.captureId : null)
          const warning = native.isRecording && native.captureId && native.safetyWarningSeconds
            ? { captureId: native.captureId, seconds: native.safetyWarningSeconds } : null
          setCaptureSafetyWarning(previous => previous?.captureId === warning?.captureId && previous?.seconds === warning?.seconds ? previous : warning)
        }
        if (!disposed && native && native.isRecording && native.threadId != null) {
          setIsRecording(native.threadId, true)
        } else if (
          !disposed && native && !native.isRecording && !native.isStarting && !native.isStopping &&
          activeRecordingThreadIdRef.current != null
        ) {
          setIsRecording(activeRecordingThreadIdRef.current, false)
        }
      } catch {
        // A transient local-server failure is not evidence that capture stopped.
      } finally {
        checking = false
      }
    }
    void reconcile()
    const timer = window.setInterval(reconcile, 1000)
    return () => { disposed = true; window.clearInterval(timer) }
  }, [setIsRecording])

  const startRecording = useCallback(async (
    setFeedIsRecording: (isRecording: boolean | undefined) => void,
    saveTranscript: boolean,
    threadId: number,
    feedItemId?: number,
    eventId?: number,
    _eventUrl?: string,
    isStart: boolean = false,
  ) => {
    if (isStartingRef.current) {
      return
    }
    isStartingRef.current = true
    setStartingRecordingThreadId(threadId)
    try {
      if (privacyModeStatus().inference === 'local-only' && !(await getLocalSpeechStatus()).ready) {
        window.dispatchEvent(new Event('open-privacy-setup'))
        throw new Error('Download on-device speech in the Privacy window, then start recording. No audio has been recorded yet.')
      }
      // Check macOS permissions before attempting to record.
      // This must succeed or recording is blocked — we never silently proceed
      // without verified permissions.
      console.info(`[Recording] startRecording threadId=${threadId} isStart=${isStart}`)
      try {
        const permissions = await invoke<{
          microphone: boolean
          screen_recording: boolean
          all_granted: boolean
          os_update_required?: boolean
          os_update_message?: string
        }>('check_audio_permissions')

        console.info(`[Recording] permissions: mic=${permissions.microphone} screen=${permissions.screen_recording} all=${permissions.all_granted}`)

        if (permissions.os_update_required) {
          const message = permissions.os_update_message || 'Meeting notes require macOS 14.2 (Sonoma) or later. Please update your operating system to use this feature.'
          logError(
            new Error('macOS update required'),
            {
              additionalInfo: message,
              error: 'os_update_required',
            },
            true,
          )
          throw new Error(message)
        }

        if (!permissions.microphone) {
          const message = 'Recording requires Microphone permission. Please grant access in System Settings > Privacy & Security, then try again.'

          // Clear stale localStorage so AudioPermissionChecker re-shows
          localStorage.removeItem('micPermissionGranted')
          localStorage.removeItem('permissionsDismissed')

          logError(
            new Error('Missing microphone permission'),
            {
              additionalInfo: message,
              error: `microphone=${permissions.microphone} system_audio=${permissions.screen_recording}`,
            },
            true,
          )
          throw new Error(message)
        }

        if (!permissions.screen_recording) {
          const message = "Meeting recording needs System Audio Recording permission to capture other participants. Knapsack only has microphone access right now, so starting this recording would miss the call audio. Enable System Audio Recording in System Settings > Privacy & Security, then try again."

          localStorage.removeItem('screenPermissionGranted')
          localStorage.removeItem('permissionsDismissed')

          logError(
            new Error('Missing system audio permission for meeting recording'),
            {
              additionalInfo: message,
              error: `microphone=${permissions.microphone} system_audio=${permissions.screen_recording}`,
            },
            true,
          )
          throw new Error(message)
        }
      } catch (permErr: any) {
        // If this is our own permission error, rethrow it
        if (permErr.message?.includes('permission') || permErr.message?.includes('Permission') || permErr.message?.includes('Recording requires') || permErr.message?.includes('macOS')) {
          throw permErr
        }
        // The permission check command itself failed. This is a real problem —
        // do NOT silently proceed. Surface the error to the user.
        const errorMsg = `Permission check failed: ${permErr.message || String(permErr)}. Please restart the app and try again.`
        logError(
          new Error('Permission check failed'),
          {
            additionalInfo: errorMsg,
            error: permErr.message || String(permErr),
          },
          true,
        )
        throw new Error(errorMsg)
      }

      console.info(`[Recording] calling startRecord endpoint for threadId=${threadId}`)
      await startRecord(threadId, feedItemId, eventId, saveTranscript)
      console.info(`[Recording] startRecord succeeded for threadId=${threadId}`)
      KNAnalytics.trackEvent('recording_started', { thread_id: threadId, save_transcript: saveTranscript })
      setFeedIsRecording(true)
      setIsRecording(threadId, true)
      if (!isStart) {
        setIsPaused(false)
      }
    } catch (err: any) {
      console.error(`[Recording] startRecording failed for threadId=${threadId}:`, err)
      logError(
        new Error('Error starting recording'),
        {
          additionalInfo: `Error in startRecord for threadId=${threadId}.`,
          error: err.message,
        },
        true,
      )
      KNAnalytics.trackEvent('recording_start_failed', { thread_id: threadId, error: err.message })
      throw new Error(err.message || 'Error start recording')
    } finally {
      isStartingRef.current = false
      setStartingRecordingThreadId(null)
    }
  }, [setIsRecording])

  const generateNotes = useCallback(async (
    threadId: number,
    synthesizeContent: (
      threadId: number,
      userNotes: string,
      meeting: Meeting | undefined,
    ) => Promise<void>,
    _saveNotes: (threadId: number, notes: string) => Promise<void>,
    notesMarkdown: string,
    meeting: Meeting | undefined
  ) => {
      try {
        KNAnalytics.trackEvent('Synthesizing notes', {})
        await synthesizeContent(threadId, notesMarkdown, meeting)
        setHasSynthesized(threadId, true)
        setIsRecording(threadId, false)
        setActiveRecordingThreadId(prev => prev === threadId ? null : prev)
        // Emit event for post-meeting follow-up notifications
        emit('notes_synthesized', {
          threadId,
          sourceId: postMeetingSourceId(threadId),
          meetingTitle: meeting?.title || 'Meeting',
        }).catch(err => console.warn('Failed to emit notes_synthesized event:', err))
      } catch (error) {
        const lastError = error instanceof Error ? error : new Error(String(error))
        logError(lastError, { additionalInfo: 'Issue synthesizing/saving notes' }, true)
      }

  }, [setHasSynthesized, setIsRecording])

  const stopRecording = useCallback(async (
    fetchNotes: () => Promise<string | null>,
    setFeedIsRecording: (isRecording: boolean | undefined) => void,
    synthesizeContent: (
      threadId: number,
      userNotes: string,
      meeting: Meeting | undefined,
    ) => Promise<void>,
    saveNotes: (threadId: number, notes: string) => Promise<void>,
    checkTranscriptSaved: () => Promise<void>,
    notesMarkdown: string,
    threadId: number,
    saveTranscript: boolean,
    meeting: Meeting | undefined,
    eventId?: number,
    onConfirmedStop?: () => void,
    captureId?: string,
  ) => {
    setIsPaused(false)
    console.info(`[Recording] stopRecording threadId=${threadId} frontendState=${isRecording(threadId)}`)

    // Always attempt to stop — don't gate on frontend state which can desync
    setLoadingState(threadId, true)
    let backendConfirmedStop = false
    try {
      await stopRecord(threadId, saveTranscript, eventId, captureId)
      console.info(`[Recording] stopRecord succeeded for threadId=${threadId}`)
      KNAnalytics.trackEvent('recording_stopped', { thread_id: threadId, save_transcript: saveTranscript })
      backendConfirmedStop = true
    } catch (err: any) {
      // If backend says "no recording in progress", that's OK — state was out of sync
      if (err?.message?.includes('No recording in progress')) {
        console.warn(`[Recording] Backend had no recording for threadId=${threadId}, clearing frontend state`)
      } else {
        console.error(`[Recording] stopRecording failed for threadId=${threadId}:`, err)
        logError(
          new Error('Error stopping recording'),
          {
            additionalInfo: `Error in stopRecording for threadId=${threadId}.`,
            error: err.message,
          },
          true,
        )
        KNAnalytics.trackEvent('recording_stop_failed', { thread_id: threadId, error: err.message })
        setLoadingState(threadId, false)
        throw new Error(err.message || 'Error stop recording')
      }
    }
    // Always clear recording state after successful stop
    setFeedIsRecording(false)
    setIsRecording(threadId, false)

    // Automatic stop first opens the meeting and then emits the stop event. On
    // that freshly mounted view, the React recording-state refresh can still be
    // pending even though the backend just stopped and finalized the transcript.
    // A successful backend stop is authoritative and must always queue synthesis;
    // otherwise the transcript is saved but the meeting remains permanently blank.
    try {
    if (onConfirmedStop) {
      if (backendConfirmedStop) onConfirmedStop()
      return
    }
    if (backendConfirmedStop) {
      // Reload persisted notes before synthesis. Automatic stop can arrive while
      // the newly mounted meeting view still has an empty notesMarkdown state;
      // using that stale value would drop autosaved user notes from the prompt.
      const persistedNotes = await fetchNotes()
      await generateNotes(
        threadId,
        synthesizeContent,
        saveNotes,
        persistedNotes ?? notesMarkdown,
        meeting,
      )
    }

    } finally {
      // A failed generation must expose Retry immediately. Do not await a
      // redundant refresh which could hang or replace a newer edit.
      setLoadingState(threadId, false)
      if (backendConfirmedStop) void checkTranscriptSaved().catch(error => logError(error instanceof Error ? error : new Error(String(error)), { additionalInfo: 'Refreshing saved transcript status' }))
    }

  }, [isRecording, setIsRecording, setLoadingState, generateNotes])

  const pauseRecording = useCallback(async () => {
    console.info('[Recording] pauseRecording')
    try {
      await pauseRecord()
      setIsPaused(true)
    } catch (err: any) {
      console.error('[Recording] pauseRecording failed:', err)
      logError(
        new Error('Error pausing recording'),
        { additionalInfo: 'pauseRecording failed', error: err.message },
        true,
      )
    }
  }, [])

  const contextValue = useMemo(() => ({
    isRecording,
    setIsRecording,
    activeRecordingThreadId,
    startingRecordingThreadId,
    isLoadingNotes,
    startRecording,
    stopRecording,
    isAnyRecording,
    activeCaptureId,
    captureSafetyWarning,
    pauseRecording,
    isPaused,
    generateNotes,
    hasSynthesized,
  }), [isRecording, setIsRecording, activeRecordingThreadId, startingRecordingThreadId, isLoadingNotes, startRecording, stopRecording, isAnyRecording, activeCaptureId, captureSafetyWarning, pauseRecording, isPaused, generateNotes, hasSynthesized])

  return (
    <RecordingContext.Provider value={contextValue}>
      {children}
    </RecordingContext.Provider>
  )
}

export const useRecording = () => {
  const context = useContext(RecordingContext)
  if (!context) {
    throw new Error('useRecording must be used within a RecordingProvider')
  }
  return context
}
