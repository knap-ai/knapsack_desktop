import { findSavedMeetingTemplate } from 'src/utils/meetingTemplateProvenance'
import RecoveredCopy from './RecoveredCopy'
import { MeetingSnapshots } from 'src/components/molecules/MeetingSnapshots'
import { finalizedNotesHandoff } from './finalizedNotesHandoff'
import { MeetingPeopleAddButton, useMeetingPeopleActions } from './MeetingPeopleActions'
import { exactMeetingPeopleLocator } from 'src/api/meetingPeopleActions'
import { classifyMeetingNotesRead, hasVerifiedMissingMeetingNotes } from './meetingNotesReadAdmission'
import { meetingBriefAuthority, type MeetingBriefCitation } from 'src/utils/meetingBriefCache'
import { descriptionForPrompt, requestMeetingBrief } from 'src/utils/meetingBriefPreparation'
import { createNotesAutosave } from 'src/utils/notesAutosave'
import { PROFILE_CHANGED_EVENT, getProfileRevision } from 'src/utils/profileScope'
import { getSavedMeetingNotes } from 'src/api/meetingNotesRead'
import { readCorrections } from 'src/utils/nameCorrections'
import { KNLocalStorage } from 'src/utils/KNLocalStorage'
import { NameSpellingReview } from './NameSpellingReview'
import InlineSpellingNotes from './InlineSpellingNotes'
import { oneToOneParticipantName } from 'src/utils/oneToOneParticipant'
import NotesGenerationRetry from './NotesGenerationRetry'
import SavedAudioRecovery from './SavedAudioRecovery'
import { useNotesEditReview } from './useNotesEditReview'
import { meetingChatBriefSection, meetingChatNotesSection } from 'src/utils/meetingChatEvidence'
import React, { useCallback, useEffect, useMemo, useReducer, useRef, useState } from 'react'
import dayjs from 'dayjs'
import { meetingDateLabel } from './meetingDateLabel'

import { mergeAttributes } from '@tiptap/core'
import { Color } from '@tiptap/extension-color'
import Heading from '@tiptap/extension-heading'
import Highlight from '@tiptap/extension-highlight'
import Placeholder from '@tiptap/extension-placeholder'
import { MeetingNotesTable as Table } from 'src/utils/meetingNotesTableExtension'
import TableCell from '@tiptap/extension-table-cell'
import TableHeader from '@tiptap/extension-table-header'
import TableRow from '@tiptap/extension-table-row'
import TaskItemExtension from '@tiptap/extension-task-item'
import TaskList from '@tiptap/extension-task-list'
import TextStyle from '@tiptap/extension-text-style'
import Typography from '@tiptap/extension-typography'
import { EditorContent, useEditor } from '@tiptap/react'
import StarterKit from '@tiptap/starter-kit'
import { FeedItem } from 'src/api/feed_items'
import { getLiveTranscript, isRecordingStatus, statusRecordByThreadID } from 'src/api/recording'
import { IThread, ThreadType } from 'src/api/threads'
import { getSavedTranscript } from 'src/api/transcripts'
import { LLMParams } from 'src/App'
import { Meeting } from 'src/hooks/dataSources/useCalendar'
import { IFeed } from 'src/hooks/feed/useFeed'
import { useMeetingSynthesis } from 'src/hooks/useMeetingMode'
import { KN_SERVER_HOST } from 'src/utils/constants'
import { logError } from 'src/utils/errorHandling'
import KNAnalytics from 'src/utils/KNAnalytics'
import {
  initialMeetingChatLifecycle,
  meetingChatLauncherLabel,
  meetingChatLifecycleReducer,
} from 'src/utils/meetingChatLifecycle'
import { normalizeMeetingNotesMarkdown } from 'src/utils/meetingNotesMarkdown'
import { getEventUrl } from 'src/utils/meetingUtils'
import { startCalendarRecordingAction } from 'src/utils/calendarMeetingLink'
import CalendarMeetingLink from 'src/components/molecules/CalendarMeetingLink'
import { shouldSaveTranscript } from 'src/utils/settings'
import { copyMeetingNotesForSlack } from 'src/utils/slackMeetingNotes'
import { preloadSlackPicker, freshSlackSuggestion, SLACK_SUGGESTION_TTL, slackSuggestionScope, warmSlackSuggestion, type WarmSlackNotesSuggestion } from 'src/api/slackNotes'
import SlackNotesShare from 'src/components/molecules/SlackNotesShare'
import {
  INTERNAL_MEETING,
  MEETING_TEMPLATES,
  MeetingTemplatePrompt,
} from 'src/utils/template_prompts'
import { Markdown } from 'tiptap-markdown'
import MeetingNotesTabBar from 'src/components/molecules/MeetingNotesTabBar'
import RecordControlPanel from 'src/components/molecules/RecordControlPanel'
import MarkdownDisplay from 'src/components/molecules/MarkdownDisplay'
import MeetingChatPanel from './MeetingChatPanel'

import { listen } from '@tauri-apps/api/event'
import type { Event as TauriEvent } from '@tauri-apps/api/event'
import { invoke } from '@tauri-apps/api/tauri'
import { open as shellOpen } from '@tauri-apps/api/shell'

import MeetingChatNotice from 'src/components/molecules/MeetingChatNotice'
import { TaskItem } from '../CenterWorkspace'
import { RecordingContextProps } from './RecordingContext'
import { listWorkspaces, Workspace } from 'src/api/workspaces'

interface MenuButtonProps<T = any> {
  isActive: boolean
  onClick: (params: T | undefined) => void
  onClickParams?: T
  children: React.ReactNode
  title?: string
  disabled?: boolean
}

const normalizedActionOwner = (value = '') => value
  .replace(/[*_`]/g, '')
  .replace(/\s+/g, ' ')
  .trim()
  .toLowerCase()

const actionItemOwner = (taskText: string): string => {
  const [owner = ''] = taskText.split(/\s+(?:—|–|-)\s+/, 1)
  return normalizedActionOwner(owner)
}

const isOwnedByCurrentUser = (taskText: string, userName?: string, userEmail?: string): boolean => {
  const owner = actionItemOwner(taskText)
  if (!owner) return false
  const aliases = new Set(['you', 'me'])
  if (userName) {
    const normalizedName = normalizedActionOwner(userName)
    aliases.add(normalizedName)
    const firstName = normalizedName.split(' ')[0]
    if (firstName) aliases.add(firstName)
  }
  if (userEmail) {
    aliases.add(normalizedActionOwner(userEmail))
    aliases.add(normalizedActionOwner(userEmail.split('@')[0].replace(/[._-]+/g, ' ')))
  }
  const owners = owner.split(/\s*(?:\/|,|&|\band\b)\s*/i).filter(Boolean)
  return owners.some(candidate => aliases.has(candidate))
}

const MEETING_CHAT_MIN_HEIGHT = 280
const MEETING_CHAT_DEFAULT_HEIGHT = 460
const MEETING_CHAT_VIEWPORT_GAP = 88
const MEETING_CHAT_HEIGHT_STORAGE_KEY = 'knapsack:meeting-chat-height'

const maxMeetingChatHeight = () => Math.max(
  MEETING_CHAT_MIN_HEIGHT,
  window.innerHeight - MEETING_CHAT_VIEWPORT_GAP,
)

const clampMeetingChatHeight = (height: number) => Math.min(
  maxMeetingChatHeight(),
  Math.max(MEETING_CHAT_MIN_HEIGHT, height),
)

const initialMeetingChatHeight = () => {
  const saved = Number.parseFloat(localStorage.getItem(MEETING_CHAT_HEIGHT_STORAGE_KEY) || '')
  return clampMeetingChatHeight(Number.isFinite(saved) ? saved : MEETING_CHAT_DEFAULT_HEIGHT)
}

const MenuButton: React.FC<MenuButtonProps> = ({
  isActive,
  onClick,
  onClickParams,
  children,
  title,
  disabled,
}) => (
  <button
    type="button"
    title={title}
    disabled={disabled}
    className={`
      p-2 rounded-md text-sm font-medium transition-colors
      ${isActive ? 'bg-blue-100 text-blue-600 hover:bg-blue-200' : 'hover:bg-gray-100 text-gray-600'}
      ${disabled ? 'opacity-50 cursor-not-allowed' : ''}
    `}
    onClick={() => onClick(onClickParams)}
  >
    {children}
  </button>
)

interface MeetingNotesModeProps {
  key: number
  feedItemId?: number
  thread: IThread
  meetingChatRequest?: { threadId: number; nonce: number }
  item: FeedItem
  meeting: Meeting | undefined
  timestamp: Date
  runParam: string | undefined
  addToLLMQueue?: (params: LLMParams) => void
  setFeedIsRecording: (isRecording: boolean | undefined) => void
  copyToClipboard?: (text: string) => void
  startRecording?: boolean
  feed: IFeed
  synthesisState: boolean
  onSynthesisFinish: () => void
  handleOpenTemplates: (thread: IThread) => Promise<void>
  handleOpenTranscript: (FeedItemId: number | undefined, participantNames?: string[], remoteParticipantName?: string) => void
  handleErrorContact: (message: string) => void
  closeTranscript: () => void
  closeTasks: () => void
  recordingHandlers: RecordingContextProps
  handleOpenTasks?: (threadId: number | undefined, tasks: TaskItem[]) => void
  handleOpenInsights?: (threadId: number | undefined) => void
  onEmailClick?: (notesMarkdown: string, meeting: Meeting | undefined) => void
  onLibraryWorkspaceOpen?: (ws: Workspace) => void
  hasEmailContext?: boolean
  onConnectEmail?: () => void
  userEmail?: string
  userEmails?: string[]
  userName?: string
  onMeetingChatMinimizedChange?: (threadId: number, minimized: boolean) => void
}

const MeetingNotesMode: React.FC<MeetingNotesModeProps> = ({
  thread,
  meetingChatRequest,
  meeting,
  timestamp,
  runParam,
  addToLLMQueue = () => {
    console.log('LLM Queue not configured:')
  },
  setFeedIsRecording,
  feedItemId,
  feed,
  synthesisState,
  onSynthesisFinish,
  handleOpenTemplates,
  handleOpenTranscript,
  handleErrorContact,
  closeTranscript,
  closeTasks,
  recordingHandlers,
  handleOpenTasks,
  handleOpenInsights,
  onEmailClick,
  onLibraryWorkspaceOpen,
  hasEmailContext = false,
  onConnectEmail,
  userEmail,
  userEmails = [],
  userName,
  onMeetingChatMinimizedChange,
} ) => {
  const [recordingMetadata,setRecordingMetadata]=useState<{threadId:number;accountEmail:string;profileRevision:number;recorded:boolean;transcriptAvailable:boolean;notesExist:boolean}|null>(null)
  const currentRecordingMetadata=recordingMetadata?.threadId===thread.id?recordingMetadata:null
  const wasRecorded=!!thread.recorded || currentRecordingMetadata?.recorded===true
  const transcriptAvailable=currentRecordingMetadata?.transcriptAvailable ?? !!thread.savedTranscript
  const missingSavedMeetingNotes=hasVerifiedMissingMeetingNotes(currentRecordingMetadata,thread.id,userEmail || '',getProfileRevision())
  const isMeetingRecording = recordingHandlers.isRecording(thread.id)
  // Starting or stopping capture must not move, resize, or toggle fullscreen.
  const [isInitialLoading, setIsInitialLoading] = useState(true)
  const meetingDisplayDate = meetingDateLabel(meeting?.start)
  const initialLoadingTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const [disableIsRecording, setDisableIsRecording] = useState(false)
  const [microphoneLevel, setMicrophoneLevel] = useState(0)
  const [reconnecting, setReconnecting] = useState(false)
  const reconnectLock = useRef(false)
  useEffect(() => {
    if (!reconnecting) return
    const timer=setTimeout(() => {reconnectLock.current=false;setReconnecting(false)},60000)
    const connected=listen('knapsack-connected',()=>{reconnectLock.current=false;setReconnecting(false)})
    return () => {clearTimeout(timer);void connected.then(unlisten=>unlisten())}
  },[reconnecting])
  const reconnectTranscription = async () => {
    if (reconnectLock.current) return
    reconnectLock.current=true;setReconnecting(true)
    const callback=encodeURIComponent(`${KN_SERVER_HOST}/api/auth/knapsack-callback`)
    const studio=import.meta.env.VITE_KN_STUDIO_SERVER || 'https://studio.knapsack.ai'
    try {await shellOpen(`${studio}/desktop-connect?callback=${callback}`)}
    catch {reconnectLock.current=false;setReconnecting(false);setTranscriptionError('Could not open sign-in. Your audio is preserved. Try again.')}
  }
  const finishingEdit = useRef(false)
  const [pendingAudio, setPendingAudio] = useState(0)
  const [transcriptionError, setTranscriptionError] = useState<string | null>(null)
  useEffect(() => {
    let cancelled = false
    const check = async () => {
      try {
        const [status, recovery] = await Promise.all([isRecordingStatus(), invoke<{pending:number}>('transcription_recovery_status', {threadId:thread.id}).catch(() => ({pending:0}))])
        if (!cancelled) setPendingAudio(recovery.pending)
        if (!cancelled) {
          setTranscriptionError(status && status.threadId === thread.id ? status.transcriptionError ?? null : null)
          setMicrophoneLevel(status && status.threadId === thread.id && status.isRecording ? status.microphoneLevel ?? 0 : 0)
        }
      } catch { /* Keep the last known status when the local server is unavailable. */ }
    }
    setTranscriptionError(null)
    void check()
    const timer = setInterval(check, isMeetingRecording ? 1000 : 5000)
    return () => { cancelled = true; clearInterval(timer) }
  }, [thread.id, isMeetingRecording])
  const [permissionError, setPermissionError] = useState<string | null>(null)
  const [isEndingMeeting, setIsEndingMeeting] = useState(false)
  const [notesMarkdown, setNotesMarkdown] = useState<string>('')
  const [personWorkspaces, setPersonWorkspaces] = useState<Record<string, Workspace>>({})
  const [meetingChatLifecycle, dispatchMeetingChatLifecycle] = useReducer(
    meetingChatLifecycleReducer,
    initialMeetingChatLifecycle,
  )
  const isMeetingChatMounted = meetingChatLifecycle.mounted
  const isMeetingChatOpen = isMeetingChatMounted && !meetingChatLifecycle.minimized

  useEffect(() => {
    onMeetingChatMinimizedChange?.(
      thread.id,
      isMeetingChatMounted && meetingChatLifecycle.minimized,
    )
    return () => onMeetingChatMinimizedChange?.(thread.id, false)
  }, [isMeetingChatMounted, meetingChatLifecycle.minimized, onMeetingChatMinimizedChange, thread.id])

  const isAnyRecordingRef = useRef(recordingHandlers.isAnyRecording)
  isAnyRecordingRef.current = recordingHandlers.isAnyRecording

  // In the focused recording detail, use the in-app Stop control and leave
  // the brief unobstructed. Restore the native pill on blur, including when
  // meeting chat is open. Another meeting must not hide the global control.
  useEffect(() => {
    const synchronize = (focused: boolean) => {
      const command = !recordingHandlers.isAnyRecording || (isMeetingRecording && focused)
        ? 'hide_recording_indicator'
        : 'restore_recording_indicator'
      void invoke(command).catch(() => {})
    }
    const onFocus = () => synchronize(true)
    const onBlur = () => synchronize(false)
    window.addEventListener('focus', onFocus)
    window.addEventListener('blur', onBlur)
    synchronize(document.hasFocus())
    return () => {
      window.removeEventListener('focus', onFocus)
      window.removeEventListener('blur', onBlur)
    }
  }, [isMeetingRecording, recordingHandlers.isAnyRecording])

  // Recording belongs to the app-level provider and can outlive this detail.
  // Restore the stop control only on unmount, not on every chat toggle.
  useEffect(() => {
    return () => {
      if (isAnyRecordingRef.current) {
        void invoke('restore_recording_indicator').catch(() => {})
      }
    }
  }, [])

  const [meetingChatHeight, setMeetingChatHeight] = useState(initialMeetingChatHeight)
  const meetingChatHeightRef = useRef(meetingChatHeight)
  const meetingChatResizeRef = useRef<{ pointerId: number; startY: number; startHeight: number } | null>(null)
  const meetingChatDidDragRef = useRef(false)
  const [isMeetingChatResizing, setIsMeetingChatResizing] = useState(false)
  const [meetingChatInputNonce, setMeetingChatInputNonce] = useState(0)
  const hasStoredMeetingChat = Boolean(
    localStorage.getItem(`moltbot_chat_history:meeting:${thread.id}`),
  )

  const updateMeetingChatHeight = useCallback((height: number, persist = false) => {
    const next = clampMeetingChatHeight(height)
    meetingChatHeightRef.current = next
    setMeetingChatHeight(next)
    if (persist) localStorage.setItem(MEETING_CHAT_HEIGHT_STORAGE_KEY, String(Math.round(next)))
  }, [])

  const expandMeetingChat = useCallback(() => {
    updateMeetingChatHeight(maxMeetingChatHeight(), true)
  }, [updateMeetingChatHeight])

  useEffect(() => {
    if (meetingChatRequest?.threadId === thread.id) {
      expandMeetingChat()
      dispatchMeetingChatLifecycle({ type: 'open' })
    }
  }, [expandMeetingChat, meetingChatRequest?.nonce, meetingChatRequest?.threadId, thread.id])

  useEffect(() => {
    const handleResize = () => updateMeetingChatHeight(meetingChatHeightRef.current)
    window.addEventListener('resize', handleResize)
    return () => window.removeEventListener('resize', handleResize)
  }, [updateMeetingChatHeight])

  useEffect(() => () => {
    document.body.style.cursor = ''
    document.body.style.userSelect = ''
  }, [])
  const [meetingChatInitialInput, setMeetingChatInitialInput] = useState(
    'What did I miss?',
  )
  const [meetingChatSubmitRequest, setMeetingChatSubmitRequest] = useState<{ id: number; text: string } | undefined>()
  const [meetingTranscriptContext, setMeetingTranscriptContext] = useState('')
  const [briefPrepContent, setBriefPrepContent] = useState('')
  const [isBriefPrepGenerating, setIsBriefPrepGenerating] = useState(false)
  const [briefPrepDismissed, setBriefPrepDismissed] = useState(false)
  const [briefPrepExpanded, setBriefPrepExpanded] = useState(true)
  const [emailContextBannerDismissed, setEmailContextBannerDismissed] = useState(false)
  const [briefPrepSources, setBriefPrepSources] = useState<string[]>(['Calendar'])
  const refreshBriefRef = useRef(false)
  const [briefCitations, setBriefCitations] = useState<MeetingBriefCitation[]>([])
  const [briefRefresh, setBriefRefresh] = useState(0)
  const [briefSavedAt, setBriefSavedAt] = useState<number | null>(null)
  const [briefError, setBriefError] = useState('')
  useEffect(() => {
    const invalidate = () => { refreshBriefRef.current=false;setBriefCitations([]);setBriefPrepContent('');setBriefSavedAt(null);setBriefError('');setBriefRefresh(value=>value+1) }
    window.addEventListener(PROFILE_CHANGED_EVENT,invalidate)
    window.addEventListener('privacy-mode-changed',invalidate)
    window.addEventListener('provider-settings-changed',invalidate)
    return () => {
      window.removeEventListener(PROFILE_CHANGED_EVENT,invalidate)
      window.removeEventListener('privacy-mode-changed',invalidate)
      window.removeEventListener('provider-settings-changed',invalidate)
    }
  }, [])

  const notesHydrationRevision = useRef(0)
  const notesReadTicket = useRef(0)
  const [notesReadError, setNotesReadError] = useState<string | null>(null)
  const notesViewEpoch = useRef(0)
  const activeNotesThreadIdRef = useRef(thread.id)
  activeNotesThreadIdRef.current = thread.id
  // The event's calendar account is available before asynchronous connection
  // discovery finishes. Treat it as the user immediately so the first brief
  // cannot classify a secondary account as another attendee.
  const userEmailSet = useMemo(
    () => new Set([userEmail, meeting?.calendar_account_email, ...userEmails]
      .filter((email): email is string => !!email)
      .map(email => email.trim().toLowerCase())),
    [meeting?.calendar_account_email, userEmail, userEmails],
  )

  useEffect(() => {
    listWorkspaces().then(res => {
      if (!res.success) return
      const map: Record<string, Workspace> = {}
      res.data.forEach(ws => {
        if (ws.entityType === 'person' && ws.entityKey) {
          map[ws.entityKey.toLowerCase()] = ws
        }
      })
      setPersonWorkspaces(map)
    }).catch(() => {})
  }, [])
  const [showLiveBanner, setShowLiveBanner] = useState(false)
  const [isTitleSet, setIsTitleSet] = useState(thread.subtitle !== 'Untitled Meeting')
  const [isEditingTitle, setIsEditingTitle] = useState(
    !wasRecorded && thread.subtitle === 'Untitled Meeting',
  )
  const [editableTitle, setEditableTitle] = useState(thread.subtitle || '')
  const titleInputRef = useRef<HTMLInputElement>(null)

  useEffect(() => {
    if (isEditingTitle && titleInputRef.current) {
      titleInputRef.current.focus()
      titleInputRef.current.select()
    }
  }, [isEditingTitle])

  // Keep editableTitle in sync with the prop when not actively editing (handles
  // external changes like auto-title from notes synthesis or calendar auto-attach)
  useEffect(() => {
    if (!isEditingTitle) {
      setEditableTitle(thread.subtitle || '')
    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [thread.subtitle])

  const saveTitleEdit = () => {
    const trimmed = editableTitle.trim()
    if (trimmed && trimmed !== thread.subtitle) {
      feed.renameMeeting(thread.id, trimmed, feedItemId)
      setIsTitleSet(true)
    }
    setIsEditingTitle(false)
  }

  const refreshMeetingTranscriptContext = useCallback(async () => {
    if (recordingHandlers.isRecording(thread.id)) {
      const content = await getLiveTranscript(thread.id).catch(() => '')
      setMeetingTranscriptContext(extractTranscriptBodyForContext(content))
      return content
    }
    if (thread.savedTranscript) {
      const data = await getSavedTranscript(thread.id.toString()).catch(() => undefined)
      const content = data?.content || ''
      setMeetingTranscriptContext(extractTranscriptBodyForContext(content))
      return content
    }
    setMeetingTranscriptContext('')
    return ''
  }, [recordingHandlers, thread.id, thread.savedTranscript])

  const openMeetingChat = async () => {
    if (isMeetingChatMounted) {
      dispatchMeetingChatLifecycle({ type: 'open' })
      return
    }
    await refreshMeetingTranscriptContext()
    setMeetingChatInitialInput('What did I miss?')
    setMeetingChatInputNonce(value => value + 1)
    setBriefPrepExpanded(true)
    dispatchMeetingChatLifecycle({ type: 'open' })
  }

  const isMyActionItem = useCallback(
    (taskText: string) => isOwnedByCurrentUser(taskText, userName, userEmail),
    [userEmail, userName],
  )

  const actionItemPrompt = useCallback((taskText: string) => {
    const meetingTitle = meeting?.title || thread.subtitle || 'this meeting'
    return `Help me complete this action item from "${meetingTitle}": ${taskText}. ` +
      'Use the meeting notes and transcript for context, identify the next concrete step, and use my connected tools where helpful. ' +
      'Let me review the plan before sending messages, creating events, or making other external changes.'
  }, [meeting?.title, thread.subtitle])

  const actionItemHref = useCallback(
    (taskText: string) => `knapsack://prompt/${encodeURIComponent(actionItemPrompt(taskText))}`,
    [actionItemPrompt],
  )

  const openActionItemInMeetingChat = useCallback(async (taskText: string) => {
    await refreshMeetingTranscriptContext()
    setMeetingChatInitialInput(actionItemPrompt(taskText))
    setMeetingChatInputNonce(value => value + 1)
    expandMeetingChat()
    setBriefPrepExpanded(true)
    dispatchMeetingChatLifecycle({ type: 'open' })
  }, [actionItemPrompt, expandMeetingChat, refreshMeetingTranscriptContext])

  const toggleMeetingChatExpanded = useCallback(() => {
    const maxHeight = maxMeetingChatHeight()
    const isExpanded = Math.abs(meetingChatHeightRef.current - maxHeight) < 8
    updateMeetingChatHeight(isExpanded ? MEETING_CHAT_DEFAULT_HEIGHT : maxHeight, true)
  }, [updateMeetingChatHeight])

  const handleMeetingChatResizeStart = useCallback((event: React.PointerEvent<HTMLButtonElement>) => {
    event.preventDefault()
    event.currentTarget.setPointerCapture(event.pointerId)
    meetingChatResizeRef.current = {
      pointerId: event.pointerId,
      startY: event.clientY,
      startHeight: meetingChatHeightRef.current,
    }
    meetingChatDidDragRef.current = false
    setIsMeetingChatResizing(true)
    document.body.style.cursor = 'ns-resize'
    document.body.style.userSelect = 'none'
  }, [])

  const handleMeetingChatResizeMove = useCallback((event: React.PointerEvent<HTMLButtonElement>) => {
    const drag = meetingChatResizeRef.current
    if (!drag || drag.pointerId !== event.pointerId) return
    const delta = drag.startY - event.clientY
    if (Math.abs(delta) > 3) meetingChatDidDragRef.current = true
    updateMeetingChatHeight(drag.startHeight + delta)
  }, [updateMeetingChatHeight])

  const handleMeetingChatResizeEnd = useCallback((event: React.PointerEvent<HTMLButtonElement>) => {
    const drag = meetingChatResizeRef.current
    if (!drag || drag.pointerId !== event.pointerId) return
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
    meetingChatResizeRef.current = null
    setIsMeetingChatResizing(false)
    document.body.style.cursor = ''
    document.body.style.userSelect = ''
    updateMeetingChatHeight(meetingChatHeightRef.current, true)
  }, [updateMeetingChatHeight])

  const handleMeetingChatResizeClick = useCallback(() => {
    if (meetingChatDidDragRef.current) {
      meetingChatDidDragRef.current = false
      return
    }
    toggleMeetingChatExpanded()
  }, [toggleMeetingChatExpanded])

  const handleMeetingChatResizeKeyDown = useCallback((event: React.KeyboardEvent<HTMLButtonElement>) => {
    let nextHeight: number | undefined
    if (event.key === 'ArrowUp') nextHeight = meetingChatHeightRef.current + 48
    else if (event.key === 'ArrowDown') nextHeight = meetingChatHeightRef.current - 48
    else if (event.key === 'Home') nextHeight = MEETING_CHAT_MIN_HEIGHT
    else if (event.key === 'End') nextHeight = maxMeetingChatHeight()
    if (nextHeight === undefined) return
    event.preventDefault()
    updateMeetingChatHeight(nextHeight, true)
  }, [updateMeetingChatHeight])

  useEffect(() => {
    if (!isMeetingChatMounted) return
    const refresh = () => refreshMeetingTranscriptContext().catch(() => '')
    refresh()
    const interval = recordingHandlers.isRecording(thread.id)
      ? setInterval(refresh, 10000)
      : undefined
    return () => {
      if (interval) clearInterval(interval)
    }
  }, [isMeetingChatMounted, recordingHandlers, refreshMeetingTranscriptContext, thread.id])

  const meetingChatContext = useMemo(() => {
    const participantList = meeting?.participants
      ?.map(p => {
        const participant = p.name ? `${p.name} (${p.email})` : p.email
        return userEmailSet.has(p.email.trim().toLowerCase()) ? `${participant} [you]` : participant
      })
      .filter(Boolean)
      .join(', ') || 'Unknown'
    const lines = [
      'You are answering from the inline meeting chat. Use this meeting’s notes first for what happened; the brief is preparation, not evidence of outcomes.',
      'For catch-up requests like “What did I miss?”, summarize only what this meeting’s transcript and notes establish. Either source is enough. Check the local meeting tools if the embedded snapshot is empty or incomplete. If neither source has usable content, briefly say there is nothing to recap yet. Do not substitute the meeting brief, calendar, or other sources for what happened.',
      `Meeting thread id: ${thread.id}`,
      meetingChatNotesSection(notesMarkdown),
      meetingChatBriefSection(briefPrepContent),
      'You are answering from the inline meeting chat. Answer from the meeting brief, notes, transcript, and details below before using broader memory.',
      'You have the same browser, web search, native integrations, and Knapsack Studio connector tools as the main chat. Use them when they materially improve the answer or when the user asks you to look something up.',
      'For short follow-ups, resolve the subject from the preceding conversation before answering. If a web/PDF fetch or text proxy fails, try the original official URL in the browser or an accessible official HTML page. Never invent source contents or conflate enforcement jurisdictions with current license jurisdictions; cite what you actually verified and state uncertainty plainly.',
      'For transcript or note questions, use the local meeting tools with the thread id below if the embedded snapshot is incomplete. If a required Studio connector is disconnected, explain which one is needed so the chat can offer its inline Connect action.',
      `The user is ${userName || 'the signed-in user'}${userEmail ? ` (${userEmail})` : ''}. Address the user directly and do not confuse them with external attendees.`,
      `The user's email identities are: ${Array.from(userEmailSet).join(', ') || 'unknown'}.`,
      '',
      'Meeting details:',
      `- Title: ${meeting?.title || thread.subtitle || 'Meeting'}`,
      `- Meeting thread id: ${thread.id}`,
      `- Participants: ${participantList}`,
      meeting?.start ? `- Start: ${dayjs.unix(meeting.start).format('MMM D, YYYY h:mm A')}` : '',
      meeting?.end ? `- End: ${dayjs.unix(meeting.end).format('MMM D, YYYY h:mm A')}` : '',
      meeting?.description ? `- Description: ${descriptionForPrompt(meeting.description)}` : '',
      `- Recording status: ${recordingHandlers.isRecording(thread.id) ? 'currently recording' : 'not recording'}`,
      '',
      'Transcript:',
      meetingTranscriptContext || 'No transcript text is in this snapshot. This does not establish whether saved transcript text exists.',
    ]
    return lines.filter(line => line !== '').join('\n')
  }, [briefPrepContent, meeting, meetingTranscriptContext, notesMarkdown, recordingHandlers, thread.id, thread.savedTranscript, thread.subtitle, userEmail, userEmailSet, userName])

  // Completed meetings should open as polished notes. Editing is opt-in so the
  // document doesn't flash a toolbar or flatten rich Markdown on first render.
  const [isEditing, setIsEditing] = useState(!wasRecorded)
  const [prepContent, setPrepContent] = useState('')
  const [isPrepGenerating, setIsPrepGenerating] = useState(false)
  const [suggestedCalendarEvent, setSuggestedCalendarEvent] = useState<Meeting | null>(null)
  const [showCalendarPicker, setShowCalendarPicker] = useState(false)
  const [showAttendeePicker, setShowAttendeePicker] = useState(false)
  const meetingPeopleActions = useMeetingPeopleActions(
    showAttendeePicker, exactMeetingPeopleLocator(thread.id, feedItemId, Number(meeting?.id), meeting?.start), userEmail,
  )
  const calendarPickerRef = useRef<HTMLDivElement>(null)
  const attendeePickerRef = useRef<HTMLDivElement>(null)

  const [inlineInsights, setInlineInsights] = useState<Array<{id: number; mins: number; text: string}>>([])
  const sameDayMeetings = useMemo(() => {
    if (!feed.meetings || meeting) return []
    const day = dayjs(timestamp).format('YYYY-MM-DD')
    return Object.values(feed.meetings).filter(
      m => dayjs(m.start * 1000).format('YYYY-MM-DD') === day,
    ).sort((a, b) => a.start - b.start)
  }, [feed.meetings, timestamp, meeting])

  const attendeeNames = useMemo(
    () => meeting?.participants.map(p => p.name || p.email.split('@')[0]).filter(Boolean) ?? [],
    [meeting?.participants],
  )







  useEffect(() => {
    if (!showCalendarPicker && !showAttendeePicker) return
    const handler = (e: MouseEvent) => {
      if (calendarPickerRef.current && !calendarPickerRef.current.contains(e.target as Node)) {
        setShowCalendarPicker(false)
      }
      if (attendeePickerRef.current && !attendeePickerRef.current.contains(e.target as Node)) {
        setShowAttendeePicker(false)
      }
    }
    document.addEventListener('mousedown', handler)
    return () => document.removeEventListener('mousedown', handler)
  }, [showAttendeePicker, showCalendarPicker])

  const templatePrompt: MeetingTemplatePrompt = useMemo(() => {
    if (thread.promptTemplate) {
      return MEETING_TEMPLATES[thread.promptTemplate]
    }
    return INTERNAL_MEETING
  }, [thread.promptTemplate])

  const hasActionItems = useCallback(() => {
    if (!notesMarkdown) return false
    const actionItems = extractActionItems(notesMarkdown)
    return actionItems.length > 0
  }, [notesMarkdown])

  const editor = useEditor({
    extensions: [
      StarterKit.configure({
        heading: false,
        bulletList: {
          keepMarks: true,
          HTMLAttributes: {
            class: 'list-disc ml-4 text-sm',
          },
        },
        orderedList: {
          keepMarks: true,
          HTMLAttributes: {
            class: 'list-decimal ml-4 text-sm',
          },
        },
        listItem: {
          HTMLAttributes: {
            class: 'my-1 text-sm',
          },
        },
        paragraph: {
          HTMLAttributes: {
            class: 'text-black',
          },
        },
        code: {
          HTMLAttributes: {
            class: 'text-black',
          },
        },
      }),
      Heading.extend({
        levels: [1, 2],
        renderHTML({ node, HTMLAttributes }) {
          const level = this.options.levels.includes(node.attrs.level)
            ? node.attrs.level
            : this.options.levels[0]
          const classes: Record<number, string> = {
            1: 'text-lg font-InterTight font-bold mt-2 leading-7',
            2: 'text-base font-semibold leading-6 mt-1 ',
          }
          return [
            `h${level}`,
            mergeAttributes(this.options.HTMLAttributes, HTMLAttributes, {
              class: `${classes[level]}`,
            }),
            0,
          ]
        },
      }).configure({ levels: [1, 2] }),
      Typography,
      TextStyle,
      Color,
      Highlight.configure({
        multicolor: true,
      }),
      Table.configure({
        resizable: true,
        HTMLAttributes: { class: 'notetaker-note__table' },
      }),
      TableRow,
      TableHeader,
      TableCell,
      TaskList.configure({
        HTMLAttributes: { class: 'notetaker-note__task-list' },
      }),
      TaskItemExtension.configure({ nested: true }),
      Markdown.configure({
        transformPastedText: true,
        transformCopiedText: true,
      }),
      Placeholder.configure({
        placeholder: 'Start typing your meeting notes...',
        emptyEditorClass: 'is-editor-empty',
      }),
    ],
    onUpdate: ({ editor }) => {
      const renderingSaved = isRenderingSavedGeneration()
      if (!renderingSaved) notesHydrationRevision.current++
      const htmlContent = editor.getHTML()
      // Preserve serializer escapes: removing \| corrupts table columns.
      const markdownContent = editor.storage.markdown.getMarkdown()
        .replace(/\n{3,}/g, '\n\n')  // Replace 3+ newlines with double newlines

      setContent(htmlContent)
      setNotesMarkdown(markdownContent)
      setMarkdown(markdownContent)
      // The generation already received a durable write acknowledgement.
      // A Tiptap update for rendering must not enqueue a second note write.
      if (renderingSaved) return
      localStorage.setItem(`meeting-notes-draft:${thread.id}`, markdownContent)
      setSaveState('Saving…')

      if (thread.id) {
        void debouncedSave(thread.id, markdownContent, bindNotesSave())?.catch(() => {})
      }
    },
    editorProps: {
      attributes: {
        class:
          'leading-sm text-sm focus:outline-none focus:ring-0 focus:ring-transparent text-wrap p-3 rounded-md',
      },
      handleKeyDown: (view, event) => {
        if (event.key === 'Enter' && !event.shiftKey) {
          const { selection } = view.state
          const { $from, empty } = selection
          const { state } = view
          const { doc } = state
          const firstLine = doc.textBetween(0, doc.content.firstChild?.nodeSize || 0, '\n')
          if (!isTitleSet) {
            feed.renameMeeting(thread.id, firstLine, feedItemId)
            setIsTitleSet(true)
          }

          if (empty && $from.parent.type.name === 'listItem' && $from.parent.content.size === 0) {
            editor?.commands.liftListItem('listItem')
            return true
          }
        } else if (['ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight'].includes(event.key)) {
          return false // Return false to allow default arrow key behavior
        }
        return false
      },
    },
  })

  React.useLayoutEffect(()=>{
    finishingEdit.current=false
    if(editor && !editor.isDestroyed)editor.setEditable(true,false)
  },[editor,userEmail,thread.id])

  const {
    isLLMLoading,
    streamingMarkdown,
    synthesisPhase,
    error: synthesisError,
    errorThreadId,
    synthesizeContent,
    retryPreview,
    dismissRetryPreview,
    saveNotes,
    bindNotesSave,
    isRenderingSavedGeneration,
    setContent,
    setMarkdown,
  } =
    useMeetingSynthesis(editor, addToLLMQueue, onSynthesisFinish, templatePrompt, { name: userName, email: userEmail, emails: Array.from(userEmailSet) }, userEmail || '', thread.id)

  const currentRetryPreview=retryPreview?.threadId===thread.id?retryPreview:null
  const previewRetryNotes=()=>{void synthesizeContent(thread.id,'',meeting,'preview').catch(()=>{})}

  const [saveState, setSaveState] = useState('')
  const debouncedSave = useMemo(() => createNotesAutosave({
    saved:(threadId,markdownContent)=>{
      if(localStorage.getItem(`meeting-notes-draft:${threadId}`)===markdownContent){
        localStorage.removeItem(`meeting-notes-draft:${threadId}`)
        if(activeNotesThreadIdRef.current===threadId)setSaveState('Saved')
      }
    },
    failed:threadId=>{if(activeNotesThreadIdRef.current===threadId)setSaveState('Could not save. Your draft is kept on this device.')},
  }),[])
  useEffect(() => {
    return () => {
      void debouncedSave.flush()?.catch(() => {})
    }
  }, [debouncedSave])

  const [slackShareOpen, setSlackShareOpen] = useState(false)
  useEffect(() => setSlackShareOpen(false), [thread.id, userEmail])
  const [spellingUser, setSpellingUser] = useState('')
  const [spellingEmail, setSpellingEmail] = useState('')
  useEffect(() => {
    let active = true
    setSpellingUser('')
    const refresh=()=>{setSpellingUser('');setSpellingEmail('');void KNLocalStorage.getItem('KN_PROFILE').then(profile=>{
      if(active && userEmail && profile?.email?.toLowerCase()===userEmail.toLowerCase()){setSpellingUser(profile?.uuid || '');setSpellingEmail(userEmail.toLowerCase())}
    }).catch(()=>{})}
    refresh();window.addEventListener(PROFILE_CHANGED_EVENT,refresh)
    return () => { active = false;window.removeEventListener(PROFILE_CHANGED_EVENT,refresh) }
  }, [userEmail])
  const activeSpellingUser=userEmail && spellingEmail===userEmail.toLowerCase() ? spellingUser : ''
  const templateReceiptIdentity = JSON.stringify([activeSpellingUser, userEmail, thread.id, getProfileRevision()])
  const [savedTemplate, setSavedTemplate] = useState<{ identity: string; body: string; key: string } | null>(null)
  useEffect(() => {
    if (!activeSpellingUser || !userEmail || !notesMarkdown.trim() || isInitialLoading || notesReadError) return
    let current = true
    const revision = getProfileRevision()
    void findSavedMeetingTemplate(localStorage, { uuid: activeSpellingUser, email: userEmail, threadId: thread.id }, notesMarkdown)
      .then(key => {
        if (current && revision === getProfileRevision()) {
          setSavedTemplate(key ? { identity: templateReceiptIdentity, body: notesMarkdown, key } : null)
        }
      })
    return () => { current = false }
  }, [activeSpellingUser, userEmail, thread.id, templateReceiptIdentity, notesMarkdown, isInitialLoading, notesReadError, isLLMLoading])
  const confirmedTemplateKey = !isInitialLoading && !notesReadError &&
    savedTemplate?.identity === templateReceiptIdentity && savedTemplate.body === notesMarkdown
    ? savedTemplate.key : null
  const confirmedTemplate = confirmedTemplateKey && Object.prototype.hasOwnProperty.call(MEETING_TEMPLATES, confirmedTemplateKey)
    ? MEETING_TEMPLATES[confirmedTemplateKey] : null

  const selectedTemplateRef = useRef(templatePrompt.key)
  selectedTemplateRef.current = templatePrompt.key
  const pendingTemplateGeneration = useRef<string | null>(null)

  const regenerateWithSelectedTemplate = async () => {
    const threadId = thread.id
    const profileRevision = getProfileRevision()
    const viewEpoch = notesViewEpoch.current
    const editRevision = notesHydrationRevision.current
    const selectedKey = templatePrompt.key
    const requestKey = JSON.stringify([threadId, viewEpoch, profileRevision])
    if (pendingTemplateGeneration.current === requestKey) return
    pendingTemplateGeneration.current = requestKey
    const current = () => activeNotesThreadIdRef.current === threadId &&
      selectedTemplateRef.current === selectedKey &&
      profileRevision === getProfileRevision() && viewEpoch === notesViewEpoch.current &&
      editRevision === notesHydrationRevision.current
    try {
      const existing = await fetchNotes(undefined, true)
      if (!current()) return
      await synthesizeContent(threadId, existing ?? '', meeting)
    } catch {
      // The synthesis hook already exposes generation failures. A separate
      // scoped-read failure is shown without discarding the current notes.
      if (current()) setSaveState('Could not finish regeneration. Check your saved notes or retry.')
    } finally {
      if (pendingTemplateGeneration.current === requestKey) pendingTemplateGeneration.current = null
    }
  }

  const notesEdit = useNotesEditReview({
    accountScope: activeSpellingUser,
    spellings: () => JSON.stringify(readCorrections(activeSpellingUser)),
    threadId: thread.id, completed: !!wasRecorded && !recordingHandlers.isRecording(thread.id),
    notes: notesMarkdown, context: meetingChatContext.replace(`${meetingChatNotesSection(notesMarkdown)}\n`, ''), queue: addToLLMQueue,
    flush: async () => { await debouncedSave.flush() },
    saved: value => {
      const normalized = normalizeMeetingNotesMarkdown(value)
      notesHydrationRevision.current++; setNotesMarkdown(normalized); setMarkdown(normalized)
      editor?.commands.setContent(editor?.storage.markdown.parser.parse(normalized) || normalized, false)
    },
  })

  React.useLayoutEffect(() => {
    // The editor instance is shared while navigating between meetings. Clear
    // it before the browser paints the next meeting so private notes from the
    // previous selection cannot flash while the new request is in flight.
    notesViewEpoch.current++
    setRecordingMetadata(null)
    setIsInitialLoading(true)
    setNotesReadError(null)
    setNotesMarkdown('')
    setMarkdown('')
    editor?.commands.setContent('', false)
    return () => { notesViewEpoch.current++ }
  }, [thread.id, userEmail])

  useEffect(() => {
    const requestedThreadId = thread.id
    const notesController = new AbortController()

    const refreshStatus = async () => {
      const statusRecord = await statusRecordByThreadID(requestedThreadId)
      const statusDisable = await isRecordingStatus()
      if (activeNotesThreadIdRef.current !== requestedThreadId) return

      recordingHandlers.setIsRecording(requestedThreadId, statusRecord)
      if (statusDisable && statusDisable.isRecording) {
        setDisableIsRecording(statusDisable.threadId !== requestedThreadId)
      }
    }

    if (requestedThreadId) {
      // Safety timeout: if fetchNotes hangs (e.g. server temporarily busy),
      // clear the skeleton after 8 seconds so the view isn't stuck forever.
      if (initialLoadingTimerRef.current) clearTimeout(initialLoadingTimerRef.current)
      initialLoadingTimerRef.current = setTimeout(() => setIsInitialLoading(false), 8000)
      void fetchNotes(notesController.signal)
      void refreshStatus()
    }
    return () => {
      notesController.abort()
      if (initialLoadingTimerRef.current) clearTimeout(initialLoadingTimerRef.current)
    }
  }, [thread.id, editor, isLLMLoading, synthesisState, userEmail, activeSpellingUser])

  useEffect(() => {
    closeTranscript()
    closeTasks()
  }, [thread.id])

  useEffect(() => {
    const unlistenAutoStopRecordingPromise = listen(
      'start_recording',
      async (event: TauriEvent<{ openUrl: boolean }>) => {
        if (!disableIsRecording) {
          handleRecordClick(event.payload.openUrl)
        }
      },
    )
      const unlistenAutoStartRecordingPromise = listen(
        'stop_recording',
        async (event: TauriEvent<{ threadId?: number | null; captureId?: string }>) => {
        const captureId = event.payload?.captureId
        if (!captureId || event.payload.threadId !== thread.id) return

        const statusDisable = await isRecordingStatus()
        if (!statusDisable || !statusDisable.isRecording || statusDisable.threadId !== thread.id ||
          statusDisable.captureId !== captureId || activeNotesThreadIdRef.current !== thread.id) return
        setDisableIsRecording(false)
        // Do NOT update isRecording state here — stopRecording() manages it.
        // Setting it to false before calling handleStopRecording would cause
        // wasRecording to be false inside stopRecording, preventing note generation.
        requestStopRecording('Automatic', captureId)
      },
    )
    // Listen for heartbeat insights during recording — always show inline, notify if proactive mode on
    const unlistenHeartbeatPromise = listen(
      'meeting_heartbeat',
      async (event: TauriEvent<{ threadId: number; insight: string; elapsedMinutes: number }>) => {
        if (event.payload.threadId !== thread.id) return
        const { insight, elapsedMinutes } = event.payload
        const mins = Math.round(elapsedMinutes)
        setInlineInsights(prev => [...prev, { id: Date.now(), mins, text: insight }])
        const isProactive = localStorage.getItem('moltbot_proactive_mode') === 'true'
        if (isProactive) {
          invoke('show_notification_window', {
            eventId: null,
            buttonConfigs: [{ buttonText: 'Dismiss', buttonHandler: 'dismiss_notification_handler' }],
            title: `Meeting insight (${mins} min)`,
            time: insight,
          }).catch(e => console.error('Failed to show meeting insight notification:', e))
        }
      },
    )
    return () => {
      unlistenAutoStopRecordingPromise.then(unlisten => unlisten())
      unlistenAutoStartRecordingPromise.then(unlisten => unlisten())
      unlistenHeartbeatPromise.then(unlisten => unlisten())
    }
  }, [thread.id, editor, isLLMLoading, synthesisState])

  useEffect(() => {
    setIsEditing(!wasRecorded)
  }, [recordingHandlers.hasSynthesized])

  // Auto-generate title for ad hoc / untitled meetings after notes are synthesized
  useEffect(() => {
    if (!isTitleSet && recordingHandlers.hasSynthesized(thread.id) && notesMarkdown) {
      // Extract title from the generated notes:
      // 1. First markdown heading (# Title)
      // 2. First non-empty line
      // 3. First ~60 chars of content
      let autoTitle = ''
      const lines = notesMarkdown.split('\n').filter(l => l.trim())
      for (const line of lines) {
        const headingMatch = line.match(/^#{1,3}\s+(.+)/)
        if (headingMatch) {
          autoTitle = headingMatch[1].trim()
          break
        }
      }
      if (!autoTitle && lines.length > 0) {
        // Use the first meaningful line, stripped of markdown formatting
        autoTitle = lines[0]
          .replace(/^[#*\->\s]+/, '')
          .replace(/\*\*/g, '')
          .trim()
      }
      if (autoTitle) {
        // Cap at 60 chars
        if (autoTitle.length > 60) {
          autoTitle = autoTitle.substring(0, 57) + '...'
        }
        feed.renameMeeting(thread.id, autoTitle, feedItemId)
        setIsTitleSet(true)
      }
    }
  }, [recordingHandlers.hasSynthesized(thread.id), notesMarkdown, isTitleSet])

  // After synthesis, prompt to attach ad-hoc notes to a nearby calendar event that has no notes yet.
  useEffect(() => {
    if (!recordingHandlers.hasSynthesized(thread.id) || meeting || suggestedCalendarEvent) return
    const FORTY_FIVE_MIN = 45 * 60 * 1000
    const meetingTime = timestamp.getTime()
    for (const feedItems of Object.values(feed.feedContent)) {
      for (const fi of feedItems) {
        if (!fi.calendarEvent || fi.id === feedItemId) continue
        const hasNotes = fi.threads?.some(t => t.threadType === ThreadType.MEETING_NOTES)
        if (hasNotes) continue
        const calStart = fi.calendarEvent.start
          ? fi.calendarEvent.start * 1000
          : fi.timestamp.getTime()
        if (Math.abs(calStart - meetingTime) <= FORTY_FIVE_MIN) {
          setSuggestedCalendarEvent(fi.calendarEvent)
          return
        }
      }
    }
  }, [recordingHandlers.hasSynthesized(thread.id)])

  // A scheduled preparation and opening the same occurrence share the cache.
  useEffect(() => {
    if (!meeting?.event_id || wasRecorded || !userEmail) return
    const authority = meetingBriefAuthority()
    let disposed = false
    const isCurrent = () => !disposed && authority === meetingBriefAuthority()
    setBriefPrepContent('')
    setBriefPrepSources(['Calendar'])
    setBriefSavedAt(null)
    setBriefError('')
    setBriefCitations([])
    setIsBriefPrepGenerating(true)
    const refresh = refreshBriefRef.current
    refreshBriefRef.current = false
    void requestMeetingBrief({ meeting, userEmail, userEmails: userEmailSet, userName, threadId: thread.id, addToLLMQueue }, {
      refresh, isCurrent,
    }).then(value => {
      if (!isCurrent()) return
      setBriefPrepContent(value.content)
      setBriefPrepSources(value.sources)
      setBriefCitations(value.publicSources || [])
      setBriefSavedAt(value.savedAt)
    }).catch(() => {
      if (isCurrent()) setBriefError('Brief preparation did not finish. Refresh to try again.')
    }).finally(() => {
      if (isCurrent()) setIsBriefPrepGenerating(false)
    })
    return () => { disposed = true }
  }, [addToLLMQueue, briefRefresh, meeting, thread.id, userEmail, userEmailSet, userName, wasRecorded])

  const getRunParamObject = () => {
    if (runParam) {
      try {
        return JSON.parse(runParam)
      } catch (error) {
        console.error('Error parsing runParam:', error)
        return {}
      }
    }
    return {}
  }

  const fetchNotes = async (signal?: AbortSignal, failClosed = false, requireMissing = false): Promise<string | null> => {
    const requestedThreadId = thread.id
    // A post-stop source read supplies the queue; it does not own editor hydration.
    const ticket = failClosed ? null : ++notesReadTicket.current
    const viewEpoch=notesViewEpoch.current
    try {
      const profileRevision = getProfileRevision()
      const editRevision = notesHydrationRevision.current
      const profile = await KNLocalStorage.getItem('KN_PROFILE')
      if (!profile?.email || !profile.uuid || (userEmail && profile.email.toLowerCase() !== userEmail.toLowerCase())) {
        const missingProfile = !profile?.email || !profile.uuid
        const message = missingProfile
          ? 'Sign in to Knapsack to load saved meeting notes.'
          : 'Switch back to the account that opened this meeting, then retry loading notes.'
        if (failClosed) throw new Error(message)
        if (!signal?.aborted && activeNotesThreadIdRef.current === requestedThreadId &&
            notesViewEpoch.current === viewEpoch && ticket === notesReadTicket.current &&
            profileRevision === getProfileRevision()) {
          // An upcoming calendar preview can open before Desktop sign-in.
          // Do not replace the account-bound read with a less-scoped fallback.
          const previewOnly = missingProfile && typeof meeting?.start === 'number' &&
            meeting.start > Date.now() / 1000 && !thread.recorded && !thread.savedTranscript
          setNotesReadError(previewOnly ? null : message)
        }
        return null
      }
      const data = await getSavedMeetingNotes(requestedThreadId,{email:profile.email,uuid:profile.uuid})
      if (data.success !== true || !data.data || data.data.thread_id !== requestedThreadId || typeof data.data.exists !== 'boolean' || (data.data.exists ? typeof data.data.notes !== 'string' : data.data.notes !== null)) throw new Error('Saved notes could not be read.')
      const outcome=classifyMeetingNotesRead({
        aborted:signal?.aborted === true,
        sameMeeting:activeNotesThreadIdRef.current === requestedThreadId && notesViewEpoch.current === viewEpoch,
        sameProfile:profileRevision === getProfileRevision(),
        sameEdit:editRevision === notesHydrationRevision.current,
        currentHydration:ticket === notesReadTicket.current,
        forSynthesis:failClosed,
      })
      if (outcome === 'reject-synthesis') throw new Error('Meeting notes or account changed during preparation. Retry notes.')
      if (outcome === 'ignore') return null
      const draft=localStorage.getItem(`meeting-notes-draft:${requestedThreadId}`)
      const notesExist=data.data.exists
      if (outcome === 'read-for-synthesis') {
        if (requireMissing && (notesExist || data.data.recording?.transcriptAvailable !== true)) {
          throw new Error('Notes or transcript changed. Reopen this meeting before retrying.')
        }
        return draft ?? (notesExist ? normalizeMeetingNotesMarkdown(data.data.notes || '') : null)
      }
      {
        setNotesReadError(null)
        const recording=data?.data?.recording
        if (typeof recording?.recorded==='boolean' && typeof recording?.transcriptAvailable==='boolean') {
          setRecordingMetadata({threadId:requestedThreadId,accountEmail:profile.email,profileRevision,recorded:recording.recorded,transcriptAvailable:recording.transcriptAvailable,notesExist})
        } else {
          setRecordingMetadata(null)
        }
        if (notesExist || draft !== null) {
          // Never replace an unsaved edit with a background read or generation refresh.
          const normalizedNotes = draft ?? normalizeMeetingNotesMarkdown(data?.data?.notes || '')
          if (draft !== null) { setIsEditing(true); setSaveState('Unsaved draft restored') }
          setNotesMarkdown(normalizedNotes)
          const parsedNotes = editor?.storage.markdown.parser.parse(normalizedNotes)
          editor?.commands.setContent(parsedNotes || normalizedNotes, false)
          return normalizedNotes
        } else {
          setNotesMarkdown('')
          setMarkdown('')
          editor?.commands.setContent('', false)
          // Opening a completed meeting is read-only. Note synthesis belongs to
          // the stop-recording flow (or an explicit regenerate action), never a
          // navigation side effect: otherwise every visit can spend tokens and
          // overwrite notes when the notes endpoint is temporarily stale.
          return null
        }
      }
    } catch (error) {
      if (signal?.aborted || (error instanceof DOMException && error.name === 'AbortError')) {
        return null
      }
      if (activeNotesThreadIdRef.current === requestedThreadId && ticket === notesReadTicket.current) setNotesReadError('Could not load saved notes. Your notes and recording are preserved.')
      if (error instanceof Error) {
        logError(error, {
          additionalInfo: 'Error fetching notes MeetingNotesMode',
          error: error.message,
        })
      } else {
        logError(new Error(String(error)), {
          additionalInfo: 'Error fetching notes MeetingNotesMode',
          error: String(error),
        })
      }
      if (failClosed) throw error
    } finally {
      if (!signal?.aborted && activeNotesThreadIdRef.current === requestedThreadId && ticket === notesReadTicket.current) {
        setIsInitialLoading(false)
      }
    }
    return null
  }

  const checkTranscriptSaved = async () => {
    thread.recorded = true
    setRecordingMetadata(null)

    if (await shouldSaveTranscript()) {
      thread.savedTranscript = '/placeholder/transcript'
    }
  }

  const handleRecordClick = (isStart: boolean) => isStart
    ? startCalendarRecordingAction(meeting, () => recordMeeting(isStart))
    : recordMeeting(isStart)

  const recordMeeting = async (isStart: boolean) => {
    const saveTranscript = await shouldSaveTranscript()
    const runParamsObj = getRunParamObject()
    // The recorder expects the local calendar row ID, not Google's opaque
    // event_id string. Without it, the scheduled-end fallback has no end time.
    const localMeetingId = Number(meeting?.id)
    const paramId = Number(runParamsObj.event_id)
    const eventId = Number.isSafeInteger(localMeetingId) && localMeetingId > 0
      ? localMeetingId
      : Number.isSafeInteger(paramId) && paramId > 0 ? paramId : 0
    try {
      await recordingHandlers.startRecording(
        setFeedIsRecording,
        saveTranscript,
        thread.id,
        feedItemId,
        eventId,
        getEventUrl(meeting),
        isStart,
      )
      // Show the live recording banner on first start
      setShowLiveBanner(true)
      // Auto-attach to the calendar event that best overlaps with the current time
      if (!meeting && feed.meetings && feedItemId != null) {
        const nowMs = Date.now()
        const WINDOW_MS = 15 * 60 * 1000
        let bestMatch: Meeting | null = null
        let bestDist = Infinity
        for (const m of Object.values(feed.meetings)) {
          const startMs = m.start * 1000
          const endMs = m.end * 1000
          if (nowMs >= startMs - WINDOW_MS && nowMs <= endMs + WINDOW_MS) {
            const dist = Math.abs(startMs - nowMs)
            if (dist < bestDist) {
              bestDist = dist
              bestMatch = m
            }
          }
        }
        if (bestMatch) {
          feed.attachNotesToCalendarEvent(feedItemId, bestMatch)
          if (!isTitleSet) {
            feed.renameMeeting(thread.id, bestMatch.title, feedItemId)
            setEditableTitle(bestMatch.title)
            setIsTitleSet(true)
          }
        }
      }
    } catch (err: any) {
      const msg: string = err?.message || ''
      const isPermissionIssue = msg.includes('permission') || msg.includes('Permission') || msg.includes('Recording requires')
      const isMacOSIssue = msg.includes('macOS') || msg.includes('Sonoma')

      let message: string
      if (isPermissionIssue || isMacOSIssue) {
        // Detailed messages already constructed upstream in RecordingContext
        message = msg || 'Recording requires audio permissions. Please grant access in System Settings > Privacy & Security, then try again.'
      } else if (msg.includes('Permission check failed')) {
        message = msg
      } else if (msg.includes('Recording is already in progress') || msg.includes('already in progress')) {
        message = "A recording is already in progress. Stop the current recording first, or restart Knapsack if you believe no recording is active."
      } else if (msg.includes('Failed to create transcript record')) {
        message = "Couldn't start recording due to a database error. Please restart Knapsack and try again."
      } else if (msg) {
        message = `Couldn't start recording. Error: ${msg}`
      } else {
        message = "Couldn't start recording. Check that your microphone is available and try again."
      }
      if (isPermissionIssue || isMacOSIssue) {
        setPermissionError(message)
      }
      handleErrorContact(message)
    }
  }

  const getEventId = () => {
    const runParamsObj = getRunParamObject()
    const localMeetingId = Number(meeting?.id)
    if (Number.isSafeInteger(localMeetingId) && localMeetingId > 0) return localMeetingId
    const paramId = Number(runParamsObj.event_id)
    return Number.isSafeInteger(paramId) && paramId > 0 ? paramId : 0
  }

  const handleStopRecording = async (type: string, captureId: string) => {
    const stopThreadId = thread.id
    const stopViewEpoch = notesViewEpoch.current
    const stopProfileRevision = getProfileRevision()
    const assertStopViewCurrent = () => {
      if (activeNotesThreadIdRef.current !== stopThreadId || notesViewEpoch.current !== stopViewEpoch || getProfileRevision() !== stopProfileRevision) {
        throw new Error('The meeting or account changed. Saved transcript and notes are preserved.')
      }
    }
    let eventId = getEventId()
    KNAnalytics.trackEvent('Stop recording', { type: type, meetingId: eventId })
    const saveTranscript = await shouldSaveTranscript()

    try {
      assertStopViewCurrent()
      await recordingHandlers.stopRecording(
        () => {
          assertStopViewCurrent()
          return fetchNotes(undefined, true)
        },
        setFeedIsRecording,
        (id, draft, context) => {
          assertStopViewCurrent()
          return synthesizeContent(id, draft, context)
        },
        saveNotes,
        checkTranscriptSaved,
        notesMarkdown,
        thread.id,
        saveTranscript,
        meeting,
        eventId,
        activeSpellingUser && userEmail
          ? () => {
              if (getProfileRevision() === stopProfileRevision) {
                finalizedNotesHandoff.confirmed(stopThreadId, {
                  uuid: activeSpellingUser, email: userEmail, profileRevision: stopProfileRevision,
                })
              }
            }
          : undefined,
        captureId,
      )
    } catch (err: any) {
      const msg: string = err?.message || ''
      let userMessage: string
      if (msg.includes('Mic recording task failed to complete')) {
        userMessage = "Microphone recording stopped unexpectedly. Your transcript was partially saved — meeting notes may be incomplete."
      } else if (msg.includes('Audio output recording task failed to complete')) {
        userMessage = "System audio recording stopped unexpectedly. Your transcript was partially saved — meeting notes may be incomplete."
      } else if (msg.includes('Failed to combine') || msg.includes('generate transcript')) {
        userMessage = "Couldn't process the recording. Check that you have enough disk space, then try regenerating notes from the template menu."
      } else if (msg.includes('Transcript not found') || msg.includes('transcript not found') || msg.includes('Failed to retrieve transcript')) {
        userMessage = "Recording transcript not found. The recording may not have captured audio — try starting a new recording."
      } else if (msg.includes('No thread found') || msg.includes('Failed to get thread') || msg.includes('Failed to update thread')) {
        userMessage = "A database error occurred while saving the recording. Please restart Knapsack and try again."
      } else if (msg) {
        userMessage = `Couldn't stop recording. Error: ${msg}`
      } else {
        userMessage = "Couldn't stop recording. Please try again."
      }
      handleErrorContact(userMessage)
    }
  }

  const stopInFlightRef = useRef(false)
  const requestStopRecording = async (type: string, expectedCaptureId?: string) => {
    if (stopInFlightRef.current) return
    stopInFlightRef.current = true
    setIsEndingMeeting(true)
    try {
      // An automatic event is already bound to the native generation. Manual
      // controls bind to the confirmed capture before awaiting save settings.
      const captureId = expectedCaptureId || recordingHandlers.activeCaptureId
      const status = await isRecordingStatus()
      if (!captureId || !status || !status.isRecording || status.threadId !== thread.id ||
        status.captureId !== captureId || activeNotesThreadIdRef.current !== thread.id) {
        handleErrorContact('The active recording changed. Open it again before stopping.')
        return
      }
      await handleStopRecording(type, captureId)
    } finally {
      stopInFlightRef.current = false
      setIsEndingMeeting(false)
    }
  }

  const finalizedReceipt = React.useSyncExternalStore(
    finalizedNotesHandoff.subscribe,
    () => finalizedNotesHandoff.peek(thread.id),
  )
  const [retryingNotesThread, setRetryingNotesThread] = useState<number | null>(null)
  const [notesHandoffError, setNotesHandoffError] = useState<{ threadId: number; text: string } | null>(null)
  const normalRetryFlight = useRef<symbol | null>(null)
  const retryNormalNotes = async () => {
    if (!missingSavedMeetingNotes || normalRetryFlight.current || isLLMLoading || recordingHandlers.isLoadingNotes(thread.id) || finalizedNotesHandoff.peek(thread.id)) return
    const flight = Symbol()
    normalRetryFlight.current = flight
    const id = thread.id
    const epoch = notesViewEpoch.current
    const scopeRevision = getProfileRevision()
    const viewCurrent = () => activeNotesThreadIdRef.current === id &&
      notesViewEpoch.current === epoch && getProfileRevision() === scopeRevision
    setNotesHandoffError(null)
    setRetryingNotesThread(id)
    const draftKey = `meeting-notes-draft:${id}`
    try {
      const draft = await fetchNotes(undefined, true, true)
      if (!viewCurrent()) return
      const editRevision = notesHydrationRevision.current
      const sourceCurrent = () => viewCurrent() && notesHydrationRevision.current === editRevision
      await synthesizeContent(id, draft ?? '', meeting, 'save', sourceCurrent)
      if (sourceCurrent() && draft !== null && localStorage.getItem(draftKey) === draft) {
        localStorage.removeItem(draftKey)
        setSaveState('Saved')
      }
    } catch {
      if (viewCurrent()) setNotesHandoffError({ threadId: id, text: 'Couldn’t save notes. Your transcript and edits are still available.' })
    } finally {
      if (normalRetryFlight.current === flight) {
        normalRetryFlight.current = null
        setRetryingNotesThread(null)
      }
      if (viewCurrent()) void fetchNotes()
    }
  }

  useEffect(() => {
    const clear = () => setNotesHandoffError(null)
    window.addEventListener(PROFILE_CHANGED_EVENT, clear)
    return () => window.removeEventListener(PROFILE_CHANGED_EVENT, clear)
  }, [])
  useEffect(() => {
    if (!finalizedReceipt || !userEmail || !activeSpellingUser ||
        finalizedReceipt.uuid !== activeSpellingUser ||
        finalizedReceipt.email !== userEmail.toLowerCase() ||
        finalizedReceipt.profileRevision !== getProfileRevision()) return
    let disposed = false
    const id = thread.id
    const epoch = notesViewEpoch.current
    const bound = () => activeNotesThreadIdRef.current === id &&
      notesViewEpoch.current === epoch && getProfileRevision() === finalizedReceipt.profileRevision
    const run = async () => {
      const draftKey = `meeting-notes-draft:${id}`
      try {
        await debouncedSave.flush()
        if (disposed || !bound()) return
        const draft = await fetchNotes(undefined, true)
        // Keep the confirmed receipt if a view left while reading manual notes.
        if (disposed || !bound() || !finalizedNotesHandoff.claim(finalizedReceipt, finalizedReceipt)) return
        const editRevision = notesHydrationRevision.current
        const sourceCurrent = () => bound() && notesHydrationRevision.current === editRevision
        await recordingHandlers.generateNotes(id, async (threadId, notes, context) => {
          await synthesizeContent(threadId, notes, context, 'save', sourceCurrent)
          if (sourceCurrent() && draft !== null && localStorage.getItem(draftKey) === draft) {
            localStorage.removeItem(draftKey)
            setSaveState('Saved')
          }
        }, saveNotes, draft ?? notesMarkdown, meeting)
      } catch {
        if (!disposed && bound()) {
          finalizedNotesHandoff.claim(finalizedReceipt, finalizedReceipt)
          setNotesHandoffError({ threadId: id, text: 'Couldn’t prepare notes. Your transcript and edits are still available.' })
        }
      } finally {
        if (bound()) void fetchNotes()
      }
    }
    void run()
    return () => { disposed = true }
    // A confirmed Stop follows the bound meeting, not incidental rerenders.
  }, [finalizedReceipt, thread.id, userEmail, activeSpellingUser])

  const isSynthesizing = useCallback(() => {
    return recordingHandlers.isLoadingNotes(thread.id) || isLLMLoading ||
      !!finalizedReceipt || retryingNotesThread === thread.id
  }, [recordingHandlers, thread.id, isLLMLoading, finalizedReceipt, retryingNotesThread])

  const isEndingMeetingState = isEndingMeeting || (
    recordingHandlers.isLoadingNotes(thread.id) && !recordingHandlers.isRecording(thread.id) && !wasRecorded
  )
  const endingMeetingStatusText = synthesisPhase === 'saving'
    ? 'Saving your notes…'
    : synthesisPhase === 'writing'
      ? 'Writing your notes…'
      : synthesisPhase === 'reading-transcript'
        ? 'Reading the transcript…'
        : synthesisPhase === 'queued'
          ? 'Waiting for AI to write your notes…'
          : 'Preparing your notes…'

  const showNotesProcessing = isEndingMeetingState || isSynthesizing()

  // The brief is most useful before and during the conversation. Once note
  // synthesis starts, make room for the live notes while leaving the drawer
  // available for anyone who wants to expand it again.
  React.useLayoutEffect(() => {
    if (showNotesProcessing) {
      setBriefPrepExpanded(false)
    }
  }, [showNotesProcessing, thread.id])

  const notesSynthesisActive = isSynthesizing()
  const [warmSlackDestination, setWarmSlackDestination] = useState<WarmSlackNotesSuggestion>()
  const slackScope = slackSuggestionScope(thread.id, userEmail, meeting?.calendar_account_email)
  const eligibleSlackWarmup = !isMeetingRecording && !notesSynthesisActive && !isInitialLoading && !!notesMarkdown.trim()
  const inlineSlackSuggestion = eligibleSlackWarmup ? freshSlackSuggestion(warmSlackDestination, slackScope) : undefined
  useEffect(() => {
    let active = true
    let timer: ReturnType<typeof setTimeout> | undefined
    const invalidate = () => { active = false; setWarmSlackDestination(undefined) }
    setWarmSlackDestination(undefined)
    window.addEventListener(PROFILE_CHANGED_EVENT, invalidate)
    if (eligibleSlackWarmup) {
      if (userEmail) void preloadSlackPicker(userEmail).catch(() => { /* Picker can retry interactively. */ })
      void warmSlackSuggestion(thread.id, userEmail, meeting?.calendar_account_email).then(value => {
        if (!active || !freshSlackSuggestion(value, slackScope)) return
        setWarmSlackDestination(value)
        timer = setTimeout(() => setWarmSlackDestination(undefined), SLACK_SUGGESTION_TTL)
      })
    }
    return () => {
      active = false
      if (timer) clearTimeout(timer)
      window.removeEventListener(PROFILE_CHANGED_EVENT, invalidate)
    }
  }, [slackScope, eligibleSlackWarmup, thread.id, userEmail, meeting?.calendar_account_email])

  const recordingStatusBadge = isMeetingRecording && (
    <span className="notetaker-note__meta-item notetaker-note__meta-item--recording">
      <span className="notetaker-note__recording-dot" aria-hidden="true" />
      Recording
      {!recordingHandlers.isPaused && (
        <span className="notetaker-note__recording-meter" title="If you're speaking and the meter stays low, check Settings → Audio">
          <span>Mic</span>
          <meter min={0} max={1} value={Math.min(1, Math.sqrt(microphoneLevel))} aria-label="Live microphone signal" />
        </span>
      )}
    </span>
  )

  if (!editor || isInitialLoading) {
    return (
      <div className="notetaker-note">
        <div className="notetaker-note__scroll-area">
        <div className="notetaker-note__container">
          <div className="notetaker-note__heading">
            <div className="notetaker-note__heading-layout">
              <div className="flex-1 min-w-0">
                {isEditingTitle ? (
                  <input
                    ref={titleInputRef}
                    className="notetaker-note__title-input"
                    value={editableTitle}
                    onChange={e => setEditableTitle(e.target.value)}
                    onBlur={saveTitleEdit}
                    onKeyDown={e => {
                      if (e.key === 'Enter') { e.preventDefault(); saveTitleEdit() }
                      else if (e.key === 'Escape') { setEditableTitle(thread.subtitle || ''); setIsEditingTitle(false) }
                    }}
                    placeholder="Meeting title..."
                  />
                ) : (
                  <h1
                    className="notetaker-note__title notetaker-note__title--editable"
                    onClick={() => { setIsEditingTitle(true) }}
                    title="Click to edit title"
                  tabIndex={0}
                  onKeyDown={event => { if (event.key === 'Enter' || event.key === ' ' ) { event.preventDefault(); setIsEditingTitle(true) } }}
                  >
                    {editableTitle || thread.subtitle}
                  </h1>
                )}
                <div className="notetaker-note__meta">
                  {recordingStatusBadge}
                  {meetingDisplayDate && <span className="notetaker-note__meta-item">
                    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                      <rect x="3" y="4" width="18" height="18" rx="2" ry="2" />
                      <line x1="16" y1="2" x2="16" y2="6" />
                      <line x1="8" y1="2" x2="8" y2="6" />
                      <line x1="3" y1="10" x2="21" y2="10" />
                    </svg>
                    {meetingDisplayDate}
                  </span>}
                  {wasRecorded && !meeting && sameDayMeetings.length > 0 && (
                    <div className="notetaker-note__link-event-wrap" ref={calendarPickerRef}>
                      <button
                        className="notetaker-note__link-event-btn"
                        onClick={() => setShowCalendarPicker(v => !v)}
                        title="Link to a calendar event"
                      >
                        <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                          <rect x="3" y="4" width="18" height="18" rx="2" ry="2" />
                          <line x1="16" y1="2" x2="16" y2="6" />
                          <line x1="8" y1="2" x2="8" y2="6" />
                          <line x1="3" y1="10" x2="21" y2="10" />
                        </svg>
                        Link to calendar event
                      </button>
                      {showCalendarPicker && (
                        <div className="notetaker-note__calendar-picker">
                          {sameDayMeetings.map(m => (
                            <button
                              key={m.event_id}
                              className="notetaker-note__calendar-picker-item"
                              onClick={() => {
                                if (feedItemId != null) {
                                  feed.attachNotesToCalendarEvent(feedItemId, m)
                                }
                                setShowCalendarPicker(false)
                                setSuggestedCalendarEvent(null)
                              }}
                            >
                              <span className="notetaker-note__calendar-picker-time">
                                {dayjs(m.start * 1000).format('h:mm A')}
                              </span>
                              <span className="notetaker-note__calendar-picker-title">
                                {m.title}
                              </span>
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                  <div className="notetaker-note__record-controls">
                    <CalendarMeetingLink meeting={meeting} recording={isMeetingRecording} />
                    {!wasRecorded && !isEndingMeetingState && (
                      <RecordControlPanel
                        onClickJoin={() => handleRecordClick(true)}
                        onClickRecord={() => handleRecordClick(false)}
                        onClickEnd={() => requestStopRecording('Manually')}
                        onClickPause={() => recordingHandlers.pauseRecording()}
                        onClickResume={() => handleRecordClick(false)}
                        isRecording={recordingHandlers.isRecording(thread.id)}
                        isStarting={recordingHandlers.startingRecordingThreadId === thread.id}
                        isDisabled={disableIsRecording || (recordingHandlers.isAnyRecording && !isMeetingRecording)}
                        isSynthesizing={isSynthesizing()}
                        isPaused={recordingHandlers.isPaused}
                      />
                    )}
                  </div>
                </div>
              </div>
            </div>
          </div>
          {/* Keep one progress surface in the document while the editor loads. */}
          {showNotesProcessing ? (
            <section className="notetaker-note__processing" aria-busy="true" aria-live="polite">
              <div className="notetaker-note__processing-header">
                <span className="notetaker-note__processing-spinner" aria-hidden="true" />
                <div>
                  <strong>{endingMeetingStatusText}</strong>
                  <span>The first lines will appear here shortly.</span>
                </div>
              </div>
              <div className="notetaker-note__processing-track" aria-hidden="true">
                <span />
              </div>
              <div className="notetaker-note__processing-placeholder" aria-hidden="true">
                <span />
                <span />
                <span />
                <span />
              </div>
            </section>
          ) : !recordingHandlers.isRecording(thread.id) && (
            <div className="mt-6 space-y-3 animate-pulse">
              <div className="h-4 bg-gray-200 rounded w-3/4" />
              <div className="h-4 bg-gray-200 rounded w-1/2" />
              <div className="h-4 bg-gray-200 rounded w-5/6" />
              <div className="h-4 bg-gray-200 rounded w-2/3" />
            </div>
          )}
          {/* Show recording notice + stop button when recording during loading */}
          {recordingHandlers.isRecording(thread.id) && (
            <MeetingChatNotice
              meetingPlatform={meeting?.meeting_platform}
              meetingUrl={meeting?.google_meet_url}
            />
          )}
        </div>
        </div>
        {/* Bottom bar stop button available even during loading */}
        {recordingHandlers.isRecording(thread.id) && (
          <div className="notetaker-note__bottom-bar">
            <div className="flex-1" />
            <button
              className="notetaker-note__bottom-stop"
              onClick={() => requestStopRecording('Manually')}
              aria-label="Stop recording"
            >
              Stop recording
            </button>
          </div>
        )}
      </div>
    )
  }

  const extractActionItems = (markdownContent: string): string[] => {
    if (!markdownContent) return []

    const actionItemsRegex = /## Action Items\s+([\s\S]*?)(?=##|$)/i
    const match = markdownContent.match(actionItemsRegex)

    if (!match || !match[1]) return []

    const actionItemsSection = match[1].trim()
    const actionItems = actionItemsSection
      .split('\n')
      .filter(line => line.trim().startsWith('-'))
      .map(line => {
        let cleanedLine = line.trim().replace(/^-\s*/, '').trim()

        cleanedLine = cleanedLine.replace(/\\\[|\\\]|\[|\]/g, '').trim()

        cleanedLine = cleanedLine.replace(/^\s*\[[\s*x*\s*]\s*/, '').trim()

        cleanedLine = cleanedLine.replace(/^\*\*|\*\*$|\*$|^\*/g, '').trim()

        return cleanedLine
      })
      .filter(line => line.length > 0)

    return actionItems
  }

  const convertToTaskItems = (actionItems: string[]): TaskItem[] => {
    return actionItems.map((item, index) => ({
      id: `task-${index}`,
      text: item,
      isCompleted: false,
    }))
  }

  const handleTasksButtonClick = () => {
    if (handleOpenTasks && thread.id) {
      const actionItems = extractActionItems(notesMarkdown)
      const tasks = convertToTaskItems(actionItems)
      handleOpenTasks(thread.id, tasks)
    }
  }

  const onEditClick = async () => {
    if (finishingEdit.current) return
    const editingThreadId = thread.id
    const save = bindNotesSave()
    if (isEditing) {
      finishingEdit.current = true
      editor?.setEditable(false, false)
      try {
        await debouncedSave.flush()
        // Retry the current draft even when a previous autosave failed.
        await save(editingThreadId, notesMarkdown)
        if(!save.isCurrent())return
        if(localStorage.getItem(`meeting-notes-draft:${editingThreadId}`)===notesMarkdown)localStorage.removeItem(`meeting-notes-draft:${editingThreadId}`)
        if (activeNotesThreadIdRef.current !== editingThreadId) return
        setSaveState('Saved')
      } catch { if(save.isCurrent() && activeNotesThreadIdRef.current===editingThreadId)setSaveState('Could not save. Your draft is kept on this device.'); return }
      finally { if(save.isCurrent() && activeNotesThreadIdRef.current===editingThreadId){finishingEdit.current = false;if(editor && !editor.isDestroyed)editor.setEditable(true, false)} }
    }
    if (activeNotesThreadIdRef.current === editingThreadId) setIsEditing(value => !value)
  }

  const getAttendeeLabel = (participant: { name: string; email: string }) =>
    participant.name || participant.email.split('@')[0]

  const getAttendeeInitials = (participant: { name: string; email: string }) => {
    const label = getAttendeeLabel(participant).trim()
    const parts = label.split(/\s+/).filter(Boolean)
    if (parts.length >= 2) return `${parts[0][0]}${parts[1][0]}`.toUpperCase()
    return label.slice(0, 2).toUpperCase()
  }

  const handleAttendeeSelect = (participant: { name: string; email: string }) => {
    const workspace = personWorkspaces[participant.email?.toLowerCase()]
    if (!workspace || !onLibraryWorkspaceOpen) return
    setShowAttendeePicker(false)
    onLibraryWorkspaceOpen(workspace)
  }

  const generatePrep = () => {
    if (!meeting || isPrepGenerating) return
    setIsPrepGenerating(true)
    setPrepContent('')

    const participantList = meeting.participants
      .map(p => p.name ? `${p.name} (${p.email})` : p.email)
      .join(', ')
    const startTime = meeting.start
      ? new Date(meeting.start * 1000).toLocaleString()
      : 'unknown time'
    const description = meeting.description
      ? `\nAgenda/Description: ${meeting.description}`
      : ''

    const prompt = `You are a meeting preparation assistant. Generate a concise, practical meeting prep for the following meeting.

Meeting: ${meeting.title || thread.subtitle}
Time: ${startTime}
Participants: ${participantList}${description}

Provide exactly three short sections using these markdown headers:

## Key Context
(2-3 bullets on the likely purpose, relationship, and what each person is likely to want)

## Topics to Cover
(2-3 bullets on specific agenda items or discussion points)

## Questions to Ask
(2-3 sharp, specific questions to raise in this meeting)

Be direct, specific, and concise. No filler text.`

    addToLLMQueue({
      prompt,
      semanticSearchQuery: `meeting preparation ${meeting.title || thread.subtitle}`,
      documents: [],
      messageStreamCallback: (chunk) => {
        setPrepContent(prev => prev + chunk)
      },
      messageFinishCallback: async (response) => {
        setPrepContent(response)
        setIsPrepGenerating(false)
        return undefined
      },
      errorCallback: () => {
        setIsPrepGenerating(false)
      },
    })
  }

  return (
    <div className={`notetaker-note ${isMeetingChatOpen ? 'notetaker-note--chat-open' : ''}`}>
      <div className="notetaker-note__content-row">
      <div className="notetaker-note__scroll-area">
      <div className="notetaker-note__container">
        <div className="notetaker-note__heading">
          <div className="notetaker-note__heading-layout">
            <div className="flex-1 min-w-0">
              {isEditingTitle ? (
                <input
                  ref={titleInputRef}
                  className="notetaker-note__title-input"
                  value={editableTitle}
                  onChange={e => setEditableTitle(e.target.value)}
                  onBlur={saveTitleEdit}
                  onKeyDown={e => {
                    if (e.key === 'Enter') { e.preventDefault(); saveTitleEdit() }
                    else if (e.key === 'Escape') { setEditableTitle(thread.subtitle || ''); setIsEditingTitle(false) }
                  }}
                  placeholder="Meeting title..."
                />
              ) : (
                <h1
                  className="notetaker-note__title notetaker-note__title--editable"
                  onClick={() => { setIsEditingTitle(true) }}
                  title="Click to edit title"
                  tabIndex={0}
                  onKeyDown={event => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); setIsEditingTitle(true) } }}
                >
                  {editableTitle || thread.subtitle}
                </h1>
              )}
              {/* Metadata row */}
              <div className="notetaker-note__meta">
                {recordingStatusBadge}
                {meetingDisplayDate && <span className="notetaker-note__meta-item">
                  <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                    <rect x="3" y="4" width="18" height="18" rx="2" ry="2" />
                    <line x1="16" y1="2" x2="16" y2="6" />
                    <line x1="8" y1="2" x2="8" y2="6" />
                    <line x1="3" y1="10" x2="21" y2="10" />
                  </svg>
                  {meetingDisplayDate}
                </span>}
                {hasStoredMeetingChat && (
                  <button
                    type="button"
                    className="notetaker-note__meta-item notetaker-note__meeting-chat-chip"
                    onClick={() => {
                      expandMeetingChat()
                      dispatchMeetingChatLifecycle({ type: 'open' })
                    }}
                  >
                    Meeting chat
                  </button>
                )}
                {meeting?.participants && meeting.participants.length > 0 && (
                  <div className="notetaker-note__attendees-wrap" ref={attendeePickerRef}>
                    <button
                      type="button"
                      className="notetaker-note__meta-item notetaker-note__attendees-chip"
                      onClick={() => setShowAttendeePicker(prev => !prev)}
                      title="View attendees"
                      aria-expanded={showAttendeePicker}
                    >
                      <span className="notetaker-note__attendee-stack" aria-hidden="true">
                        {meeting.participants.slice(0, 3).map((participant, index) => (
                          <span
                            key={`${participant.email}-${index}`}
                            className="notetaker-note__attendee-avatar"
                          >
                            {getAttendeeInitials(participant)}
                          </span>
                        ))}
                      </span>
                      <span className="notetaker-note__attendees-chip-text">
                        {meeting.participants.length} attendees
                      </span>
                      <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                        <polyline points="6 9 12 15 18 9" />
                      </svg>
                    </button>
                    {showAttendeePicker && (
                      <div className="notetaker-note__attendees-popover">
                        <div className="notetaker-note__attendees-popover-header">
                          <span>Attendees</span>
                          <span>{meeting.participants.length}</span>
                        </div>
                        <div className="notetaker-note__attendees-list">
                          {meeting.participants.map((participant, index) => {
                            const label = getAttendeeLabel(participant)
                            const workspace = meetingPeopleActions.known(participant.email)
                              ? undefined : personWorkspaces[participant.email?.toLowerCase()]
                            const savedByThisAccount = meetingPeopleActions.saved(participant.email)
                            const canAdd = meetingPeopleActions.eligible(participant.email)
                            return (
                              <div className="flex items-center" key={`${participant.email}-${index}`}>
                              <button
                                type="button"
                                className={`notetaker-note__attendee-row flex-1 min-w-0 ${workspace ? '' : 'notetaker-note__attendee-row--disabled'}`}
                                onClick={() => handleAttendeeSelect(participant)}
                                disabled={!workspace || !onLibraryWorkspaceOpen}
                                title={workspace ? `Open ${label}'s library record` : savedByThisAccount || canAdd ? undefined : 'No library entry yet'}
                              >
                                <span className="notetaker-note__attendee-row-avatar">
                                  {getAttendeeInitials(participant)}
                                </span>
                                <span className="notetaker-note__attendee-row-copy">
                                  <span className="notetaker-note__attendee-row-name">{label}</span>
                                  <span className="notetaker-note__attendee-row-email">{participant.email}</span>
                                </span>
                                <span className="notetaker-note__attendee-row-action">
                                  {workspace ? 'Open' : savedByThisAccount ? 'Saved' : canAdd ? '' : 'No entry'}
                                </span>
                              </button>
                              <MeetingPeopleAddButton email={participant.email} label={label} actions={meetingPeopleActions} />
                              </div>
                            )
                          })}
                        </div>
                      </div>
                    )}
                  </div>
                )}
                {wasRecorded && !meeting && sameDayMeetings.length > 0 && (
                  <div className="notetaker-note__link-event-wrap" ref={calendarPickerRef}>
                    <button
                      className="notetaker-note__link-event-btn"
                      onClick={() => setShowCalendarPicker(v => !v)}
                      title="Link to a calendar event"
                    >
                      <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                        <rect x="3" y="4" width="18" height="18" rx="2" ry="2" />
                        <line x1="16" y1="2" x2="16" y2="6" />
                        <line x1="8" y1="2" x2="8" y2="6" />
                        <line x1="3" y1="10" x2="21" y2="10" />
                      </svg>
                      Link to calendar event
                    </button>
                    {showCalendarPicker && (
                      <div className="notetaker-note__calendar-picker">
                        {sameDayMeetings.map(m => (
                          <button
                            key={m.event_id}
                            className="notetaker-note__calendar-picker-item"
                            onClick={() => {
                              if (feedItemId != null) {
                                feed.attachNotesToCalendarEvent(feedItemId, m)
                              }
                              setShowCalendarPicker(false)
                              setSuggestedCalendarEvent(null)
                            }}
                          >
                            <span className="notetaker-note__calendar-picker-time">
                              {dayjs(m.start * 1000).format('h:mm A')}
                            </span>
                            <span className="notetaker-note__calendar-picker-title">
                              {m.title}
                            </span>
                          </button>
                        ))}
                      </div>
                    )}
                  </div>
                )}
                <div className="notetaker-note__record-controls">
                  <CalendarMeetingLink meeting={meeting} recording={isMeetingRecording} />
                  {!wasRecorded && !isEndingMeetingState && (
                    <RecordControlPanel
                      onClickJoin={() => handleRecordClick(true)}
                        onClickRecord={() => handleRecordClick(false)}
                      onClickEnd={() => requestStopRecording('Manually')}
                      onClickPause={() => recordingHandlers.pauseRecording()}
                      onClickResume={() => handleRecordClick(false)}
                      isRecording={recordingHandlers.isRecording(thread.id)}
                        isStarting={recordingHandlers.startingRecordingThreadId === thread.id}
                      isDisabled={disableIsRecording || (recordingHandlers.isAnyRecording && !isMeetingRecording)}
                      isSynthesizing={isSynthesizing()}
                      isPaused={recordingHandlers.isPaused}
                    />
                  )}
                </div>
              </div>
            </div>
          </div>
        </div>

        {/* Recording notice */}
        {recordingHandlers.isRecording(thread.id) && (
          <MeetingChatNotice
            meetingPlatform={meeting?.meeting_platform}
            meetingUrl={meeting?.google_meet_url}
          />
        )}

        {/* Live recording welcome banner */}
        {recordingHandlers.isRecording(thread.id) && showLiveBanner && (
          <div className="notetaker-note__live-banner">
            <div className="notetaker-note__live-banner-title">Live meeting</div>
            <p className="notetaker-note__live-banner-line">
              <span className="notetaker-note__live-banner-waveform" aria-hidden="true">
                <span style={{animationDelay: '0ms'}} />
                <span style={{animationDelay: '150ms'}} />
                <span style={{animationDelay: '300ms'}} />
                <span style={{animationDelay: '450ms'}} />
              </span>
              Knapsack is <span className="notetaker-note__live-banner-em">transcribing</span> your meeting.
            </p>
            <p className="notetaker-note__live-banner-line">
              Write notes as you normally would. When the meeting ends, Knapsack will{' '}
              <span className="notetaker-note__live-banner-em">
                <svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor" style={{display:'inline',verticalAlign:'middle',marginRight:2}}>
                  <path d="M12 2L15.09 8.26L22 9.27L17 14.14L18.18 21.02L12 17.77L5.82 21.02L7 14.14L2 9.27L8.91 8.26L12 2Z"/>
                </svg>
                enhance your notes
              </span>.
            </p>
            <button
              className="notetaker-note__live-banner-ok"
              onClick={() => setShowLiveBanner(false)}
            >
              Okay
            </button>
          </div>
        )}

        {/* Attach-to-calendar-event prompt */}
        {suggestedCalendarEvent && (
          <div className="notetaker-note__attach-banner">
            <span className="notetaker-note__attach-banner-text">
              Attach these notes to <strong>&ldquo;{suggestedCalendarEvent.title}&rdquo;</strong>?
            </span>
            <button
              className="notetaker-note__attach-banner-yes"
              onClick={() => {
                if (feedItemId != null) {
                  feed.attachNotesToCalendarEvent(feedItemId, suggestedCalendarEvent)
                }
                setSuggestedCalendarEvent(null)
              }}
            >
              Yes, attach
            </button>
            <button
              className="notetaker-note__attach-banner-no"
              onClick={() => setSuggestedCalendarEvent(null)}
            >
              No
            </button>
          </div>
        )}

        {notesReadError && <div role="alert" className="notetaker-note__retry"><span>{notesReadError}</span><button type="button" onClick={() => void fetchNotes()}>Retry loading notes</button></div>}
        {!isMeetingRecording && (wasRecorded || transcriptAvailable) && (
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
            {!notesReadError && missingSavedMeetingNotes && (
              <button type="button" className="notetaker-note__retry-button"
                disabled={notesSynthesisActive || !!finalizedReceipt || retryingNotesThread === thread.id}
                onClick={() => void retryNormalNotes()}>
                {retryingNotesThread === thread.id ? 'Retrying…' : 'Retry notes'}
              </button>
            )}
            <RecoveredCopy key={`${thread.id}:${userEmail}`} threadId={thread.id} accountEmail={userEmail || ''}
              missingSavedNotes={!notesReadError && missingSavedMeetingNotes} manualDraft={notesMarkdown}
              disabled={notesSynthesisActive || !!finalizedReceipt || retryingNotesThread === thread.id} queue={addToLLMQueue} />
          </div>
        )}
        {notesHandoffError?.threadId === thread.id
          ? <p role="status" className="text-xs">{notesHandoffError.text}</p>
          : missingSavedMeetingNotes && synthesisError && errorThreadId === thread.id &&
            <p role="status" className="text-xs">Notes didn’t save. Your transcript is still available.</p>}
        <SavedAudioRecovery pendingAudio={pendingAudio} transcriptionError={transcriptionError} setTranscriptionError={setTranscriptionError} reconnecting={reconnecting} reconnectTranscription={reconnectTranscription} />
        {permissionError && !recordingHandlers.isRecording(thread.id) && (
          <div className="notetaker-note__permission-error">
            <div className="notetaker-note__permission-error-icon">
              <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <circle cx="12" cy="12" r="10" />
                <line x1="12" y1="8" x2="12" y2="12" />
                <line x1="12" y1="16" x2="12.01" y2="16" />
              </svg>
            </div>
            <div className="notetaker-note__permission-error-content">
              <strong>Microphone access required</strong>
              <p>{permissionError}</p>
              <div className="notetaker-note__permission-error-steps">
                <p><strong>To fix:</strong></p>
                <ol>
                  <li>Open <strong>System Settings</strong> &rarr; <strong>Privacy &amp; Security</strong> &rarr; <strong>Microphone</strong></li>
                  <li>Toggle <strong>Knapsack</strong> on (or off then on if already enabled)</li>
                  <li>Restart Knapsack and try recording again</li>
                </ol>
              </div>
            </div>
            <button
              className="notetaker-note__permission-error-dismiss"
              onClick={() => setPermissionError(null)}
              title="Dismiss"
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <line x1="18" y1="6" x2="6" y2="18" />
                <line x1="6" y1="6" x2="18" y2="18" />
              </svg>
            </button>
          </div>
        )}

        {/* Tab bar for template, transcript, tasks - hidden during active recording for clean view */}
        {!recordingHandlers.isRecording(thread.id) && !isEndingMeetingState && (
          <MeetingNotesTabBar
            thread={thread}
            feedItemId={feedItemId}
            feed={feed}
            templateLabel={templatePrompt.title}
            spellingReview={!isEditing && <NameSpellingReview compact key={`${thread.id}:${userEmail || ''}`} editor={null} text={notesMarkdown} accountEmail={userEmail || ''} onPreview={() => { expandMeetingChat(); dispatchMeetingChatLifecycle({ type: 'open' }); void notesEdit.prepareSpellings(readCorrections(activeSpellingUser)) }} />}
            transcriptAvailable={transcriptAvailable}
            hasActionItems={hasActionItems()}
            onOpenTemplatesClick={handleOpenTemplates}
            onViewTranscriptClick={() => handleOpenTranscript(
              thread.id,
              meeting?.participants?.map(p => p.name || p.email).filter(Boolean),
              oneToOneParticipantName(meeting?.participants, userEmailSet),
            )}
            onTasksButtonClick={handleTasksButtonClick}
            onInsightsClick={handleOpenInsights ? () => handleOpenInsights(thread.id) : undefined}
            onCopyClick={async () => {
              try { await copyMeetingNotesForSlack(notesMarkdown, meeting?.title || thread.subtitle, { start: meeting?.start || timestamp.getTime()/1000, end: meeting?.end, participants: meeting?.participants }); setSaveState('Copied for Slack') }
              catch (error) { setSaveState('Could not copy. Try again.'); throw error }
            }}
            canChangeTemplate={true}
            isEditing={isEditing}
            onEditClick={onEditClick}
          />
        )}

        {eligibleSlackWarmup && (
          <div className="flex flex-wrap items-center gap-2 text-xs py-2" aria-label="Slack destination">
            {inlineSlackSuggestion && <span>Suggested: {inlineSlackSuggestion.workspace.name} › #{inlineSlackSuggestion.channel.name}</span>}
            <button type="button" className="underline" onClick={() => setSlackShareOpen(true)}>
              {inlineSlackSuggestion ? 'Change' : 'Choose Slack destination'}
            </button>
          </div>
        )}
        {wasRecorded && transcriptAvailable && !recordingHandlers.isRecording(thread.id) &&
          !isEndingMeetingState && !isInitialLoading && !isEditing && !notesSynthesisActive && notesMarkdown.trim() && (
          <div className="flex flex-wrap items-center gap-2 text-xs py-1" aria-label="Notes template status">
            <span>{confirmedTemplate ? `Saved with ${confirmedTemplate.title}` : 'Current notes are not linked to a verified template.'}</span>
            {confirmedTemplateKey !== templatePrompt.key && (
              <button type="button" className="underline"
                title="Replace current notes only after new notes save successfully"
                onClick={() => void regenerateWithSelectedTemplate()}>
                Regenerate with {templatePrompt.title}
              </button>
            )}
          </div>
        )}
        {saveState && <p className="meeting-notes-save-status" role="status">{saveState}</p>}
        {slackShareOpen && <SlackNotesShare key={JSON.stringify([thread.id, userEmail, meeting?.calendar_account_email])} threadId={thread.id} userEmail={userEmail} calendarAccountEmail={meeting?.calendar_account_email} warmSuggestion={inlineSlackSuggestion} reusePreflight={eligibleSlackWarmup} notes={async()=>({markdown:notesMarkdown,title:meeting?.title||thread.subtitle,metadata:{start:meeting?.start||timestamp.getTime()/1000,end:meeting?.end,participants:meeting?.participants}})} onClose={()=>setSlackShareOpen(false)}/>}

        {/* Meeting brief drawer — auto-generated on open and kept available while recording */}
        {meeting && !wasRecorded && !briefPrepDismissed && (briefPrepContent || isBriefPrepGenerating || briefError) && (
          <div className={`notetaker-note__brief-drawer ${briefPrepExpanded ? 'notetaker-note__brief-drawer--expanded' : 'notetaker-note__brief-drawer--collapsed'}`}>
            <div className="notetaker-note__brief-drawer-header">
              <button
                className="notetaker-note__brief-drawer-toggle"
                onClick={() => setBriefPrepExpanded(prev => !prev)}
                title={briefPrepExpanded ? 'Collapse brief' : 'Expand brief'}
              >
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                  <polyline points={briefPrepExpanded ? '18 15 12 9 6 15' : '6 9 12 15 18 9'} />
                </svg>
              </button>
              <div className="notetaker-note__brief-drawer-title-wrap">
                <span className="notetaker-note__brief-drawer-label">
                  <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor">
                    <path d="M12 2L15.09 8.26L22 9.27L17 14.14L18.18 21.02L12 17.77L5.82 21.02L7 14.14L2 9.27L8.91 8.26L12 2Z"/>
                  </svg>
                  Your brief
                </span>
                <span className="notetaker-note__brief-drawer-subtitle">
                  {attendeeNames.length > 0
                    ? `${attendeeNames.slice(0, 2).join(', ')}${attendeeNames.length > 2 ? ` +${attendeeNames.length - 2}` : ''}`
                    : 'Prepared from meeting context'}
                </span>
              </div>
              <div className="notetaker-note__brief-drawer-actions">
                <button type="button" className="notetaker-note__brief-drawer-refresh" disabled={isBriefPrepGenerating} onClick={() => {
                  refreshBriefRef.current = true
                  setBriefPrepContent('');setBriefSavedAt(null);setBriefRefresh(value=>value+1)
                }}>Refresh brief</button>
                <button
                  className="notetaker-note__brief-drawer-miss"
                  onClick={async () => {
                    await refreshMeetingTranscriptContext()
                    setMeetingChatInitialInput('')
                    setMeetingChatSubmitRequest({ id: Date.now(), text: 'What did I miss?' })
                    setMeetingChatInputNonce(value => value + 1)
                    expandMeetingChat()
                    dispatchMeetingChatLifecycle({ type: 'open' })
                    setBriefPrepExpanded(true)
                  }}
                >
                  What did I miss?
                </button>
                <button
                  className="notetaker-note__brief-drawer-dismiss"
                  onClick={() => setBriefPrepDismissed(true)}
                  title="Dismiss"
                >
                  <svg width="12" height="12" viewBox="0 0 14 14" fill="none">
                    <path d="M1 1L13 13M1 13L13 1" stroke="currentColor" strokeWidth="2" strokeLinecap="round"/>
                  </svg>
                </button>
              </div>
            </div>
            {briefPrepExpanded && (
              <div className="notetaker-note__brief-drawer-body">
                {briefSavedAt && <p className="text-xs text-zinc-500">Prepared {new Date(briefSavedAt).toLocaleString()}. Refresh for the latest context.</p>}
                {briefError && <p role="alert">{briefError}</p>}
                <div className="notetaker-note__brief-drawer-sources">
                  {briefPrepSources.map(source => (
                    <span key={source} className="notetaker-note__brief-source-chip">{source}</span>
                  ))}
                </div>
                {isBriefPrepGenerating && !briefPrepContent ? (
                  <p className="notetaker-note__brief-prep-card-loading">Preparing your meeting brief...</p>
                ) : (
                  <div className="notetaker-note__brief-prep-card-text">
                    <MarkdownDisplay markdown={briefPrepContent} onChange={() => {}} />
                    {briefCitations.length > 0 && (
                      <div className="mt-2 flex flex-wrap gap-x-3 gap-y-1 text-xs" aria-label="Public sources">
                        {briefCitations.map((source, index) => (
                          <button key={source.url} type="button" className="underline" title={source.title}
                            onClick={() => void shellOpen(source.url).catch(() => undefined)}>
                            S{index + 1} · {new URL(source.url).hostname}
                          </button>
                        ))}
                      </div>
                    )}
                  </div>
                )}
                {!hasEmailContext && !emailContextBannerDismissed && onConnectEmail && (
                  <div className="notetaker-note__brief-email-banner">
                    <div className="notetaker-note__brief-email-copy">
                      <strong>Missing email context?</strong>
                      <span>Connect mail to include recent threads with attendees.</span>
                    </div>
                    <button className="notetaker-note__brief-email-connect" onClick={onConnectEmail}>
                      Connect
                    </button>
                    <button
                      className="notetaker-note__brief-email-dismiss"
                      onClick={() => setEmailContextBannerDismissed(true)}
                      title="Dismiss"
                    >
                      ×
                    </button>
                  </div>
                )}
              </div>
            )}
          </div>
        )}


        {/* Inline insights — collected from heartbeat during recording, dismissable */}
        {inlineInsights.length > 0 && (
          <div className="notetaker-note__insights-inline">
            {inlineInsights.map(insight => (
              <div key={insight.id} className="notetaker-note__insight-card">
                <div className="notetaker-note__insight-card-header">
                  <span className="notetaker-note__insight-card-badge">{insight.mins} min</span>
                  <button
                    className="notetaker-note__insight-card-dismiss"
                    onClick={() => setInlineInsights(prev => prev.filter(i => i.id !== insight.id))}
                    title="Dismiss"
                  >
                    <svg width="11" height="11" viewBox="0 0 14 14" fill="none">
                      <path d="M1 1L13 13M1 13L13 1" stroke="currentColor" strokeWidth="2" strokeLinecap="round"/>
                    </svg>
                  </button>
                </div>
                <p className="notetaker-note__insight-card-text">{insight.text}</p>
              </div>
            ))}
          </div>
        )}

        {synthesisError && errorThreadId === thread.id && !isSynthesizing() && !missingSavedMeetingNotes && (
          <NotesGenerationRetry error={synthesisError} onRetry={previewRetryNotes} />
        )}

        {currentRetryPreview && <section className="notetaker-note__retry" aria-label="Generated notes preview">
          <div className="notetaker-note__retry-message"><strong>Generated notes preview</strong><span>Nothing was saved. Review and copy any useful text into your notes yourself.</span><pre className="whitespace-pre-wrap break-words">{currentRetryPreview.markdown}</pre></div>
          <button type="button" className="notetaker-note__retry-button" onClick={dismissRetryPreview}>Dismiss preview</button>
        </section>}

        {/* Stream synthesized notes into the page as they arrive. */}
        {showNotesProcessing ? (
          <section className="notetaker-note__processing" aria-busy="true" aria-live="polite">
            <div className="notetaker-note__processing-header">
              <span className="notetaker-note__processing-spinner" aria-hidden="true" />
              <div>
                <strong>{endingMeetingStatusText}</strong>
                <span>{streamingMarkdown ? 'Your notes are appearing as they are organized.' : 'The first lines will appear here shortly.'}</span>
              </div>
            </div>
            <div className="notetaker-note__processing-track" aria-hidden="true">
              <span />
            </div>
            {streamingMarkdown ? (
              <div className="notetaker-note__processing-document">
                <MarkdownDisplay
                  markdown={streamingMarkdown}
                  className="notetaker-note__document notetaker-note__document--display"
                  onChange={() => {}}
                />
                <span className="notetaker-note__processing-cursor" aria-hidden="true" />
              </div>
            ) : (
              <div className="notetaker-note__processing-placeholder" aria-hidden="true">
                <span />
                <span />
                <span />
                <span />
              </div>
            )}
          </section>
        ) : isEditing ? (
          <div className={`notetaker-note__editor ${recordingHandlers.isRecording(thread.id) ? 'notetaker-note__editor--recording' : ''}`}>
            {!recordingHandlers.isRecording(thread.id) && (
              <div className="meeting-notes-formatting border-0 border-b-[1px] outline-none mx-3 py-1">
                <div className="flex flex-wrap items-center gap-1 rounded-md px-2">
                  <div className="flex gap-1 font-RobotoMono">
                    <MenuButton
                      onClick={() => editor.chain().focus().toggleBold().run()}
                      isActive={editor.isActive('bold')}
                      title="Bold (Cmd + B)"
                    >
                      <span className="font-bold">B</span>
                    </MenuButton>
                    <MenuButton
                      onClick={() => editor.chain().focus().toggleItalic().run()}
                      isActive={editor.isActive('italic')}
                      title="Italic (Cmd + I)"
                    >
                      <span className="italic">I</span>
                    </MenuButton>
                    <div className="w-px h-6 bg-gray-200 mt-2 mx-2" />

                    <div className="flex gap-1">
                      <MenuButton
                        onClick={() => editor.chain().focus().toggleHeading({ level: 1 }).run()}
                        isActive={editor.isActive('heading', { level: 1 })}
                        title="Heading 1"
                      >
                        H1
                      </MenuButton>

                      <MenuButton
                        onClick={() => editor.chain().focus().toggleHeading({ level: 2 }).run()}
                        isActive={editor.isActive('heading', { level: 2 })}
                        title="Heading 2"
                      >
                        H2
                      </MenuButton>

                      <MenuButton
                        onClick={() => editor.chain().focus().toggleBulletList().run()}
                        isActive={editor.isActive('bulletList')}
                        title="Bullet List"
                      >
                        • List
                      </MenuButton>

                      <MenuButton
                        onClick={() => editor.chain().focus().toggleOrderedList().run()}
                        isActive={editor.isActive('orderedList')}
                        title="Numbered List"
                      >
                        1. List
                      </MenuButton>
                    </div>

                    <div className="w-px h-6 bg-gray-200 mt-2 mx-1" />

                    <div className="flex gap-1">
                      <MenuButton
                        onClick={() => editor.chain().focus().setHorizontalRule().run()}
                        isActive={editor.isActive('orderedList')}
                        title="Horizontal Rule (---)"
                      >
                        <span>―</span>
                      </MenuButton>
                    </div>
                  </div>
                  <NameSpellingReview compact key={`${thread.id}:${userEmail || ''}`} editor={editor} text={notesMarkdown} accountEmail={userEmail || ''} onPreview={() => { expandMeetingChat(); dispatchMeetingChatLifecycle({ type: 'open' }); void notesEdit.prepareSpellings(readCorrections(activeSpellingUser)) }} />
                </div>
              </div>
            )}
            <div className="notetaker-note__document notetaker-note__document--editing text-left text-wrap min-h-[320px]">
              <EditorContent editor={editor} />
            </div>
          </div>
        ) : (
          <div>
          <InlineSpellingNotes
            key={`${thread.id}:${userEmail || ''}`}
            accountEmail={userEmail || ''}
            accountUuid={activeSpellingUser}
            names={meeting?.participants?.map(person => person.name || '').filter(Boolean) || []}
            enabled={!!wasRecorded && !recordingHandlers.isRecording(thread.id) && !isSynthesizing()}
            saving={notesEdit.inlineBusy}
            canUndo={notesEdit.inlineUndo}
            undoError={notesEdit.inlineError}
            onUndo={notesEdit.undoInline}
            onApply={notesEdit.applyInline}
            markdown={notesMarkdown}
            className="notetaker-note__document notetaker-note__document--display"
            isTaskActionable={isMyActionItem}
            taskActionHref={actionItemHref}
            onTaskAction={openActionItemInMeetingChat}
            onChange={(updatedMarkdown) => {
              notesHydrationRevision.current++; setNotesMarkdown(updatedMarkdown)
              saveNotes(thread.id, updatedMarkdown)
            }}
          />
          </div>
        )}

        <MeetingSnapshots key={`${thread.id}:${userEmail || ''}:${getProfileRevision()}`}
          threadId={thread.id} profileEmail={userEmail || ''} active={isMeetingRecording} />

        {/* Meeting prep: shown when notes are empty and not recording */}
        {!notesMarkdown.trim() &&
          !recordingHandlers.isRecording(thread.id) &&
          !isSynthesizing() &&
          meeting && (
            <div className="notetaker-note__prep">
              <div className="notetaker-note__prep-header-row">
                <span className="notetaker-note__prep-header">Meeting Prep</span>
                {!prepContent && (
                  <button
                    className="notetaker-note__prep-generate"
                    onClick={generatePrep}
                    disabled={isPrepGenerating}
                  >
                    {isPrepGenerating ? (
                      <>
                        <span className="notetaker-note__prep-spinner" />
                        Generating...
                      </>
                    ) : 'Generate'}
                  </button>
                )}
              </div>

              {/* Static metadata rows */}
              {getEventUrl(meeting) && (
                <div className="notetaker-note__prep-row">
                  <span className="notetaker-note__prep-label">Video</span>
                  <a
                    href={getEventUrl(meeting)}
                    className="notetaker-note__prep-link"
                    target="_blank"
                    rel="noreferrer"
                  >
                    {meeting.meeting_platform === 'zoom'
                      ? 'Zoom'
                      : meeting.meeting_platform === 'teams'
                        ? 'Microsoft Teams'
                        : 'Google Meet'}
                  </a>
                </div>
              )}
              {!getEventUrl(meeting) && meeting.location && (
                <div className="notetaker-note__prep-row">
                  <span className="notetaker-note__prep-label">Location</span>
                  <span className="notetaker-note__prep-value">{meeting.location}</span>
                </div>
              )}
              {meeting.participants && meeting.participants.length > 0 && (
                <div className="notetaker-note__prep-row">
                  <span className="notetaker-note__prep-label">Attendees</span>
                  <div className="notetaker-note__prep-chips">
                    {meeting.participants.map((p, i) => {
                      const ws = personWorkspaces[p.email?.toLowerCase()]
                      const label = p.name || p.email.split('@')[0]
                      if (ws && onLibraryWorkspaceOpen) {
                        return (
                          <button
                            key={i}
                            className="notetaker-note__prep-chip notetaker-note__prep-chip--linked"
                            onClick={() => onLibraryWorkspaceOpen(ws)}
                            title={`Open ${label}'s library record`}
                          >
                            {label}
                          </button>
                        )
                      }
                      return (
                        <span key={i} className="notetaker-note__prep-chip">
                          {label}
                        </span>
                      )
                    })}
                  </div>
                </div>
              )}

              {/* AI-generated prep content */}
              {prepContent && (
                <div className="notetaker-note__prep-ai">
                  <MarkdownDisplay
                    markdown={prepContent}
                    onChange={() => {}}
                  />
                </div>
              )}
            </div>
          )}

      </div>
      </div>

      </div>

      {isMeetingChatMounted && (
        <MeetingChatPanel
          height={meetingChatHeight}
          minimized={meetingChatLifecycle.minimized}
          resizing={isMeetingChatResizing}
          onMinimize={() => dispatchMeetingChatLifecycle({ type: 'minimize' })}
          onResizePointerDown={handleMeetingChatResizeStart}
          onResizePointerMove={handleMeetingChatResizeMove}
          onResizePointerUp={handleMeetingChatResizeEnd}
          onResizeClick={handleMeetingChatResizeClick}
          onResizeKeyDown={handleMeetingChatResizeKeyDown}
          onBusyChange={busy => dispatchMeetingChatLifecycle({ type: 'set-busy', busy })}
          review={notesEdit.review}
          chatProps={{
            onNotesEditRequest: notesEdit.request,
            userName,
            userEmail,
            compact: true,
            title: 'Scout · Meeting chat',
            agentName: 'Scout',
            contextPrefix: meetingChatContext,
            initialInput: meetingChatInitialInput,
            initialInputKey: meetingChatInputNonce,
            submitRequest: meetingChatSubmitRequest,
            onSubmitRequestAccepted: () => setMeetingChatSubmitRequest(undefined),
            chatId: `meeting:${thread.id}`,
            sessionId: `meeting:${thread.id}`,
          }}
        />
      )}

      {/* Notetaker bottom bar */}
      {(true) && (
      <div
        className={`notetaker-note__bottom-bar ${!recordingHandlers.isRecording(thread.id) ? 'notetaker-note__bottom-bar--chat-launcher' : ''}`}
      >
        {recordingHandlers.isRecording(thread.id) ? (
          <>
            {!isMeetingChatOpen && (
              <button
                type="button"
                className="notetaker-note__bottom-chat"
                onClick={openMeetingChat}
                aria-label={meetingChatLauncherLabel(meetingChatLifecycle)}
              >
                {isMeetingChatMounted && <span className={`notetaker-note__bottom-chat-status ${meetingChatLifecycle.busy ? 'notetaker-note__bottom-chat-status--busy' : ''}`} aria-hidden="true" />}
                <span className="notetaker-note__bottom-chat-label">{meetingChatLauncherLabel(meetingChatLifecycle)}</span>
              </button>
            )}
            <button
              className="notetaker-note__bottom-stop"
              onClick={() => requestStopRecording('Manually')}
              aria-label="Stop recording"
            >
              Stop recording
            </button>
          </>
        ) : (
          <>
            {!isMeetingChatOpen && <button className="notetaker-note__bottom-audio" title="Audio waveform">
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <line x1="4" y1="8" x2="4" y2="16" />
                <line x1="8" y1="5" x2="8" y2="19" />
                <line x1="12" y1="2" x2="12" y2="22" />
                <line x1="16" y1="5" x2="16" y2="19" />
                <line x1="20" y1="8" x2="20" y2="16" />
              </svg>
              </button>}
            {!isMeetingChatOpen && <button
              type="button"
              className="notetaker-note__bottom-chat"
              onClick={openMeetingChat}
              aria-label={meetingChatLauncherLabel(meetingChatLifecycle)}
            >
              {isMeetingChatMounted && <span className={`notetaker-note__bottom-chat-status ${meetingChatLifecycle.busy ? 'notetaker-note__bottom-chat-status--busy' : ''}`} aria-hidden="true" />}
              <span className="notetaker-note__bottom-chat-label">
                {isMeetingChatMounted ? meetingChatLauncherLabel(meetingChatLifecycle) : hasStoredMeetingChat ? 'Continue meeting chat' : 'Ask about this meeting'}
              </span>
            </button>}
            {onEmailClick && (wasRecorded || notesMarkdown.trim()) && (
              <button
                className="notetaker-note__bottom-action"
                onClick={() => onEmailClick?.(notesMarkdown, meeting)}
              >
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round">
                  <path d="M4 4v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8.342a2 2 0 0 0-.602-1.43l-4.44-4.342A2 2 0 0 0 13.56 2H6a2 2 0 0 0-2 2z" />
                  <path d="M9 13h6" />
                  <path d="M9 17h3" />
                  <path d="M14 2v4a2 2 0 0 0 2 2h4" />
                </svg>
                Write follow up email
              </button>
            )}
          </>
        )}
      </div>
      )}
    </div>
  )
}

const extractTranscriptBodyForContext = (raw: string) => {
  const parts = raw.split(/\n{3,}/).map(part => part.trim()).filter(Boolean)
  return parts.length > 1 ? parts.slice(1).join('\n\n') : raw.trim()
}

export default MeetingNotesMode
