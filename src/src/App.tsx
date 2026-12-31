import { confirmRecordingAttempt } from 'src/utils/recordingAttempt'
import { canAutomaticallyRecord } from './utils/autoRecordPreference'
import { openCalendarMeetingLink } from 'src/utils/calendarMeetingLink'
import { enqueueCompletion, nextCompletion, waitForAbort } from './utils/notesGeneration'
import { getProfileRevision } from './utils/profileScope'
import { readCompletionStream } from 'src/utils/completionStream'
import { createDiagnostic, diagnosticNow, emitDiagnostic, type Diagnostic, type DiagnosticKind } from 'src/utils/diagnostics'
import { useFollowThrough } from 'src/hooks/useFollowThrough'
import { notificationAcceptance } from 'src/utils/notificationReply'
import { ReactElement, useCallback, useEffect, useMemo, useRef, useState } from 'react'

import { Navigate, Route, Routes } from 'react-router-dom'

import './main.css'

import { Alert, Button as MUIButton, Snackbar } from '@mui/material'
import dayjs from 'dayjs'
import {
  Connection,
  ConnectionKeys,
  ConnectionStates,
  calendarConnectionKey,
  deleteConnection as deleteConnectionApi,
  gmailConnectionKey,
  getCompleteGoogleSignIn,
  getGoogleConnectionKeysFromScopes,
  getGoogleProfile,
  getMicrosoftProfile,
  updateLastSeen,
} from 'src/api/connections'
import { IAuth, Profile, useAuth } from 'src/hooks/auth/useAuth'
//import { RecordingProvider } from 'src/components/organisms/MeetingNotesMode/RecordingContext'

import { useFeed } from 'src/hooks/feed/useFeed'
import { useLLMBar } from 'src/hooks/feed/useLLMBar'
import { getHasOnboarded, Onboarding } from 'src/pages/onboarding'
import { KN_API_STOP_LLM_EXECUTION, KN_CHAT_MESSAGE_MAX_STREAM_READS } from 'src/utils/constants'
import { logError } from 'src/utils/errorHandling'
import {
  claimActivationAttribution,
  initOnboardingIntent,
  markActivationTracked,
  releaseActivationClaim,
} from 'src/utils/onboardingIntent'

import Home from './components/templates/Home/Home'
import {
  RecordingContextProps,
  useRecording,
} from 'src/components/organisms/MeetingNotesMode/RecordingContext'

import { Event, listen } from '@tauri-apps/api/event'
import { invoke } from '@tauri-apps/api/tauri'
import { UpdateBanner } from './components/molecules/UpdateBanner'

import { KNChatMessage } from './api/threads'
import { Automation, AutomationRun, Cadence } from './automations/automation'
import BaseStep from './automations/steps/Base'
import { useAutomations } from './hooks/automation/useAutomations'
import { useBackgroundNotifications } from './hooks/notifications/useBackgroundNotifications'
import { useConnections } from './hooks/connections/useConnections'
import { uploadAllData } from './utils/batchData'
import DataFetcher from './utils/data_fetch'
import { BaseException } from './utils/exceptions/base'
import KNAnalytics from './utils/KNAnalytics'
import { KNLocalStorage, RECONNECT_DISMISSED_AT } from './utils/KNLocalStorage'
import {
  getKeepAwakeConfirmationAcknowledged,
  getKeepAwakeOnLidCloseEnabled,
  isSharingEnabled,
  setKeepAwakeOnLidCloseEnabled,
} from './utils/settings'
import {
  consumePendingAddAccountFlow,
  parsePendingAddAccountState,
} from './utils/permissions/google'
import { hasGoogleCalendar } from 'src/api/connections'
import { FeedItem } from 'src/api/feed_items'
import { isRecordingStatus } from 'src/api/recording'
import {
  findMeetingCaptureCandidate,
  meetingCaptureKey,
} from 'src/utils/meetingCapture'
import { sendNotification } from 'src/utils/permissions/notification'

// The isolated live-QA app may read connected calendars, but must not schedule
// production automations or proactively send work from its cloned database.
const LOCAL_QA_SAFE = import.meta.env.VITE_KNAPSACK_LOCAL_QA_SAFE === '1'

export type CreateAutomationProps = {
  uuid?: string
  name: string
  description: string
  steps: BaseStep[]
  runs?: AutomationRun[]
  cadences: Cadence[]
  isActive?: boolean
}

export interface IGoogleDriveItem {
  name: string
  mimeType: string
  id: string
}

type FrontmostAppInfo = {
  name?: string
  bundleId?: string | null
  windowTitle?: string | null
}

const EXCLUDED_MIC_PROMPT_APPS = [
  'wispr',
  'superwhisper',
  'super whisper',
  'voice control',
  'dictation',
  'chatgpt',
  'claude',
]

const MEETING_MIC_PROMPT_APPS = [
  'zoom',
  'microsoft teams',
  'teams',
  'google meet',
  'meet.google.com',
  'slack',
  'webex',
  'facetime',
  'around',
  'whereby',
  'gotomeeting',
]

function micAppHaystack(appInfo: FrontmostAppInfo | null): string {
  if (!appInfo) return ''
  const haystack = [
    appInfo.name,
    appInfo.bundleId,
    appInfo.windowTitle,
  ]
    .filter(Boolean)
    .join(' ')
    .toLowerCase()

  return haystack
}

function isRecognizedMeetingApp(appInfo: FrontmostAppInfo | null): boolean {
  const haystack = micAppHaystack(appInfo)
  return Boolean(haystack && MEETING_MIC_PROMPT_APPS.some(app => haystack.includes(app)))
}

function shouldShowMicPromptForApp(appInfo: FrontmostAppInfo | null): boolean {
  if (!appInfo) return true

  const haystack = micAppHaystack(appInfo)

  if (!haystack) return true
  if (EXCLUDED_MIC_PROMPT_APPS.some(app => haystack.includes(app))) return false
  return MEETING_MIC_PROMPT_APPS.some(app => haystack.includes(app))
}

export interface IGoogleDriveData {
  docs: IGoogleDriveItem[]
  action: string
}

export interface HomeProps {
  auth: IAuth
  feed: any
  automations: any
  connections: any
  toastrState: ToastrState
  votes: Record<number, number>
  googleAuthControls: {
    showGoogleAuthPopup: boolean
    setShowGoogleAuthPopup: (show: boolean) => void
    requiredGoogleConnectionKeys: ConnectionKeys[]
    setRequiredGoogleConnectionKeys: (keys: ConnectionKeys[]) => void
  }
  handleAutomationPreview: (
    automation: Automation,
    onAutomationFinishCallback: (message: string, documentIds?: number[]) => void,
  ) => Promise<void>
  handleOpenToastr: (
    message: ReactElement,
    alertType: ToastrState['alertType'],
    autoHideDuration?: number,
    icon?: boolean,
    style?: Record<string, string>,
    actionText?: string,
    actionHandler?: () => void,
  ) => void
  fetchConnections: (email: string) => Promise<any>
  deleteConnection: (id: number) => Promise<void>
  handleError: (error: Error | string) => void
  llmBar: any
  //handleAutomationPreview: (automation: any) => void; // or proper type
  addToLLMQueue: (item: LLMParams) => void
  updateAutomation: (
    automationId: number,
    createAutomationProps: CreateAutomationProps,
  ) => Promise<boolean>
  setVotes: React.Dispatch<React.SetStateAction<Record<number, number>>>
  recordingHandlers: RecordingContextProps
  isSignInDialogOpened: boolean
  setIsSignInDialogOpened: (show: boolean) => void
  reconnectKeys: ConnectionKeys[]
  isAnyRecording: boolean
  refreshEmailAutopilot: () => Promise<void>
}

export type LLMParams = {
  diagnostic?: Diagnostic
  requestKind?: 'notes' | 'brief' | 'completion'
  diagnosticKind?: DiagnosticKind
  signal?: AbortSignal
  prompt: string
  semanticSearchQuery?: string
  documents: number[]
  additionalDocuments?: { title: string; content: string }[]
  onCompletionStart?: () => void
  messageStreamCallback?: (message: string) => void
  messageFinishCallback?: (message: string) => void
  errorCallback?: (error: Error) => void
  threadId?: number
}

type LLMQueueProps = {
  isProcessing: boolean
  items: LLMParams[]
}

export type ToastrState = {
  message?: React.ReactElement
  autoHideDuration?: number
  alertType?: 'success' | 'info' | 'warning' | 'error'
  icon?: boolean
  style?: Record<string, string>
  actionText?: string
  actionHandler?: () => void
}

export class WebSearchDocument {
  id: number
  title: string
  url: string
  text: string

  constructor(id: number, title: string, url: string, text: string = '') {
    this.id = id
    this.title = title
    this.url = url
    this.text = text
  }
}

export class WebSearchResponse {
  success: boolean
  stage: any
  num_tokens_used: number
  websearch_docs: WebSearchDocument[]
  answer: string
  error_message: string

  constructor(
    success: boolean,
    stage: any,
    num_tokens_used: number,
    websearch_docs: WebSearchDocument[],
    answer: string,
    error_message: string = '',
  ) {
    this.success = success
    this.stage = stage
    this.num_tokens_used = num_tokens_used
    this.websearch_docs = websearch_docs
    this.answer = answer
    this.error_message = error_message
  }
}

const JSON_STREAM_SEPARATOR = '[/PERPLEXED-SEPARATOR]'

export const serializeWebSearchToLLMAdditionalDocuments = (
  webSearchResponse?: WebSearchResponse,
) => {
  return (
    webSearchResponse?.websearch_docs.map(doc => ({ title: doc.title, content: doc.text })) ?? []
  )
}

export const serializeItemToLLMAdditionalDocument = async (semanticSearchResponse?: any[]) => {
  return semanticSearchResponse?.map(item => JSON.stringify(item))
}

const dataFetcher = new DataFetcher()

function App() {
  const [uuid, setUuid] = useState<string>('')
  const auth: IAuth = useAuth()

  const [toastrState, setToastrState] = useState<ToastrState>({})
  useFollowThrough(!LOCAL_QA_SAFE, count => setToastrState({
    message: <span>{count} commitment follow-up{count === 1 ? '' : 's'} ready for review. Open GBrain → Loops to see the evidence and next action.</span>,
    alertType: 'info', autoHideDuration: 12000,
  }))
  const [LLMQueue, setLLMQueue] = useState<LLMQueueProps>({ isProcessing: false, items: [] })
  const [votes, setVotes] = useState<Record<number, number>>({})
  const [, setConnectionsDropdownOpened] = useState(false)
  const [isSignInDialogOpened, setIsSignInDialogOpened] = useState(false)
  const reconnectDismissedRef = useRef(false)
  const reconnectDismissCheckDone = useRef(false)

  const userName = useMemo(() => auth.profile?.name ?? '', [auth.profile])

  // The website opens knapsack://onboard?role=... after download, so the role a
  // visitor chose there selects the right worker in onboarding.
  useEffect(() => {
    let cancelled = false
    let unlisten: (() => void) | undefined
    initOnboardingIntent()
      .then(fn => {
        if (cancelled) fn()
        else unlisten = fn
      })
      .catch(err =>
        logError(err instanceof Error ? err : new Error(String(err)), {
          additionalInfo: 'Failed to listen for onboarding deep links',
        }),
      )
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [])

  useEffect(() => {
    Promise.all([
      getKeepAwakeOnLidCloseEnabled(),
      getKeepAwakeConfirmationAcknowledged(),
    ])
      .then(([enabled, confirmed]) => {
        if (enabled && !confirmed) {
          return Promise.all([
            setKeepAwakeOnLidCloseEnabled(false),
            invoke('kn_set_keep_awake', { enabled: false }),
          ])
        }

        return invoke('kn_set_keep_awake', { enabled })
      })
      .catch(() => {})
  }, [])
  const userEmail = useMemo(() => auth.profile?.email ?? '', [auth.profile])
  const [_webSearchResponse, setWebSearchResponse] = useState<WebSearchResponse | null>(null)
  const [_searchTextValue, setSearchTextValue] = useState<string>('')
  const {
    connections,
    reconnect,
    cleanReconnectKeys,
    syncConnections,
    fetchConnections,
    addConnections,
    setConnectionState,
  } = useConnections()

  const handleSignInDialogOpenChange = useCallback((show: boolean) => {
    if (!show) {
      cleanReconnectKeys()
      reconnectDismissedRef.current = true
      // Persist dismiss so it survives app restarts (24h cooldown)
      KNLocalStorage.setItem(RECONNECT_DISMISSED_AT, Date.now())
    }
    setIsSignInDialogOpened(show)
  }, [cleanReconnectKeys])

  const [_isChatLoading, setIsChatLoading] = useState<boolean>(false)
  const [_chatMessages, setChatMessages] = useState<KNChatMessage[]>([])
  // const [micUsage, setMicUsage] = useState<number>(0)

  const {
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
  } = useRecording()
  const isAnyRecordingRef = useRef(isAnyRecording)
  const suppressMicNotificationRef = useRef(false)
  const ignoredMeetingCapturesRef = useRef(new Set<string>())
  const announcedMeetingCapturesRef = useRef(new Set<string>())
  const activeQuietCaptureRef = useRef<string | null>(null)
  const quietCaptureObservedRecordingRef = useRef(false)
  const [meetingCaptureNotice, setMeetingCaptureNotice] = useState<{
    phase: 'ready' | 'recording'
    title: string
    key: string
  } | null>(null)

  useEffect(() => {
    if (LOCAL_QA_SAFE) return
    const email = auth.profile?.email ?? ''
    const userUuid = auth.profile?.uuid ?? ''
    if (uuid !== '') {
      KNAnalytics.initAnalytics(email, uuid, userUuid)
    }
  }, [auth.profile?.email, uuid, auth.profile?.uuid])

  // -- TOAST HANDLERS --
  const handleOpenToastr = useCallback(
    (
      message: ReactElement,
      alertType: ToastrState['alertType'],
      autoHideDuration?: number,
      icon: boolean = true,
      style: Record<string, string> = {},
      actionText?: string,
      actionHandler?: () => void,
    ) => {
      setToastrState({
        message,
        autoHideDuration,
        alertType,
        icon,
        style,
        actionText,
        actionHandler,
      })
    },
    [],
  )

  const handleErrorContact = (message: string) => {
    handleOpenToastr(<span>{message}</span>, 'error', 3000, false, {
      bgcolor: '#e5e7eb',
      color: '#3F3F46',
      'font-weight': '700',
    })
  }

  function handleCloseToastr() {
    setToastrState(prevState => ({ ...prevState, message: undefined }))
  }

  function handleSyncStatusToastr() {
    setToastrState(prevState => ({ ...prevState, message: undefined }))
    setConnectionsDropdownOpened(true)
  }

  const handleError = useCallback(
    (error: Error | string) => {
      let errorMessage = 'An error occurred'
      if (error instanceof BaseException && !!error.message) {
        errorMessage = error.message
      } else if (typeof error === 'string') {
        errorMessage = error
      }
      handleOpenToastr(<span>{errorMessage}</span>, 'error', 3000)
    },
    [handleOpenToastr],
  )

  // -- LLM Queue management --
  const addToLLMQueue = useCallback((item: LLMParams) => {
    const diagnostic = createDiagnostic(item.diagnosticKind)
    setLLMQueue(prevState => ({
      ...prevState,
      items: enqueueCompletion(prevState.items, { ...item, diagnostic }),
    }))
  }, [])

  const chatMessagesAskBot = useCallback(
    async ({
      prompt,
      semanticSearchQuery,
      documents,
      additionalDocuments,
      onCompletionStart,
      messageStreamCallback,
      messageFinishCallback,
      errorCallback,
      threadId,
      diagnostic,
      diagnosticKind,
      requestKind,
      signal,
    }: LLMParams) => {
      const diagnosticStart = diagnosticNow()
      emitDiagnostic(diagnostic, 'queue', 'completed', diagnostic?.queuedAt ?? diagnosticStart)
      let diagnosticFailed = false
      let diagnosticRequestPending = false
      let diagnosticRequestStart = diagnosticStart
      // Account sync can queue background AI work before model setup is finished.
      let hasOnboarded: boolean
      try {
        if (signal?.aborted) { errorCallback?.(signal.reason); return }
        hasOnboarded = await waitForAbort(getHasOnboarded(), signal)
      } catch (error) {
        emitDiagnostic(diagnostic, 'completion', 'failed', diagnosticStart)
        errorCallback?.(error instanceof Error ? error : new Error(String(error)))
        return
      }
      if (!hasOnboarded) {
        emitDiagnostic(diagnostic, 'completion', 'failed', diagnosticStart)
        errorCallback?.(new Error('Complete onboarding before running background AI work.'))
        return
      }
      KNAnalytics.trackEvent('chatMessagesAskBot', { threadId: threadId })
      try {
        onCompletionStart?.()
        diagnosticRequestStart = diagnosticNow()
        diagnosticRequestPending = true
        emitDiagnostic(diagnostic, 'request', 'started', diagnosticRequestStart)
        const reader = await waitForAbort(dataFetcher.getChatCompletionStream(
          userEmail,
          userName,
          prompt,
          semanticSearchQuery,
          documents,
          additionalDocuments,
          threadId,
          diagnostic?.id,
          requestKind || (diagnosticKind === 'notes' ? 'notes' : 'completion'),
          signal,
        ), signal)
        diagnosticRequestPending = false
        emitDiagnostic(diagnostic, 'request', 'completed', diagnosticRequestStart)

        if (!reader) {
          const noReaderError = new Error('No return from dataFetcher.getChatCompletionStream')
          handleOpenToastr(<span>An error occurred, please try again</span>, 'error', 5000)
          logError(noReaderError, {
            additionalInfo: 'No return from dataFetcher.getChatCompletionStream',
            error: 'No return from dataFetcher.getChatCompletionStream',
          })
          emitDiagnostic(diagnostic, 'completion', 'failed', diagnosticStart)
          errorCallback?.(noReaderError)
          return
        }
        const messageText = await waitForAbort(readCompletionStream(
          reader,
          text => messageStreamCallback?.(text),
          KN_CHAT_MESSAGE_MAX_STREAM_READS,
          signal,
        ), signal)
        try {
          await waitForAbort(Promise.resolve(messageFinishCallback?.(messageText)), signal)
        } catch (callbackErr) {
          diagnosticFailed = true
          logError(callbackErr instanceof Error ? callbackErr : new Error(String(callbackErr)), {
            additionalInfo: 'Error in messageFinishCallback',
            error: String(callbackErr),
          })
          errorCallback?.(callbackErr as Error)
        }
        emitDiagnostic(diagnostic, 'completion', diagnosticFailed ? 'failed' : 'completed', diagnosticStart)
        if (messageText.trim()) {
          const activationClaim = claimActivationAttribution()
          if (activationClaim) {
            void KNAnalytics.trackEventAndFlush('desktop_paid_activation', {
              ...activationClaim.attribution,
              inference_surface: 'legacy_chat',
              thread_id: threadId,
            }).then(delivered => {
              if (delivered) markActivationTracked(activationClaim.trackingId)
              else releaseActivationClaim(activationClaim.trackingId)
            })
          }
        }
        return messageText
      } catch (err) {
        const outcome = err instanceof Error && err.name === 'AbortError' ? 'cancelled' : 'failed'
        if (diagnosticRequestPending) emitDiagnostic(diagnostic, 'request', outcome, diagnosticRequestStart)
        emitDiagnostic(diagnostic, 'completion', outcome, diagnosticStart)
        const error = (err as Error) || new Error(String(err))
        logError(error, {
          additionalInfo: 'Error during Groq fetch',
          error: error.message,
        })
        handleErrorContact(error.message)
        errorCallback?.(err as Error)
      }
    },
    [dataFetcher, userEmail, userName, handleOpenToastr],
  )

  useEffect(() => {
    if (!LLMQueue.items.length) {
      return
    }

    if (LLMQueue.isProcessing) {
      return
    }

    const head = nextCompletion(LLMQueue.items)
    if (!head) {
      setLLMQueue(prevState => ({
        ...prevState, items: prevState.items.filter(item => !item.signal?.aborted),
      }))
      return
    }

    setLLMQueue(prevState => ({
      isProcessing: true,
      items: prevState.items.filter(item => item !== head && !item.signal?.aborted),
    }))

    chatMessagesAskBot(head).finally(() =>
      setLLMQueue(prevState => ({
        ...prevState,
        isProcessing: false,
      })),
    )
  }, [LLMQueue, chatMessagesAskBot])

  useEffect(() => {
    if (auth.profile?.email) {
      const current = auth.profile
      const email = current.email
      // Update profile
      let cancelled = false
      const originRevision = getProfileRevision()
      const refresh = auth.profile.provider === ConnectionKeys.MICROSOFT_PROFILE
        ? getMicrosoftProfile(email)
        : getGoogleProfile(email)
      void refresh.then(updatedProfile => {
        if (cancelled) return
        // Microsoft refresh may omit the UUID; retain it only for the same verified owner.
        if (typeof updatedProfile?.email !== 'string' ||
            updatedProfile.email.trim().toLowerCase() !== email.trim().toLowerCase() ||
            (updatedProfile.uuid && updatedProfile.uuid !== current.uuid)) {
          throw new Error('Profile refresh returned a different or incomplete owner.')
        }
        return auth.updateProfile({ ...updatedProfile, uuid: current.uuid }, originRevision)
      }).catch(() => {
        // Provider failure must not erase identity or become an unhandled rejection.
        logError(new Error('Profile refresh failed; saved account retained.'), {
          additionalInfo: 'Retry profile refresh through the existing sign-in flow.',
        })
      })

      // The periodic-sync effect below performs the immediate connection
      // discovery and sync. Starting it here as well would double-count a
      // single auth failure and could trigger an unnecessary reconnect.
      return () => { cancelled = true }
    }
  }, [auth.profile?.email, auth.profile?.uuid, auth.profile?.provider])

  useEffect(() => {
    if (!reconnect || reconnect.length === 0 || !auth.profile || reconnectDismissedRef.current) return

    // Check persisted dismiss state (24h cooldown)
    if (!reconnectDismissCheckDone.current) {
      reconnectDismissCheckDone.current = true
      KNLocalStorage.getItem(RECONNECT_DISMISSED_AT).then((dismissedAt: number | null) => {
        if (dismissedAt && Date.now() - dismissedAt < 24 * 60 * 60 * 1000) {
          reconnectDismissedRef.current = true
          return
        }
        setIsSignInDialogOpened(true)
      })
    } else {
      setIsSignInDialogOpened(true)
    }
  }, [reconnect])

  useEffect(() => {}, [auth.profile?.email])

  useEffect(() => {
    const unlistenPromise = listen(
      'signin_success',
      async (event: Event<{ code: string; raw_scopes: string; state?: string }>) => {
        // Add-account callbacks originate from Settings, so handle them before
        // consulting the legacy onboarding marker. Existing installations and
        // preserved QA profiles can be on the Home screen without that marker;
        // returning early here silently discarded an otherwise valid OAuth
        // callback before the token exchange ever ran.
        const pendingFlow =
          consumePendingAddAccountFlow() || parsePendingAddAccountState(event.payload.state)
        if (pendingFlow) {
          getCompleteGoogleSignIn(
            event.payload.code,
            event.payload.raw_scopes,
            pendingFlow.primaryEmail,
          )
            .then(() => {
              // Refresh the connections list so the new account appears.
              fetchConnections(pendingFlow.primaryEmail).then(updatedConnections => {
                syncConnections(pendingFlow.primaryEmail, updatedConnections)
                setIsSignInDialogOpened(false)
                cleanReconnectKeys()
                reconnectDismissedRef.current = false
                reconnectDismissCheckDone.current = false
                KNLocalStorage.setItem(RECONNECT_DISMISSED_AT, undefined)
              })
            })
            .catch(error => {
              logError(new Error('Failed to add Google account'), {
                additionalInfo: pendingFlow.type,
                error,
              })
            })
          return
        }

        const hasOnboarded = await getHasOnboarded()
        if (!hasOnboarded) {
          return
        }

        getCompleteGoogleSignIn(event.payload.code, event.payload.raw_scopes)
          .then(async response => {
            await auth.updateProfile({
              email: response.profile.email,
              name: response.profile.name,
              given_name: response.profile.given_name,
              profile_image: response.profile.profile_image,
              uuid: response.profile.uuid,
              provider: ConnectionKeys.GOOGLE_PROFILE,
            })
            const scopes = getGoogleConnectionKeysFromScopes(event.payload.raw_scopes.split(' '))
            await addConnections(scopes)

            fetchConnections(response.profile.email).then(updatedConnections => {
              KNAnalytics.trackEvent('PermissionsGranted', {
                googlePermissions: updatedConnections,
              })
              syncConnections(response.profile.email, updatedConnections)
              setIsSignInDialogOpened(false)
              cleanReconnectKeys()
              reconnectDismissedRef.current = false
              reconnectDismissCheckDone.current = false
              KNLocalStorage.setItem(RECONNECT_DISMISSED_AT, undefined)
            })
          })
          .catch(error => {
            handleErrorContact('Something went wrong. Please try again later.')
            logError(new Error('Could not siging with google'), {
              additionalInfo: '',
              error: error,
            })
            setIsSignInDialogOpened(false)
          })
      },
    )

    const unlistenMicrosoftPromise = listen(
      'microsoft_signin_success',
      async (event: Event<{ profile: Profile; connection_keys: string[] }>) => {
        const hasOnboarded = await getHasOnboarded()
        if (!hasOnboarded) {
          return
        }
        const profile = event.payload.profile
        profile.provider = ConnectionKeys.MICROSOFT_PROFILE
        try {
          await auth.updateProfile(profile)
        } catch (error) {
          handleErrorContact('Knapsack could not finish signing in. Please try again.')
          return
        }

        await addConnections(event.payload.connection_keys)
        fetchConnections(profile.email).then(updatedConnections => {
          KNAnalytics.trackEvent('PermissionsGranted', {
            googlePermissions: updatedConnections,
          })
          syncConnections(profile.email, updatedConnections)

          KNAnalytics.trackEvent('PermissionsGranted', {
            googlePermissions: updatedConnections,
          })
        })
        setIsSignInDialogOpened(false)
        cleanReconnectKeys()
        reconnectDismissedRef.current = false
        reconnectDismissCheckDone.current = false
        KNLocalStorage.setItem(RECONNECT_DISMISSED_AT, undefined)
      },
    )
    const unlistenGoogleAccountLinkedPromise = listen(
      'google_account_linked',
      async (event: Event<{ primary_email: string; account_email: string }>) => {
        const updatedConnections = await fetchConnections(event.payload.primary_email)
        syncConnections(event.payload.primary_email, updatedConnections)
        setIsSignInDialogOpened(false)
        cleanReconnectKeys()
        reconnectDismissedRef.current = false
        reconnectDismissCheckDone.current = false
        KNLocalStorage.setItem(RECONNECT_DISMISSED_AT, undefined)
      },
    )
    const unlistenFetchCalendarPromise = listen(
      'finish_fetch_calendar',
      async (event: Event<{
        success: boolean
        synced_events_count?: number
        calendar_account_email?: string
        owner_email?: string
      }>) => {
        const calendarAccountEmail = event.payload.calendar_account_email
        if (calendarAccountEmail) {
          setConnectionState(
            calendarConnectionKey(calendarAccountEmail, event.payload.owner_email),
            event.payload.success ? ConnectionStates.UP_TO_DATE : ConnectionStates.FAILED,
          )
        }
        if (event.payload.success) {
          KNAnalytics.trackEvent('CalendarSynced', {
            synced_events_count: event.payload.synced_events_count || 0,
            source: hasGoogleCalendar(connections) ? 'google' : 'microsoft',
            success: true,
          })

          await syncMeetings()
          if (!LOCAL_QA_SAFE) {
            await scheduleRuns(userEmail)
            await syncAutomations()
            backgroundNotificationsRef.current.handleCalendarSyncComplete()
          }
        } else {
          KNAnalytics.trackEvent('CalendarSynced', {
            source: 'google',
            success: false,
          })
          handleErrorContact(
            calendarAccountEmail
              ? `Could not refresh Calendar for ${calendarAccountEmail}. Open Connections to reconnect or retry.`
              : 'Could not refresh Calendar. Open Connections to reconnect or retry.',
          )
        }
      },
    )

    const unlistenWindowFocusPromise = listen('custom-focus', async event => {
      feed.refreshFeedItems()
      if (auth.profile?.email) {
        const email = auth.profile.email
        if (!LOCAL_QA_SAFE) {
          const result = await updateLastSeen(email)
          if (
            auth.profile.sharing_permission === 0 &&
            isSharingEnabled('notes', 'knapsack', result.sharing_permission)
          ) {
            uploadAllData(
              auth.profile.uuid,
              isSharingEnabled('transcripts', 'knapsack', result.sharing_permission),
            )
          }
          if (result.success && result.sharing_permission !== undefined) {
            const currentProfile = auth.profile
            auth.updateProfile({
              ...currentProfile,
              sharing_permission: result.sharing_permission,
            })
          }
        }

        // Re-read the persisted inventory on focus. The listener otherwise
        // captures the connection state from the render where it was created,
        // which can be empty even after the account list finishes loading.
        try {
          const refreshedConnections = await fetchConnections(email)
          await syncConnections(email, LOCAL_QA_SAFE
            ? Object.fromEntries(Object.entries(refreshedConnections).filter(([, connection]) =>
                connection.key === ConnectionKeys.GOOGLE_CALENDAR))
            : refreshedConnections)
        } catch (error) {
          logError(new Error('Could not refresh connections on focus'), {
            additionalInfo: JSON.stringify(event.payload),
            error: error instanceof Error ? error.message : String(error),
          })
        }
      }
    })

    const unlistenAutoOpenFeedItemPromise = listen('open_feed_item', async (event: Event<{ threadId?: number | null }>) => {
      await feedRef.current.handleClickRecording(event.payload?.threadId)
      // The meeting note view owns the auto-stop listener. Selecting the feed
      // item alone does not mount it when the user is in Chat or Email.
      window.dispatchEvent(new globalThis.Event('clawd-open-meeting'))
    })

    const unlistenFetchEmailPromise = listen(
      'finish_fetch_email',
      async (event: Event<{
        success: boolean
        account_email?: string
        owner_email?: string
      }>) => {
        if (LOCAL_QA_SAFE) return
        if (event.payload.success) {
          await feedRef.current.runEmailAutopilot()
          // Check if new emails warrant a background notification
          backgroundNotificationsRef.current.handleEmailSyncComplete()
        } else if (event.payload.account_email) {
          setConnectionState(
            gmailConnectionKey(event.payload.account_email, event.payload.owner_email),
            ConnectionStates.FAILED,
          )
          handleErrorContact(
            `Could not refresh Gmail for ${event.payload.account_email}. Open Connections to reconnect or retry.`,
          )
        }
      },
    )

    return () => {
      unlistenPromise.then(unlisten => unlisten())
      unlistenMicrosoftPromise.then(unlisten => unlisten())
      unlistenGoogleAccountLinkedPromise.then(unlisten => unlisten())
      unlistenFetchCalendarPromise.then(unlisten => unlisten())
      unlistenWindowFocusPromise.then(unlisten => unlisten())
      unlistenAutoOpenFeedItemPromise.then(unlisten => unlisten())
      unlistenFetchEmailPromise.then(unlisten => unlisten())
    }
  }, [fetchConnections, auth.updateProfile, syncConnections, userEmail])

  // Listen for provider-fallback events and show a warning toast
  useEffect(() => {
    const unlistenFallback = listen(
      'provider-fallback',
      (event: Event<{ from: string; to: string; reason: string }>) => {
        const { from, to, reason } = event.payload
        setToastrState({
          message: (
            <>
              Using {to} to keep your conversation going. You can manage fallback providers in Settings → Provider.
            </>
          ) as ReactElement,
          alertType: 'info',
          autoHideDuration: 6000,
          icon: false,
        })
        console.warn(`[provider-fallback] ${from} → ${to}: ${reason}`)
      },
    )

    return () => {
      unlistenFallback.then(unlisten => unlisten())
    }
  }, [])

  const submitWebSearch = async (submittedUserPrompt: string) => {
    setSearchTextValue(submittedUserPrompt)

    let res = null
    let error_message = ''

    try {
      res = await fetch('https://api.knapsack.ai/api/knapsack/stream_search', {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
        },
        body: JSON.stringify({ user_prompt: submittedUserPrompt }),
      })
    } catch (error) {
      error_message =
        "We're experiencing a high volume of requests at the moment. Please try again in a little while. We apologize for the inconvenience."
      handleOpenToastr(<span>{error_message}</span>, 'error', 5000)
      console.error('Error submitting search: ' + error)
    }
    if (!res || !res.ok) {
      handleOpenToastr(<span>An error occurred, please try again</span>, 'error', 5000)
      setWebSearchResponse(new WebSearchResponse(false, null, 0, [], '', error_message))
      return
    }
    if (res.body === null) {
      handleOpenToastr(<span>An error occurred, please try again</span>, 'error', 5000)
      return
    }
    const reader = res.body.getReader()
    const decoder = new TextDecoder('utf-8')

    const response = await readStream(decoder, reader)
    return response
  }

  async function readStream(
    decoder: TextDecoder,
    reader: ReadableStreamDefaultReader<Uint8Array>,
  ): Promise<WebSearchResponse> {
    let buffer = ''
    let response: WebSearchResponse = new WebSearchResponse(false, null, 0, [], '', '')

    let isErrorResponse = false
    while (!isErrorResponse) {
      const { done, value } = await reader.read()
      if (done) {
        break
      }

      buffer += decoder.decode(value)
      let boundary = buffer.indexOf(JSON_STREAM_SEPARATOR)

      while (boundary !== -1) {
        const input = buffer.substring(0, boundary)
        buffer = buffer.substring(boundary + JSON_STREAM_SEPARATOR.length)
        if (input.trim() === '') {
          break
        }
        const result = JSON.parse(input)
        boundary = buffer.indexOf(JSON_STREAM_SEPARATOR)

        const isSuccess = result.success
        const error_message = isSuccess ? '' : result.message

        if (result.stage === 'Downloading Webpages' && result.websearch_docs.length > 0) {
          response = new WebSearchResponse(
            isSuccess,
            result.stage,
            result.num_tokens_used,
            result.websearch_docs.map(
              (doc: any) => new WebSearchDocument(doc.id, doc.title, doc.url, doc.text),
            ),
            result.answer,
          )
          setWebSearchResponse(response)
          return response
        } else if (isSuccess && result.stage !== 'Downloading Webpages') {
          response = new WebSearchResponse(
            isSuccess,
            result.stage,
            result.num_tokens_used,
            result.websearch_docs.map(
              (doc: any) => new WebSearchDocument(doc.id, doc.title, doc.url, doc.text),
            ),
            result.answer,
          )
          setWebSearchResponse(response)
        } else {
          response = new WebSearchResponse(false, null, 0, [], '', error_message)
          isErrorResponse = true
          break
        }
      }
    }
    setWebSearchResponse(response)
    return response
  }

  const stopLLMExecution = async () => {
    await fetch(KN_API_STOP_LLM_EXECUTION, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
      },
    })
  }

  const {
    automations,
    handleAutomation,
    updateAutomation,
    handleAutomationPreview,
    scheduleRuns,
    syncAutomations,
    googleAuthControls,
    openNotificationWindow,
    handleNotificationsScheduleService,
  } = useAutomations({
    userEmail,
    connections,
    automationHelperFunctions: {
      submitWebSearch,
      stopLLMExecution,
      handleError,
      addToLLMQueue,
    },
  })

  const {
    checkMeetingPrep,
    checkMorningBriefing,
    checkProactiveCheckin,
    handleEmailSyncComplete,
    handleCalendarSyncComplete,
    handlePostMeetingFollowup,
    createInsightFeedItem,
    createFollowupFeedItem,
    triggerBriefingFeedItem,
    getPendingInsightText,
    getPendingFollowupText,
    getPendingInsightSuggestedAction,
    getPendingFollowupSuggestedAction,
  } = useBackgroundNotifications({
    userEmail,
    userName,
    openNotificationWindow,
    addToLLMQueue,
  })

  // Use refs for background notification handlers to avoid stale closures in event listeners
  const backgroundNotificationsRef = useRef({
    handleEmailSyncComplete: async (_force?: boolean) => {},
    handleCalendarSyncComplete: async (_force?: boolean) => {},
  })
  useEffect(() => {
    backgroundNotificationsRef.current = {
      handleEmailSyncComplete,
      handleCalendarSyncComplete,
    }
  }, [handleEmailSyncComplete, handleCalendarSyncComplete])

  const { feed, syncMeetings, handleAutomationsFeedScheduleService, updateMeetingStatuses } =
    useFeed(
      automations,
      handleErrorContact,
      handleAutomation,
      handleError,
      addToLLMQueue,
      googleAuthControls,
      connections,
      handleOpenToastr,
      handleSyncStatusToastr,
      userEmail,
      userName,
    )

  // Handler identities change as feeds and automation state update. Keep the
  // minute timer tied to the account, otherwise its immediate tick updates
  // meetings, re-renders App, and starts another immediate tick indefinitely.
  const clockHandlersRef = useRef({
    checkMeetingPrep,
    checkMorningBriefing,
    checkProactiveCheckin,
    handleNotificationsScheduleService,
    handleAutomationsFeedScheduleService,
    updateMeetingStatuses,
  })
  clockHandlersRef.current = {
    checkMeetingPrep,
    checkMorningBriefing,
    checkProactiveCheckin,
    handleNotificationsScheduleService,
    handleAutomationsFeedScheduleService,
    updateMeetingStatuses,
  }

  const setClocks = useCallback(() => {
    if (!userEmail) {
      return
    }
    const MINUTE_MS = 60000

    let tickInFlight = false
    const tick = () => {
      if (tickInFlight) return
      tickInFlight = true
      const {
        checkMeetingPrep,
        checkMorningBriefing,
        checkProactiveCheckin,
        handleNotificationsScheduleService,
        handleAutomationsFeedScheduleService,
        updateMeetingStatuses,
      } = clockHandlersRef.current
      const date = new Date()
      const currentTime = (window as any).testTime ? (window as any).testTime : Date.now() / 1000

      void (async () => {
        if (!LOCAL_QA_SAFE) {
        // Meeting prep is evaluated on a forgiving time range, not a single
        // calendar-sync event or exact minute, so reminders survive wake-ups
        // and transient sync delays.
          // Prep can require an LLM request. Do not let a slow or stalled
          // generation delay the near-start recorder alert or other
          // minute-based schedulers.
          void checkMeetingPrep()
          // The notifications service can wait on calendar I/O. Keep it
          // independent from the minute clock so a stalled request cannot
          // suppress later recorder or meeting-status updates.
          void handleNotificationsScheduleService(date).catch((error) => {
            console.warn('[notifications] scheduled check failed', error)
          })
          // These two flows can wait on the model. They must not hold the
          // minute clock hostage or suppress meeting-status updates.
          void checkMorningBriefing(date)
          void checkProactiveCheckin(date)
          handleAutomationsFeedScheduleService(date)
        }
        updateMeetingStatuses(currentTime)
      })().finally(() => {
        tickInFlight = false
      })
    }

    tick()
    const minuteInterval = setInterval(tick, MINUTE_MS)

    return () => {
      clearInterval(minuteInterval)
    }
  }, [userEmail])

  const periodicSyncRef = useRef({
    fetchConnections,
    syncConnections,
    syncMeetings,
    scheduleRuns,
    syncAutomations,
  })
  periodicSyncRef.current = {
    fetchConnections,
    syncConnections,
    syncMeetings,
    scheduleRuns,
    syncAutomations,
  }
  const lastBackgroundSyncAtRef = useRef(0)
  const backgroundSyncInFlightRef = useRef<Promise<void> | null>(null)

  const refreshEmailAutopilot = useCallback(async () => {
    if (!userEmail) return

    feed.setEmailAutopilotStatus({ status: 'sync-email' })
    try {
      const refreshedConnections = await fetchConnections(userEmail)
      const emailConnections = Object.fromEntries(
        Object.entries(refreshedConnections).filter(([, connection]) => {
          const key = (connection as Connection).key
          return key === ConnectionKeys.GOOGLE_GMAIL || key === ConnectionKeys.MICROSOFT_OUTLOOK
        }),
      )
      await syncConnections(userEmail, emailConnections)
      await feed.runEmailAutopilot()
    } catch (error) {
      feed.setEmailAutopilotStatus({ status: 'error' })
      logError(new Error('Could not refresh Email Autopilot'), {
        additionalInfo: 'The dedicated Email tab refresh failed.',
        error: error instanceof Error ? error.message : String(error),
      })
    }
  }, [
    feed.runEmailAutopilot,
    feed.setEmailAutopilotStatus,
    fetchConnections,
    syncConnections,
    userEmail,
  ])

  useEffect(() => {
    if (!userEmail) return

    const MINUTE_MS = 60000
    const runBackgroundSync = async (force = false) => {
      const now = Date.now()
      if (!force && now - lastBackgroundSyncAtRef.current < MINUTE_MS) return
      if (backgroundSyncInFlightRef.current) return backgroundSyncInFlightRef.current

      // Re-read the aggregate inventory on every cycle. Relying on the
      // renderer's connection state meant a transient startup miss (or a
      // missed completion event) could leave an account stale indefinitely.
      const run = (async () => {
        const handlers = periodicSyncRef.current
        try {
          const refreshedConnections = await handlers.fetchConnections(userEmail)
          await handlers.syncConnections(userEmail, LOCAL_QA_SAFE
            ? Object.fromEntries(Object.entries(refreshedConnections).filter(([, connection]) =>
                connection.key === ConnectionKeys.GOOGLE_CALENDAR))
            : refreshedConnections)
          lastBackgroundSyncAtRef.current = Date.now()
        } catch (error) {
          logError(new Error('Could not refresh connection inventory'), {
            additionalInfo: 'Periodic background sync will retry on the next cycle.',
            error: error instanceof Error ? error.message : String(error),
          })
        }
        await handlers.syncMeetings()
        if (!LOCAL_QA_SAFE) {
          await handlers.scheduleRuns(userEmail)
          await handlers.syncAutomations()
        }
      })()
      backgroundSyncInFlightRef.current = run
      try {
        await run
      } finally {
        backgroundSyncInFlightRef.current = null
      }
    }

    // Do not leave newly launched or long-suspended apps showing a stale
    // "caught up" state until the first five-minute timer fires.
    void runBackgroundSync(true)
    const fiveMinutesInterval = setInterval(runBackgroundSync, MINUTE_MS * 5)
    const handleWindowFocus = () => void runBackgroundSync()
    const handleVisibilityChange = () => {
      if (document.visibilityState === 'visible') void runBackgroundSync()
    }
    window.addEventListener('focus', handleWindowFocus)
    document.addEventListener('visibilitychange', handleVisibilityChange)

    return () => {
      clearInterval(fiveMinutesInterval)
      window.removeEventListener('focus', handleWindowFocus)
      document.removeEventListener('visibilitychange', handleVisibilityChange)
    }
  }, [userEmail])

  useEffect(() => {
    const unlistenClock = setClocks()
    return () => {
      unlistenClock?.()
    }
  }, [setClocks])

  const setChatStream = (messageText: string, isStillStreaming: boolean = true) => {
    setIsChatLoading(false)
    setChatMessages(prevMessages => {
      const lastMessage = prevMessages[prevMessages.length - 1]
      if (lastMessage?.isStreaming) {
        const updatedLastMessage = {
          ...lastMessage,
          text: messageText,
          isStreaming: isStillStreaming,
        }
        return [...prevMessages.slice(0, -1), updatedLastMessage]
      }
      return [
        ...prevMessages,
        {
          user_type: 'bot',
          content_type: 'text',
          text: messageText,
          date: new Date(),
          isStreaming: isStillStreaming,
        },
      ]
    })
  }

  //TODO Replace the use Ref and make useFeed as a context
  // The issue was that App don't reload usually so new meetings never was catched
  // with useRef and useEffect we force to reload the feed reference
  const feedRef = useRef(feed)

  useEffect(() => {
    feedRef.current = feed
  }, [feed])

  const startRecordingExistingMeeting = async (
    meetingId: string | undefined,
    openUrl: boolean,
    startRecord: boolean,
  ) => {
    const dateKey = feedRef.current.getTodayKey()
    const items = feedRef.current.feedContent[dateKey]
    const item = items.find(i => i.calendarEvent?.id === meetingId)
    if (item) {
      if (startRecord) {
        await feedRef.current.startCalendarMeeting(item, { openMeetingLink: true })
      } else {
        if (openUrl) void openCalendarMeetingLink(item.getCalendarEvent())
        await feedRef.current.selectFeedItem(dateKey, item.id)
      }
    }
  }

  const startRecordingAdHocMeeting = useCallback(async () => {
    try {
      await feedRef.current.createNewMeeting()
    } catch (err) {
      handleErrorContact('Could not start recording for new meeting')
      const error = (err as Error) || new Error(String(err))
      logError(
        new Error('Could not create ad hoc meeting and start record from notification'),
        {
          additionalInfo: '',
          error: error.message,
        },
        true,
      )
    }
  }, [feed])

  const recordingHandlers: RecordingContextProps = {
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
  }

  useEffect(() => {
    const unlistenPromise = listen('meeting_ended', async (event: Event<{ captureId?: string }>) => {
      try {
        // Only a generation-qualified native event may offer Stop.
        const captureId = event.payload?.captureId
        if (!captureId) return
        const native = await isRecordingStatus()
        if (!native || !native.isRecording || native.captureId !== captureId) return
        openNotificationWindow(
          captureId,
          [
            {
              buttonText: 'Stop recording',
              buttonHandler: 'still_there_notification_handler',
            },
          ],
          'Still there?',
          '',
        )
      } catch (error) {
        console.error('Error showing meeting ended notification:', error)
      }
    })

    // Cleanup listener when component unmounts
    return () => {
      unlistenPromise.then(unlisten => unlisten())
    }
  }, [])

  // Suppress mic-activated notification briefly when the user explicitly starts a quick note,
  // so the "You're on a call" popup doesn't appear redundantly alongside the recording UI.
  useEffect(() => {
    const unlistenPromise = listen('create_quick_note', () => {
      suppressMicNotificationRef.current = true
      setTimeout(() => { suppressMicNotificationRef.current = false }, 10000)
    })
    return () => { unlistenPromise.then(unlisten => unlisten()) }
  }, [])

  const calendarCaptureItems = useCallback((): FeedItem[] =>
    Object.values(feedRef.current.feedContent || {}).flat() as FeedItem[], [])

  const setMeetingQuietMode = useCallback((active: boolean, title?: string) => {
    window.dispatchEvent(new CustomEvent('knapsack-meeting-quiet-mode', {
      detail: { active, title: title || '' },
    }))
    if (!active) {
      activeQuietCaptureRef.current = null
      quietCaptureObservedRecordingRef.current = false
      setMeetingCaptureNotice(current => current?.phase === 'recording' ? null : current)
    }
  }, [])

  const beginAutomaticMeetingCapture = useCallback(async (item: FeedItem, explicit = false) => {
    if (!explicit && !await canAutomaticallyRecord()) return
    const key = meetingCaptureKey(item)
    if (ignoredMeetingCapturesRef.current.has(key) || activeQuietCaptureRef.current) return
    activeQuietCaptureRef.current = key
    const title = item.title || 'Current meeting'
    setMeetingCaptureNotice({ phase: 'recording', title, key })
    setMeetingQuietMode(true, title)
    try {
      const started = await feedRef.current.startCalendarMeeting(item, { automatic: !explicit })
      if (!started) { setMeetingQuietMode(false); return }
      // Native Start acknowledged: suppress this occurrence before any delay
      // so an immediate manual Stop cannot race a second automatic start.
      ignoredMeetingCapturesRef.current.add(key)
      quietCaptureObservedRecordingRef.current = true
      const confirmed = await confirmRecordingAttempt(
        started.threadId,
        () => activeQuietCaptureRef.current === key,
        isRecordingStatus,
      )
      if (!confirmed) return // Explicit Stop/supersession is not a start failure.
      setIsRecording(started.threadId, true)
    } catch (error) {
      if (activeQuietCaptureRef.current !== key) return
      console.error('Automatic meeting capture failed:', error)
      setMeetingQuietMode(false)
      handleErrorContact('Knapsack noticed the meeting, but could not start recording. Open it from Coming up to try again.')
    }
  }, [setIsRecording, setMeetingQuietMode])

  // Give a quiet, cancellable heads-up shortly before a real meeting. Calendar
  // timing alone never starts capture; the meeting app using the microphone is
  // the second signal that confirms the call actually began.
  useEffect(() => {
    const checkUpcomingMeeting = () => {
      if (isAnyRecordingRef.current || activeQuietCaptureRef.current) return
      const candidate = findMeetingCaptureCandidate(calendarCaptureItems(), Date.now(), {
        requireMicWindow: false,
      })
      if (!candidate) {
        setMeetingCaptureNotice(current => current?.phase === 'ready' ? null : current)
        return
      }
      const key = meetingCaptureKey(candidate)
      if (ignoredMeetingCapturesRef.current.has(key) || announcedMeetingCapturesRef.current.has(key)) return
      announcedMeetingCapturesRef.current.add(key)
      const title = candidate.title || 'Upcoming meeting'
      setMeetingCaptureNotice({ phase: 'ready', title, key })
      if (!LOCAL_QA_SAFE) {
        const startMs = candidate.calendarEvent!.start * 1000
        const minutesUntilStart = Math.max(0, Math.ceil((startMs - Date.now()) / 60000))
        const timing = minutesUntilStart === 0
          ? 'is starting now'
          : `starts in ${minutesUntilStart} minute${minutesUntilStart === 1 ? '' : 's'}`
        void sendNotification({
          title: 'Meeting starting soon',
          body: `${title} ${timing}. Knapsack is ready to record.`,
        }).catch(error => console.warn('Could not show the upcoming meeting notification:', error))
      }
    }
    checkUpcomingMeeting()
    const interval = window.setInterval(checkUpcomingMeeting, 15000)
    return () => window.clearInterval(interval)
  }, [calendarCaptureItems])

  useEffect(() => {
    const unlistenStop = listen('stop_recording', async () => {
      const status = await isRecordingStatus().catch(() => false as const)
      // A queued Stop from an earlier generation cannot unsilence a newer call.
      if (!status || status.isRecording || status.isStarting || status.isStopping) return
      if (activeQuietCaptureRef.current) ignoredMeetingCapturesRef.current.add(activeQuietCaptureRef.current)
      setMeetingQuietMode(false)
    })
    return () => {
      unlistenStop.then(unlisten => unlisten())
    }
  }, [setMeetingQuietMode])

  useEffect(() => {
    if (activeQuietCaptureRef.current && quietCaptureObservedRecordingRef.current && !isAnyRecording) {
      if (activeQuietCaptureRef.current) ignoredMeetingCapturesRef.current.add(activeQuietCaptureRef.current)
      quietCaptureObservedRecordingRef.current = false
      setMeetingQuietMode(false)
    }
  }, [isAnyRecording, setMeetingQuietMode])

  // A heads-up belongs to the pre-recording state only. Manual recording can
  // begin while a nearby calendar event is still showing its cancellable
  // prompt, so clear that prompt as soon as any recording becomes active.
  useEffect(() => {
    if (!isAnyRecording && startingRecordingThreadId === null) return
    setMeetingCaptureNotice(current => current?.phase === 'ready' ? null : current)
  }, [isAnyRecording, startingRecordingThreadId])

  // Listen for mic-activated events emitted by the Rust mic monitor.
  // A recognized meeting app plus a nearby calendar event starts quiet capture;
  // unscheduled calls retain the existing explicit "Take Notes" prompt.
  useEffect(() => {
    const unlistenPromise = listen('mic-activated', async () => {
      if (isAnyRecordingRef.current || suppressMicNotificationRef.current) return
      try {
        const appInfo = await invoke<FrontmostAppInfo>('get_frontmost_app_info').catch(error => {
          console.warn('Unable to inspect frontmost app for mic prompt filtering:', error)
          return null
        })
        if (!shouldShowMicPromptForApp(appInfo)) return

        const scheduledMeeting = isRecognizedMeetingApp(appInfo)
          ? findMeetingCaptureCandidate(calendarCaptureItems(), Date.now())
          : null
        if (scheduledMeeting) {
          await beginAutomaticMeetingCapture(scheduledMeeting)
          return
        }

        await openNotificationWindow(
          undefined,
          [
            { buttonText: 'Take Notes', buttonHandler: 'mic_take_notes_handler' },
            { buttonText: 'Dismiss', buttonHandler: 'dismiss_notification_handler' },
          ],
          'Mic activated',
          "You're on a call",
        )
      } catch (error) {
        console.error('Error showing mic activation notification:', error)
      }
    })

    return () => {
      unlistenPromise.then(unlisten => unlisten())
    }
  }, [beginAutomaticMeetingCapture, calendarCaptureItems, openNotificationWindow])

  // Listen for notes_synthesized event to trigger post-meeting follow-up notifications
  useEffect(() => {
    const unlistenPromise = listen(
      'notes_synthesized',
      async (event: Event<{ threadId: number; meetingTitle: string; sourceId?: string }>) => {
        try {
          await handlePostMeetingFollowup(event.payload.meetingTitle, event.payload.threadId, event.payload.sourceId)
        } catch (error) {
          console.error('Error triggering post-meeting follow-up:', error)
        }
      },
    )

    return () => {
      unlistenPromise.then(unlisten => unlisten())
    }
  }, [handlePostMeetingFollowup])

  // Easter egg: listen for manual notification triggers from /kn: chat commands
  useEffect(() => {
    const unlistenBriefing = listen('kn_trigger_morning_briefing', async () => {
      console.log('🔔 Manual trigger: morning briefing')
      await checkMorningBriefingRef.current(new Date(), true)
    })
    const unlistenEmail = listen('kn_trigger_email_check', async () => {
      console.log('🔔 Manual trigger: email alert check')
      await backgroundNotificationsRef.current.handleEmailSyncComplete(true)
    })
    const unlistenPrep = listen('kn_trigger_meeting_prep', async () => {
      console.log('🔔 Manual trigger: meeting prep check')
      await backgroundNotificationsRef.current.handleCalendarSyncComplete(true)
    })
    const unlistenFollowup = listen('kn_trigger_post_meeting', async () => {
      console.log('🔔 Manual trigger: post-meeting follow-up (using last recording)')
      handlePostMeetingFollowupRef.current('Last Meeting', -1)
    })
    const unlistenHelp = listen('kn_trigger_help', async () => {
      handleOpenToastr(
        <span>
          Commands: /morning, /emails, /prep, /fu, /testnotif, /help
        </span>,
        'info',
        5000,
      )
    })
    const unlistenTestNotif = listen('kn_trigger_test_notification', async () => {
      console.log('🔔 Manual trigger: test notification')
      openNotificationWindow(
        'test-' + Date.now(),
        [
          { buttonText: 'View Details', buttonHandler: 'dismiss_notification_handler' },
          { buttonText: 'Dismiss', buttonHandler: 'dismiss_notification_handler' },
        ],
        'Action: Apple Dev account change',
        'Apple Developer: Account Holder changed. Team admin role has been reassigned. Verify team access and renew certificates. See invoice thread FYI.',
      )
    })
    const unlistenProactiveWelcome = listen('kn_trigger_proactive_welcome', async () => {
      console.log('🔔 Proactive mode enabled: welcome notification')
      openNotificationWindow(
        'proactive-welcome-' + Date.now(),
        [
          { buttonText: 'View Briefing', buttonHandler: 'morning_briefing_handler' },
          { buttonText: 'Dismiss', buttonHandler: 'dismiss_notification_handler' },
        ],
        'Proactive mode is now active',
        "You'll receive background notifications for morning briefings, email alerts, meeting prep, and follow-ups.",
      )
    })

    return () => {
      unlistenBriefing.then(u => u())
      unlistenEmail.then(u => u())
      unlistenPrep.then(u => u())
      unlistenFollowup.then(u => u())
      unlistenHelp.then(u => u())
      unlistenTestNotif.then(u => u())
      unlistenProactiveWelcome.then(u => u())
    }
  }, [handleOpenToastr])

  // Store the latest heartbeat message so the view handler can display it in chat
  const lastHeartbeatMessageRef = useRef<string | null>(null)

  // Heartbeat notification listener: shows a notification when the heartbeat
  // engine decides something needs the user's attention.
  useEffect(() => {
    const unlistenHeartbeat = listen('heartbeat_notification', async (event: Event<{ message: string; timestamp: number }>) => {
      const { message } = event.payload
      if (!message) return
      console.log('[heartbeat] Notification received:', message)
      lastHeartbeatMessageRef.current = message
      openNotificationWindow(
        'heartbeat-' + Date.now(),
        [
          { buttonText: 'View', buttonHandler: 'heartbeat_view_handler' },
          { buttonText: 'Dismiss', buttonHandler: 'dismiss_notification_handler' },
        ],
        'Knapsack',
        message,
      )
    })

    return () => {
      unlistenHeartbeat.then(u => u())
    }
  }, [openNotificationWindow])

  // Refs for easter egg triggers to avoid stale closures
  const checkMorningBriefingRef = useRef(checkMorningBriefing)
  const handlePostMeetingFollowupRef = useRef(handlePostMeetingFollowup)
  useEffect(() => {
    checkMorningBriefingRef.current = checkMorningBriefing
    handlePostMeetingFollowupRef.current = handlePostMeetingFollowup
  }, [checkMorningBriefing, handlePostMeetingFollowup])

  // Refs for notification button handlers to avoid stale closures in the
  // useEffect([], []) listener below.  Without refs the listener captures
  // the initial (empty/null) versions of these functions and button clicks
  // silently do nothing.
  // Initialised with no-op placeholders; the useEffect below keeps them
  // up-to-date after every render.
  const createInsightFeedItemRef = useRef(createInsightFeedItem)
  const createFollowupFeedItemRef = useRef(createFollowupFeedItem)
  const triggerBriefingFeedItemRef = useRef(triggerBriefingFeedItem)
  const getPendingInsightTextRef = useRef(getPendingInsightText)
  const getPendingFollowupTextRef = useRef(getPendingFollowupText)
  const getPendingInsightSuggestedActionRef = useRef(getPendingInsightSuggestedAction)
  const getPendingFollowupSuggestedActionRef = useRef(getPendingFollowupSuggestedAction)
  const startMeetingNotificationRef = useRef<
    (meetingId: string | null, openUrl: boolean, startRecord: boolean) => Promise<void>
  >(() => Promise.resolve())
  const stopMeetingNotificationRef = useRef<(captureId: string | null) => Promise<void>>(() => Promise.resolve())

  const { LLMBar: llmBar } = useLLMBar(addToLLMQueue, setChatStream, feed, handleError, userEmail)

  useEffect(() => {
    fetchUUID()

    if (!LOCAL_QA_SAFE) {
      invoke('plugin:autostart|enable')
        .then(() => console.log('Autostart enabled'))
        .catch(error => console.error('Failed to enable autostart:', error))
    }
  }, [])

  const fetchUUID = async () => {
    try {
      const uuid: string = await invoke('kn_get_or_generate_uuid')
      setUuid(uuid)
    } catch (error) {
      console.error('Failed to fetch UUID:', error)
    }
  }

  const [continueRecordingPending, setContinueRecordingPending] = useState(false)
  const keepRecording = async () => {
    if (!captureSafetyWarning || continueRecordingPending) return
    setContinueRecordingPending(true)
    try {
      await invoke('continue_recording', { captureId: captureSafetyWarning.captureId })
    } catch {
      handleErrorContact('The recording changed or the safety warning expired.')
    } finally {
      setContinueRecordingPending(false)
    }
  }
  const finishRecordingFlight = useRef(false)
  const [finishRecordingPending, setFinishRecordingPending] = useState(false)
  const finishActiveRecording = async () => {
    if (!isAnyRecording || !activeCaptureId || finishRecordingFlight.current) return
    finishRecordingFlight.current = true
    setFinishRecordingPending(true)
    try {
      await invoke('emit_stop_events', { captureId: activeCaptureId })
    } catch {
      handleErrorContact('Could not stop recording. Try again from the active meeting.')
    } finally {
      finishRecordingFlight.current = false
      setFinishRecordingPending(false)
    }
  }

  // -- NOTIFICATION HANDLERS --
  const stopMeetingNotification = async (captureId: string | null) => {
    try {
      if (captureId) await invoke('emit_stop_events', { captureId })
    } catch {
      handleErrorContact('The active recording changed. Open the meeting to stop it.')
    } finally {
      await invoke('close_notification_window')
    }
  }

  const startMeetingNotification = async (
    meetingId: string | null,
    openUrl: boolean,
    startRecord: boolean,
  ) => {
    if (meetingId) {
      KNAnalytics.trackEvent('notificationOpenMeeting', {
        //TODO remove dayjs from here
        pushDatetime: dayjs().format('MM/DD/YYYY HH:mm:ss'),
        meetingId: meetingId,
      })
      await invoke('activate_main_window')
      window.dispatchEvent(new CustomEvent('clawd-open-meeting'))
      try {
        await startRecordingExistingMeeting(meetingId, openUrl, startRecord)
      } catch (error) {
        logError(new Error('Error in handleJoinMeeting'), {
          additionalInfo: 'Error in handleJoinMeeting',
          error: String(error),
        })
      } finally {
        await invoke('close_notification_window')
      }
    } else {
      await startRecordingAdHocMeeting()
      await invoke('activate_main_window')
    }
  }

  // Keep notification handler refs up-to-date after every render.
  useEffect(() => {
    createInsightFeedItemRef.current = createInsightFeedItem
    createFollowupFeedItemRef.current = createFollowupFeedItem
    triggerBriefingFeedItemRef.current = triggerBriefingFeedItem
    getPendingInsightTextRef.current = getPendingInsightText
    getPendingFollowupTextRef.current = getPendingFollowupText
    getPendingInsightSuggestedActionRef.current = getPendingInsightSuggestedAction
    getPendingFollowupSuggestedActionRef.current = getPendingFollowupSuggestedAction
    startMeetingNotificationRef.current = startMeetingNotification
    stopMeetingNotificationRef.current = stopMeetingNotification
    isAnyRecordingRef.current = isAnyRecording
  })

  // Notification strategies use refs so the listener below (which mounts
  // once with []) always calls the latest function versions.
  const notificationStrategies: Record<
    string,
    (meetingId: string | null) => Promise<void>
  > = {
    meeting_start_notification_handler: async (meetingId: string | null) =>
      startMeetingNotificationRef.current(meetingId, true, true),
    still_there_notification_handler: async (captureId: string | null) =>
      stopMeetingNotificationRef.current(captureId),
    meeting_record_notification_handler: async (meetingId: string | null) =>
      startMeetingNotificationRef.current(meetingId, false, true),
    meeting_open_notification_handler: async (meetingId: string | null) =>
      startMeetingNotificationRef.current(meetingId, false, false),
    morning_briefing_handler: async (_meetingId: string | null) => {
      await invoke('activate_main_window')
      await invoke('close_notification_window')
      window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
      // Trigger LLM briefing generation; result includes fullAnalysis text
      const { fullAnalysis } = await triggerBriefingFeedItemRef.current()
      if (fullAnalysis) {
        window.dispatchEvent(new CustomEvent('clawd-push-assistant', { detail: fullAnalysis }))
      }
    },
    heartbeat_view_handler: async (_meetingId: string | null) => {
      await invoke('activate_main_window')
      await invoke('close_notification_window')
      window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
      const message = lastHeartbeatMessageRef.current
      if (message) {
        // Show the notification message as an assistant message in chat
        window.dispatchEvent(new CustomEvent('clawd-push-assistant', { detail: message }))
        lastHeartbeatMessageRef.current = null
        // Carry the offer in the request itself: injected assistant messages
        // may not yet be in the model's session or React history snapshot.
        setTimeout(() => {
          window.dispatchEvent(new CustomEvent('clawd-send-user', { detail: notificationAcceptance(message) }))
        }, 500)
      }
    },
    background_insight_notification_handler: async (_meetingId: string | null) => {
      await invoke('activate_main_window')
      await invoke('close_notification_window')
      window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
      // Show the pending insight directly in the ClawdChat window
      const text = getPendingInsightTextRef.current()
      if (text) {
        window.dispatchEvent(new CustomEvent('clawd-push-assistant', { detail: text }))
      }
      // Also persist as a feed item in the background
      createInsightFeedItemRef.current()
    },
    post_meeting_followup_notification_handler: async (_meetingId: string | null) => {
      await invoke('activate_main_window')
      await invoke('close_notification_window')
      window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
      // Show the pending follow-up directly in the ClawdChat window
      const text = getPendingFollowupTextRef.current()
      if (text) {
        window.dispatchEvent(new CustomEvent('clawd-push-assistant', { detail: text }))
      }
      // Also persist as a feed item in the background
      createFollowupFeedItemRef.current()
    },
    suggested_action_notification_handler: async (_meetingId: string | null) => {
      await invoke('activate_main_window')
      await invoke('close_notification_window')
      window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
      // Show the pending insight in chat, then auto-execute the suggested action
      const text = getPendingInsightTextRef.current()
      if (text) {
        window.dispatchEvent(new CustomEvent('clawd-push-assistant', { detail: text }))
      }
      createInsightFeedItemRef.current()
      const actionPrompt = getPendingInsightSuggestedActionRef.current()
      if (actionPrompt) {
        // Small delay to let the assistant message render before sending the action
        setTimeout(() => {
          window.dispatchEvent(new CustomEvent('clawd-send-user', { detail: actionPrompt }))
        }, 500)
      }
    },
    suggested_followup_action_notification_handler: async (_meetingId: string | null) => {
      await invoke('activate_main_window')
      await invoke('close_notification_window')
      window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
      // Show the pending follow-up in chat, then auto-execute the suggested action
      const text = getPendingFollowupTextRef.current()
      if (text) {
        window.dispatchEvent(new CustomEvent('clawd-push-assistant', { detail: text }))
      }
      createFollowupFeedItemRef.current()
      const actionPrompt = getPendingFollowupSuggestedActionRef.current()
      if (actionPrompt) {
        // Small delay to let the assistant message render before sending the action
        setTimeout(() => {
          window.dispatchEvent(new CustomEvent('clawd-send-user', { detail: actionPrompt }))
        }, 500)
      }
    },
    dismiss_notification_handler: async (_meetingId: string | null) => {
      await invoke('close_notification_window')
    },
    mic_take_notes_handler: async (_meetingId: string | null) => {
      await invoke('close_notification_window')
      await startMeetingNotificationRef.current(null, false, true)
    },
  }

  useEffect(() => {
    const unlistenPromise = listen(
      'notification_handler',
      async (event: Event<{ meetingId: string | null; buttonHandler: string }>) => {
        const handler = notificationStrategies[event.payload.buttonHandler]
        if (handler) {
          await handler(event.payload.meetingId)
        } else {
          console.error(`Unknown button handler: ${event.payload.buttonHandler}`)
        }
      },
    )

    // Cleanup listener when component unmounts
    return () => {
      unlistenPromise.then(unlisten => unlisten())
    }
  }, [])

  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: '100%', overflow: 'hidden' }}>
      <UpdateBanner />
      {isAnyRecording ? (
        <div className="meeting-capture-notice meeting-capture-notice--recording">
          <span className="meeting-capture-notice__dot" aria-hidden="true" />
          <span role="status">{captureSafetyWarning
            ? `Recording safety limit: stops in ${Math.ceil(captureSafetyWarning.seconds / 60)} min`
            : isPaused ? 'Recording paused' : 'Recording'}</span>
          {captureSafetyWarning && (
            <button type="button" disabled={continueRecordingPending || finishRecordingPending}
              onClick={() => void keepRecording()}>Keep recording</button>
          )}
          <button type="button" disabled={finishRecordingPending || !activeCaptureId} aria-busy={finishRecordingPending}
            onClick={() => void finishActiveRecording()}>
            <strong>{finishRecordingPending ? 'Stopping…' : 'Stop & generate notes'}</strong>
          </button>
        </div>
      ) : meetingCaptureNotice?.phase === 'ready' && (
        <div className="meeting-capture-notice meeting-capture-notice--ready" role="status" aria-live="polite">
          <span className="meeting-capture-notice__dot" aria-hidden="true" />
          <button type="button" onClick={() => {
            const selected = calendarCaptureItems().find(item => meetingCaptureKey(item) === meetingCaptureNotice.key)
            if (selected) void beginAutomaticMeetingCapture(selected, true)
          }}>
            <strong>Record now</strong>
            {' · '}{meetingCaptureNotice.title}
          </button>
          <button type="button" onClick={() => {
            ignoredMeetingCapturesRef.current.add(meetingCaptureNotice.key)
            setMeetingCaptureNotice(null)
          }}>Skip</button>
        </div>
      )}
      <Snackbar
        anchorOrigin={{ vertical: 'top', horizontal: 'right' }}
        open={!!toastrState.message}
        onClose={handleCloseToastr}
        autoHideDuration={toastrState.autoHideDuration}
      >
        <Alert
          icon={toastrState.icon}
          onClose={handleCloseToastr}
          severity={toastrState.alertType}
          variant="filled"
          sx={{ boxShadow: 3, width: '100%', ...toastrState.style }}
          action={
            toastrState.actionText ? (
              <MUIButton
                size="small"
                onClick={toastrState.actionHandler ? toastrState.actionHandler : handleCloseToastr}
                sx={{ color: 'blue', boxShadow: 0, 'font-weight': '700', textTransform: 'none' }}
              >
                {toastrState.actionText}
              </MUIButton>
            ) : null
          }
        >
          {toastrState.message}
        </Alert>
      </Snackbar>

      <div style={{ flex: 1, minHeight: 0 }}>
        <Routes>
          <Route path="/follow-ups" element={<Navigate to="/home" replace />} />
          <Route path="/onboard" element={<Onboarding updateProfile={auth.updateProfile} />} />
          <Route
            path="/home"
            element={
              <Home
                auth={auth}
                feed={feed}
                automations={automations}
                connections={connections}
                toastrState={toastrState}
                votes={votes}
                googleAuthControls={googleAuthControls}
                handleOpenToastr={handleOpenToastr}
                fetchConnections={fetchConnections}
                deleteConnection={deleteConnectionApi}
                handleError={handleError}
                addToLLMQueue={addToLLMQueue}
                updateAutomation={(automation: any) => updateAutomation(automation.id, automation)}
                setVotes={setVotes}
                llmBar={llmBar}
                handleAutomationPreview={handleAutomationPreview}
                recordingHandlers={recordingHandlers}
                isSignInDialogOpened={isSignInDialogOpened}
                setIsSignInDialogOpened={handleSignInDialogOpenChange}
                reconnectKeys={reconnect}
                isAnyRecording={isAnyRecording}
                refreshEmailAutopilot={refreshEmailAutopilot}
              />
            }
          />
          <Route path="/" element={<Navigate to="/onboard" />} />
        </Routes>
      </div>
    </div>
  )
}

export default App
