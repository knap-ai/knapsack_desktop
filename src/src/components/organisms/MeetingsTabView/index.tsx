import { assertNotesTemplateChangeAllowed } from 'src/utils/notesGenerationAdmission'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'
import SlackNotesShare from 'src/components/molecules/SlackNotesShare'
import { useEffect, useMemo, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/tauri'

import { IThread, ThreadType } from 'src/api/threads'
import { getSavedTranscript } from 'src/api/transcripts'
import {
  Connection,
  getConnectedIdentityEmails,
  hasCalendarCapability,
  hasEmailCapability,
} from 'src/api/connections'
import { LLMParams } from 'src/App'
import { IFeed } from 'src/hooks/feed/useFeed'
import { Meeting } from 'src/hooks/dataSources/useCalendar'
import { MeetingTemplatePrompt } from 'src/utils/template_prompts'
import { Workspace } from 'src/api/workspaces'

import { Button, ButtonVariant } from 'src/components/atoms/button'
import MeetingNotesMode from 'src/components/organisms/MeetingNotesMode'
import AudioPermissionChecker from 'src/components/molecules/AudioPermissionChecker'
import TemplatesView from 'src/components/organisms/TemplatesView'
import TranscriptView from 'src/components/organisms/TranscriptView'
import InsightsView from 'src/components/organisms/InsightsView'
import MeetingTasks from 'src/components/molecules/MeetingTasks'
import { RecordingContextProps } from 'src/components/organisms/MeetingNotesMode/RecordingContext'
import { KN_API_NOTES } from 'src/utils/constants'
import { getEventUrl } from 'src/utils/meetingUtils'
import { copyMeetingNotesForSlack } from 'src/utils/slackMeetingNotes'
import { copyTranscriptText, transcriptBodyForClipboard } from 'src/utils/transcriptClipboard'
import { TaskItem } from 'src/components/organisms/CenterWorkspace'

import CalendarIcon from '/assets/images/dataSources/gcal.svg'

import './style.scss'

interface TemplatesState {
  isOpen: boolean
  profileRevision?: number
  accountEmail?: string
  thread?: IThread
}

interface TranscriptState {
  isOpen: boolean
  threadId?: number
  participantNames?: string[]
  remoteParticipantName?: string
}

interface TasksState {
  isOpen: boolean
  threadId?: number
  tasks: TaskItem[]
}

interface InsightsState {
  isOpen: boolean
  threadId?: number
}

interface MeetingsTabViewProps {
  feed: IFeed
  onRecordingAction?: () => void
  recordingActionLabel?: string
  recordingActionPending?: boolean
  recordingActionFailed?: boolean
  meetingChatRequest?: { threadId: number; nonce: number }
  addToLLMQueue: (item: LLMParams) => void
  copyToClipboard: (text: string) => void
  handleErrorContact: (message: string) => void
  recordingHandlers: RecordingContextProps
  connections?: Record<string, Connection>
  onConnectCalendar?: () => void
  onConnectEmail?: () => void
  onBack?: () => void
  onEmailClick?: (notesMarkdown: string, meeting?: Meeting) => void
  onLibraryWorkspaceOpen?: (ws: Workspace) => void
  userEmail?: string
  userName?: string
  onMeetingChatMinimizedChange?: (threadId: number, minimized: boolean) => void
}

const MeetingsTabView = ({
  feed,
  onRecordingAction,
  recordingActionLabel = 'New recording',
  recordingActionPending = false,
  recordingActionFailed = false,
  meetingChatRequest,
  addToLLMQueue,
  copyToClipboard,
  handleErrorContact,
  recordingHandlers,
  connections,
  onConnectCalendar,
  onConnectEmail,
  onBack,
  onEmailClick,
  onLibraryWorkspaceOpen,
  userEmail,
  userName,
  onMeetingChatMinimizedChange,
}: MeetingsTabViewProps) => {
  const userEmails = useMemo(
    () => getConnectedIdentityEmails(connections, userEmail),
    [connections, userEmail],
  )
  const [micPermission, setMicPermission] = useState(localStorage.getItem('micPermissionGranted') === 'true')
  const [screenPermission, setScreenPermission] = useState(localStorage.getItem('screenPermissionGranted') === 'true')
  const [permissionsDismissed, setPermissionsDismissed] = useState(
    localStorage.getItem('permissionsDismissed') === 'true'
  )
  const [synthesisState, setSynthesisState] = useState(false)

  // Panel state (ported from CenterWorkspace)
  const [transcriptState, setTranscriptState] = useState<TranscriptState>({ isOpen: false })
  const [templatesState, setTemplatesState] = useState<TemplatesState>({ isOpen: false })
  const [tasksState, setTasksState] = useState<TasksState>({ isOpen: false, tasks: [] })
  const [insightsState, setInsightsState] = useState<InsightsState>({ isOpen: false })

  const onSynthesisFinish = () => setSynthesisState(prev => !prev)

  // Check real OS permissions on mount instead of relying solely on localStorage
  useEffect(() => {
    const checkPermissions = async () => {
      try {
        const permissions = await invoke<{
          microphone: boolean
          screen_recording: boolean
          all_granted: boolean
        }>('check_audio_permissions')

        setMicPermission(permissions.microphone)
        setScreenPermission(permissions.screen_recording)

        if (permissions.microphone) {
          localStorage.setItem('micPermissionGranted', 'true')
        } else {
          localStorage.removeItem('micPermissionGranted')
        }
        if (permissions.screen_recording) {
          localStorage.setItem('screenPermissionGranted', 'true')
        } else {
          localStorage.removeItem('screenPermissionGranted')
        }

        if (permissions.all_granted) {
          localStorage.setItem('permissionsDismissed', 'true')
          setPermissionsDismissed(true)
        } else {
          localStorage.removeItem('permissionsDismissed')
          setPermissionsDismissed(false)
        }
      } catch {
        // Fall back to localStorage values (already set in initial state)
      }
    }
    checkPermissions()
  }, [])

  const selectedMeeting = feed.currentFeedItem()
  const isSelectedMeetingNote = selectedMeeting?.threads?.some(t => t.threadType === ThreadType.MEETING_NOTES)
  const notesThread = selectedMeeting?.threads?.find(t => t.threadType === ThreadType.MEETING_NOTES)
  const isCurrentRecording = !!notesThread && recordingHandlers.isRecording(notesThread.id)
  const [slackShareOpen, setSlackShareOpen] = useState(false)
  const [shareOpen, setShareOpen] = useState(false)
  const [copyStatus, setCopyStatus] = useState('')
  useEffect(() => { setShareOpen(false); setSlackShareOpen(false); setCopyStatus('') }, [notesThread?.id,userEmail])
  const shareNotes = async (email: boolean) => {
    if (!notesThread) return
    try {
      const response = await fetch(`${KN_API_NOTES}/${notesThread.id}`)
      const data = await response.json()
      const notes = data?.data?.notes
      if (!response.ok || !data?.data?.exists || !notes?.trim()) throw new Error('No saved notes are available to share yet.')
      if (email) onEmailClick?.(notes, selectedMeeting?.getCalendarEvent())
      else { await copyMeetingNotesForSlack(notes, selectedMeeting?.getTitle?.(), selectedMeeting?.getCalendarEvent()); setCopyStatus('Notes copied') }
      setShareOpen(false)
    } catch (error) { handleErrorContact(error instanceof Error ? error.message : 'Unable to share notes.') }
  }

  const shareTranscript = async () => {
    if (!notesThread) return
    setCopyStatus('')
    try {
      const transcript = await getSavedTranscript(notesThread.id.toString())
      await copyTranscriptText(transcriptBodyForClipboard(transcript?.content ?? ''))
      setCopyStatus('Transcript copied')
      setShareOpen(false)
    } catch (error) {
      setCopyStatus('Copy failed')
      handleErrorContact(error instanceof Error ? error.message : 'Unable to copy transcript.')
    }
  }


  // Close templates panel when selected meeting changes
  useEffect(() => {
    setTemplatesState({ isOpen: false })
  }, [notesThread?.id, userEmail])

  // --- Panel handlers (ported from CenterWorkspace) ---

  const handleOpenTemplates = async (thread: IThread) => {
    if (tasksState.isOpen) {
      setTasksState(prev => ({ ...prev, isOpen: false }))
    }
    if (transcriptState.isOpen) {
      setTranscriptState(prev => ({ ...prev, isOpen: false }))
    }
    setTemplatesState(prev => ({
      isOpen: !prev.isOpen,
      thread: thread,
      profileRevision: getProfileRevision(),
      accountEmail: userEmail,
    }))
  }

  const handleOpenTranscript = async (threadId: number | undefined, participantNames?: string[], remoteParticipantName?: string) => {
    if (!threadId) return
    if (templatesState.isOpen) {
      setTemplatesState(prev => ({ ...prev, isOpen: false }))
    }
    if (tasksState.isOpen) {
      setTasksState(prev => ({ ...prev, isOpen: false }))
    }
    if (insightsState.isOpen) {
      setInsightsState(prev => ({ ...prev, isOpen: false }))
    }
    setTranscriptState(prev => ({
      isOpen: !prev.isOpen || prev.threadId !== threadId,
      threadId: threadId,
      participantNames,
      remoteParticipantName,
    }))
  }

  const handleOpenTasks = (threadId: number | undefined, tasks: TaskItem[]) => {
    if (!threadId) return
    if (templatesState.isOpen) {
      setTemplatesState(prev => ({ ...prev, isOpen: false }))
    }
    if (transcriptState.isOpen) {
      setTranscriptState(prev => ({ ...prev, isOpen: false }))
    }
    setTasksState({ isOpen: true, threadId, tasks })
  }

  const closeTemplatesView = () => {
    setTemplatesState({ isOpen: false })
  }

  const closeTranscript = () => {
    setTranscriptState({ isOpen: false })
  }

  const closeTasks = () => {
    setTasksState(prev => ({ ...prev, isOpen: false }))
  }

  const handleOpenInsights = (threadId: number | undefined) => {
    if (!threadId) return
    setInsightsState(prev => ({
      isOpen: !prev.isOpen || prev.threadId !== threadId,
      threadId,
    }))
    setTranscriptState(prev => ({ ...prev, isOpen: false }))
    setTemplatesState(prev => ({ ...prev, isOpen: false }))
    setTasksState(prev => ({ ...prev, isOpen: false }))
  }

  const closeInsights = () => {
    setInsightsState({ isOpen: false })
  }

  const templateSelectionContext = useRef({ feed, userEmail, mounted: true })
  templateSelectionContext.current.feed = feed
  templateSelectionContext.current.userEmail = userEmail
  useEffect(() => {
    templateSelectionContext.current.mounted = true
    const changed = () => setTemplatesState({ isOpen: false })
    window.addEventListener(PROFILE_CHANGED_EVENT, changed)
    return () => {
      templateSelectionContext.current.mounted = false
      window.removeEventListener(PROFILE_CHANGED_EVENT, changed)
    }
  }, [])
  const setMeetingTemplatePrompt = async (meetingTemplate: MeetingTemplatePrompt) => {
    const liveItem = templateSelectionContext.current.feed.currentFeedItem()
    const selectedThread = liveItem?.threads?.find(t => t.id === templatesState.thread?.id)
    const itemId = liveItem?.id
    const current = () => {
      const live = templateSelectionContext.current
      return (
        live.mounted &&
        !!selectedThread &&
        !!userEmail &&
        templatesState.profileRevision === getProfileRevision() &&
        templatesState.accountEmail === userEmail &&
        live.userEmail === userEmail &&
        live.feed.currentFeedItem()?.id === itemId &&
        !!live.feed.currentFeedItem()?.threads?.some(t => t.id === selectedThread.id)
      )
    }
    if (!selectedThread || !current()) {
      throw new Error('Meeting or account changed. Reopen templates before choosing.')
    }
    assertNotesTemplateChangeAllowed(selectedThread.id)
    const saved = await feed.setThread(
      { ...selectedThread, promptTemplate: meetingTemplate.key },
      itemId,
      current,
    )
    if (!saved || !current())
      throw new Error('Template change was not confirmed. Reopen templates to check it.')
  }

  // --- End panel handlers ---

  const showPermissionsOverlay = (!micPermission || !screenPermission) && !permissionsDismissed

  return (
    <div className="MeetingsTabView MeetingsTabView--notetaker w-full h-full overflow-hidden flex flex-col">
      {/* Notetaker top bar when viewing a meeting note */}
      {selectedMeeting && isSelectedMeetingNote && (
        <div className="MeetingsTabView__topbar" data-tauri-drag-region>
          <div className="MeetingsTabView__topbar-left">
            <button
              className="MeetingsTabView__topbar-back"
              onClick={() => {
                feed.unselectFeedItem()
                onBack?.()
              }}
              title="Back to meetings"
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <polyline points="15 18 9 12 15 6" />
              </svg>
            </button>
          </div>
          <div className="MeetingsTabView__topbar-center">
            {!isCurrentRecording && <button className="MeetingsTabView__topbar-summary" onClick={() => { if (notesThread) handleOpenTemplates(notesThread) }} title="Choose summary template">
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round">
                <polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2" />
              </svg>
              Summary
              <svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <polyline points="6 9 12 15 18 9" />
              </svg>
            </button>}
          </div>
          <div className="MeetingsTabView__topbar-right" style={{ position: 'relative' }}>
            {slackShareOpen && notesThread && <SlackNotesShare key={JSON.stringify([notesThread.id, userEmail, selectedMeeting?.getCalendarEvent()?.calendar_account_email])} threadId={notesThread.id} userEmail={userEmail} calendarAccountEmail={selectedMeeting?.getCalendarEvent()?.calendar_account_email} onClose={()=>setSlackShareOpen(false)} notes={async()=>{
              const response=await fetch(`${KN_API_NOTES}/${notesThread.id}`);const body=await response.json()
              if(!response.ok||!body.data?.exists||body.data.thread_id!==notesThread.id)throw new Error('Notes are unavailable for this meeting.')
              return {markdown:body.data.notes,title:selectedMeeting?.getTitle?.(),metadata:selectedMeeting?.getCalendarEvent()}
            }}/>}
            {copyStatus && <span role="status">{copyStatus}</span>}
            {shareOpen && <div className="MeetingsTabView__share-menu">
              <button onClick={() => void shareNotes(false)}>Copy for Slack</button>
              <button onClick={() => {setShareOpen(false);setSlackShareOpen(true)}}>Share to Slack…</button>
              <button onClick={() => void shareTranscript()}>Copy transcript</button>
              {onEmailClick && <button onClick={() => void shareNotes(true)}>Draft email with notes</button>}
              <button onClick={() => setShareOpen(false)}>Close</button>
            </div>}
            <button
              className="MeetingsTabView__topbar-share"
              onClick={() => setShareOpen(value => !value)}
              aria-expanded={shareOpen}
              title="Share meeting notes"
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <rect x="3" y="11" width="18" height="11" rx="2" ry="2" />
                <path d="M7 11V7a5 5 0 0 1 10 0v4" />
              </svg>
              Share
            </button>
            <button
              className="MeetingsTabView__topbar-icon"
              onClick={() => {
                const url = getEventUrl(selectedMeeting.getCalendarEvent())
                if (!url) { handleErrorContact('This meeting has no meeting link to copy. Use Share to copy its notes.'); return }
                copyToClipboard(url)
                setCopyStatus('Meeting link copied')
              }}
              title="Copy meeting link"
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" />
                <path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" />
              </svg>
            </button>
            <button
              className="MeetingsTabView__topbar-icon"
              onClick={() => {
                const notesThread = selectedMeeting.threads?.find(t => t.threadType === ThreadType.MEETING_NOTES)
                if (notesThread) handleOpenTemplates(notesThread)
              }}
              title="Change template"
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <circle cx="12" cy="12" r="1" />
                <circle cx="19" cy="12" r="1" />
                <circle cx="5" cy="12" r="1" />
              </svg>
            </button>
          </div>
        </div>
      )}

      {/* Main content area */}
      <div className="MeetingsTabView__content MeetingsTabView__content--full flex-1">
        <div className="flex flex-row h-full">
          <div className="flex-grow overflow-y-auto overflow-x-hidden relative [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
            {showPermissionsOverlay && (
              <AudioPermissionChecker
                onBothPermissionsGranted={() => {
                  setMicPermission(true)
                  setScreenPermission(true)
                  localStorage.setItem('permissionsDismissed', 'true')
                  setPermissionsDismissed(true)
                }}
                onClose={() => {
                  localStorage.setItem('permissionsDismissed', 'true')
                  setPermissionsDismissed(true)
                }}
              />
            )}

            {!selectedMeeting || !isSelectedMeetingNote ? (
              <div className="MeetingsTabView__welcome MeetingsTabView__welcome--notetaker">
                <div className="MeetingsTabView__welcome-icon">
                  <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="#C8A951" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round">
                    <path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7" />
                    <path d="M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z" />
                  </svg>
                </div>
                <h1 className="MeetingsTabView__welcome-title">Select a meeting to view notes</h1>
                <p className="MeetingsTabView__welcome-subtitle">
                  Choose a meeting from the sidebar, or start a new recording
                </p>
                <div className="MeetingsTabView__welcome-actions">
                  <button
                    className="MeetingsTabView__quick-note-btn"
                    onClick={onRecordingAction ?? (() => { void feed.createNewMeeting().catch(() => {}) })}
                    disabled={recordingActionPending}
                    aria-busy={recordingActionPending}
                  >
                    {recordingActionLabel}
                  </button>
                  {recordingActionFailed && <p role="status">Recording didn’t start. Check your microphone and retry.</p>}
                </div>
                {/* Calendar connection prompt */}
                {connections && !hasCalendarCapability(connections) && onConnectCalendar && (
                  <div className="MeetingsTabView__calendar-prompt MeetingsTabView__calendar-prompt--notetaker">
                    <div className="MeetingsTabView__calendar-prompt-content">
                      <img src={CalendarIcon} alt="Calendar" className="MeetingsTabView__calendar-prompt-icon" />
                      <div className="MeetingsTabView__calendar-prompt-text">
                        <p className="MeetingsTabView__calendar-prompt-title">Connect your calendar</p>
                        <p className="MeetingsTabView__calendar-prompt-subtitle">
                          Get notified when meetings start and automatically join with one click
                        </p>
                      </div>
                      <Button
                        label="Connect Calendar"
                        variant={ButtonVariant.borderBlue}
                        onClick={onConnectCalendar}
                      />
                    </div>
                  </div>
                )}
              </div>
            ) : (
              <div className={`MeetingsTabView__meeting-content ${showPermissionsOverlay ? 'pointer-events-none' : ''}`}>
                {(() => {
                  const notesThread = selectedMeeting.threads
                    ?.find(thread => thread.threadType === ThreadType.MEETING_NOTES)
                  return notesThread ? (
                    <MeetingNotesMode
                      key={notesThread.id}
                      feedItemId={selectedMeeting.id}
                      item={selectedMeeting}
                      thread={notesThread}
                      meetingChatRequest={meetingChatRequest}
                      timestamp={selectedMeeting.timestamp}
                      runParam={selectedMeeting.run ? (selectedMeeting.run?.runParams as string) : undefined}
                      meeting={selectedMeeting.getCalendarEvent()}
                      addToLLMQueue={addToLLMQueue}
                      setFeedIsRecording={(isRecording: boolean | undefined = undefined) =>
                        feed.setIsRecording(selectedMeeting, isRecording)
                      }
                      copyToClipboard={copyToClipboard}
                      feed={feed}
                      synthesisState={synthesisState}
                      onSynthesisFinish={onSynthesisFinish}
                      handleOpenTemplates={handleOpenTemplates}
                      handleOpenTranscript={handleOpenTranscript}
                      closeTranscript={closeTranscript}
                      closeTasks={closeTasks}
                      handleErrorContact={handleErrorContact}
                      recordingHandlers={recordingHandlers}
                      handleOpenTasks={handleOpenTasks}
                      handleOpenInsights={handleOpenInsights}
                      onEmailClick={onEmailClick}
                      onLibraryWorkspaceOpen={onLibraryWorkspaceOpen}
                      hasEmailContext={!!connections && hasEmailCapability(connections)}
                      onConnectEmail={onConnectEmail}
                      userEmail={userEmail}
                      userEmails={userEmails}
                      userName={userName}
                      onMeetingChatMinimizedChange={onMeetingChatMinimizedChange}
                    />
                  ) : null
                })()}
              </div>
            )}
          </div>

          {/* Right-side panels (Templates, Transcript, Tasks) */}
          {transcriptState.isOpen && transcriptState.threadId && (
            <TranscriptView
              threadId={transcriptState.threadId}
              participantNames={transcriptState.participantNames}
              remoteParticipantName={transcriptState.remoteParticipantName}
              onClose={closeTranscript}
            />
          )}
          {templatesState.isOpen && templatesState.thread && (
            <TemplatesView
              key={JSON.stringify([templatesState.thread.id, templatesState.accountEmail, templatesState.profileRevision])}
              thread={templatesState.thread}
              onClose={closeTemplatesView}
              setMeetingTemplatePrompt={setMeetingTemplatePrompt}
            />
          )}
          {tasksState.isOpen && tasksState.threadId && (
            <MeetingTasks
              threadId={tasksState.threadId}
              tasks={tasksState.tasks}
              onClose={closeTasks}
            />
          )}
          {insightsState.isOpen && insightsState.threadId && (
            <InsightsView
              threadId={insightsState.threadId}
              onClose={closeInsights}
            />
          )}
        </div>
      </div>
    </div>
  )
}

export default MeetingsTabView
