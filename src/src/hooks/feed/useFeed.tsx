import { ModelNotConfiguredError } from 'src/utils/exceptions/chat_completion'
import { STATIONARY_ITEMS } from './feedConstants'
import { withNotesTemplateWrite } from 'src/utils/notesGenerationAdmission'
import { canAutomaticallyRecord } from 'src/utils/autoRecordPreference'
import { startCalendarRecordingAction } from 'src/utils/calendarMeetingLink'
import { ReactElement, useCallback, useEffect, useMemo, useRef, useState } from 'react'

import { insertAutomationRun } from 'src/api/automations'
import {
  Connection,
  ConnectionKeys,
  ConnectionStates,
  hasEmailCapability,
} from 'src/api/connections'
import { getEmailThread } from 'src/api/data_source'
import {
  deleteFeedItem,
  deleteMeetingRecording,
  FeedItem,
  getFeedItems,
  insertFeedItemAPI,
  updateFeedItem,
} from 'src/api/feed_items'
import { isRecordingStatus, startRecord } from 'src/api/recording'
import {
  createMessage,
  createThread,
  IThread,
  KNChatMessage,
  Thread,
  ThreadType,
  updateThread,
} from 'src/api/threads'
import { LLMParams, ToastrState } from 'src/App'
import {
  Automation,
  //AutomationDataSources, Commented to fix build errors
  AutomationTrigger,
  convertAutomationDataSourceToConnectionKey,
} from 'src/automations/automation'
import {
  AutopilotActions,
  EmailClassification,
  EmailImportance,
  IEmailAutopilot,
  useEmailAutopilot,
} from 'src/hooks/dataSources/useEmailAutopilot'
import DataFetcher from 'src/utils/data_fetch'
import { emailSyncAccounts, EmailSyncAccount } from 'src/utils/emailCacheState'
import { logError } from 'src/utils/errorHandling'
import KNAnalytics from 'src/utils/KNAnalytics'
import KNDateUtils from 'src/utils/KNDateUtils'
import { PriorityQueue } from 'src/utils/PriorityQueue'
import { HttpError } from 'src/utils/retryUtils'
import { shouldSaveTranscript } from 'src/utils/settings'
import { EmailDocument } from 'src/utils/SourceDocument'

import { SubTabChoices } from 'src/components/organisms/CenterWorkspace'

import { HandleAutomationArgs, IGoogleAuthControls } from '../automation/useAutomations'
import useCalendar, { Meeting } from '../dataSources/useCalendar'

export interface DisplayEmail {
  message: EmailDocument
  classification: EmailClassification | null
  provider: ConnectionKeys.GOOGLE_PROFILE | ConnectionKeys.MICROSOFT_PROFILE
  wasIgnored?: boolean
  wasReplySent?: boolean
  draftedReply?: string
}

const emailProvider = (
  email: EmailDocument,
): ConnectionKeys.GOOGLE_PROFILE | ConnectionKeys.MICROSOFT_PROFILE =>
  email.accountEmail?.toLowerCase().startsWith('microsoft:')
    ? ConnectionKeys.MICROSOFT_PROFILE
    : ConnectionKeys.GOOGLE_PROFILE

const emailAccountAddress = (accountEmail: string): string =>
  accountEmail.toLowerCase().startsWith('microsoft:')
    ? accountEmail.slice('microsoft:'.length)
    : accountEmail

const ignore_actions = [
  AutopilotActions.MARK_AS_READ,
  AutopilotActions.ARCHIVE,
  AutopilotActions.DELETE,
]

const reply_actions = [
  AutopilotActions.SEND_REPLY,
  AutopilotActions.REPLY_ARCHIVE,
  AutopilotActions.REPLY_DELETE,
]

const MAX_RETRIES = 5
export { STATIONARY_ITEMS } from './feedConstants'

const emailThreadKey = (email: EmailDocument): string | undefined =>
  email.threadId
    ? `${(email.accountEmail || 'unknown').toLowerCase()}:${email.threadId}`
    : undefined

const emailMessageKey = (email: EmailDocument): string =>
  `${(email.accountEmail || 'unknown').toLowerCase()}:${email.emailUid}`

const emailAddressesInHeader = (header: string): string[] =>
  header.toLowerCase().match(/[a-z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)+/g) || []

const wasSentByMailboxOwner = (email: EmailDocument, fallbackUserEmail?: string): boolean => {
  const senderAddresses = emailAddressesInHeader(email.sender)
  const mailbox = email.accountEmail
    ? emailAccountAddress(email.accountEmail.trim().toLowerCase())
    : undefined
  const fallback = fallbackUserEmail?.trim().toLowerCase()
  return Boolean(
    (mailbox && senderAddresses.includes(mailbox))
      || (!mailbox && fallback && senderAddresses.includes(fallback)),
  )
}

export interface IFeed {
  updateFeedItemTitle?: (key: string, itemId: number, newTitle: string) => void
  deleteFeedItemFromState?: (itemId: number) => Promise<void>
  deleteRecordingFromState?: (item: FeedItem) => Promise<void>
  emailAccounts?: EmailSyncAccount[]
  emailAutopilotStatus: {
    status:
      | 'idle'
      | 'fetching-emails'
      | 'classifying-emails'
      | 'creating-threads'
      | 'complete'
      | 'error'
      | 'sync-email'
    message?: string
    progress?: { current: number; total: number }
  }
  setEmailAutopilotStatus: React.Dispatch<
    React.SetStateAction<{
      status:
        | 'idle'
        | 'fetching-emails'
        | 'classifying-emails'
        | 'creating-threads'
        | 'complete'
        | 'error'
        | 'sync-email'
      message?: string
      progress?: {
        current: number
        total: number
      }
    }>
  >
  feedContent: Record<string, FeedItem[]>
  meetings: Record<string, Meeting> | undefined
  insertFeedItem: (
    timestamp: number,
    hideFollowUp: boolean,
    title: string,
    mockThread?: boolean,
    automation?: Automation,
  ) => Promise<{
    feedItem: FeedItem
    threadId: number | undefined
  }>
  handleAutomationFeed: (feedItem: FeedItem, automation?: Automation) => void
  insertMessageToFeedItem: (
    feedItem: FeedItem,
    message: string,
    timestamp: Date,
    userEmail: string | undefined,
    documentIds?: number[],
    threadId?: number,
  ) => void
  errorCallback: () => Promise<void>
  handleThreadFollowUpMessage: (text: string, feedItem: FeedItem) => Promise<void>
  isRecentDate: (date: string, showPastDays: boolean, showFutureDates: boolean) => boolean
  selectFeedItem: (key: string, index: number | undefined) => Promise<void>
  currentFeedItem: () => FeedItem | null
  googleAuthControls: IGoogleAuthControls
  unselectFeedItem: () => void
  handleSyncKnapSources: (automation: Automation) => boolean
  subTab: SubTabChoices
  setSubTab: React.Dispatch<React.SetStateAction<SubTabChoices>>
  setIsRecording: (item: FeedItem, isRecording: boolean | undefined) => void
  handleClickRecording: (threadId?: number | null) => Promise<void>
  getRecordingFeedItemTitle: () => string | undefined
  adHocRecordingPhase?: 'idle' | 'starting' | 'failed'
  createNewMeeting: (retryFailed?: boolean) => Promise<
    | {
        feedItemId: number | undefined
        threadId: number
      }
    | undefined
  >
  openCalendarEvent: (meeting: Meeting) => Promise<
    | {
        feedItemId: number | undefined
        threadId: number
      }
    | undefined
  >
  startCalendarMeeting: (item: FeedItem, options?: { openMeetingLink?: boolean; automatic?: boolean }) => Promise<
    | {
        feedItemId: number | undefined
        threadId: number
      }
    | undefined
  >
  attachNotesToCalendarEvent: (feedItemId: number, meeting: Meeting) => Promise<void>
  renameMeeting: (threadId: number, newTitle: string, feedItemId?: number) => Promise<void>
  refreshFeedItems: () => Promise<never[] | undefined>
  runEmailAutopilot: () => Promise<void>
  classifiedEmails: Partial<Record<EmailImportance, DisplayEmail[]>>
  classificationActions: Partial<Record<EmailImportance, EmailAction>>
  updateClassificationActions: (
    classification: EmailImportance,
    actionSide: string,
    action: AutopilotActions,
  ) => void
  takeEmailAction: (
    emailUid: string,
    action: AutopilotActions,
    userProvider: ConnectionKeys.MICROSOFT_PROFILE | ConnectionKeys.GOOGLE_PROFILE,
    draftReply?: string,
    accountEmail?: string,
  ) => void
  createEmailAutoPilot: () => Promise<FeedItem>
  emailAutopilot: IEmailAutopilot
  selectedEmailCategory: EmailImportance | null
  setSelectedEmailCategory: (category: EmailImportance) => void
  loggedEmailAutopilot: boolean
  composedEmailDraft: ComposedEmailDraft | null
  setComposedEmailDraft: (draft: ComposedEmailDraft | null) => void
  createMeetingNotes: (feedItem: FeedItem) => Promise<Thread | undefined>
  currentMeetId: () => number | undefined
  getNextMeetId: () => number | undefined
  setThread: (updatedThread: IThread, feedItemId?: number, isCurrent?: () => boolean) => Promise<boolean>
  selectEmailCategory: () => void
  getTodayKey: () => string
}

export interface EmailAction {
  leftAction: AutopilotActions
  rightAction: AutopilotActions
}

export interface ComposedEmailAttachment {
  filename: string
  mimeType: string
  content: string
  encoding?: 'utf8' | 'base64'
}

export interface ComposedEmailDraft {
  id?: string
  to: string
  cc?: string
  subject: string
  body: string
  threadId?: string
  userEmail?: string
  senderEmail?: string
  userName?: string
  attachments?: ComposedEmailAttachment[]
}

export function useFeed(
  automations: Record<string, Automation>,
  handleErrorContact: (message: string) => void,
  handleAutomation: ({ automation, trigger, run, args }: HandleAutomationArgs) => Promise<boolean>,
  handleError: (error: Error | string) => void,
  addToLLMQueue: (item: LLMParams) => void,
  googleAuthControls: IGoogleAuthControls,
  connections: Record<string, Connection>,
  handleOpenToastr: (
    message: ReactElement,
    alertType: ToastrState['alertType'],
    autoHideDuration?: number,
    icon?: boolean,
    style?: Record<string, string>,
    actionText?: string,
    actionHandler?: () => void,
  ) => void,
  handleSyncStatusToastr: () => void,
  userEmail: string,
  userName?: string,
) {
  const { meetings, syncMeetings, updateMeetingStatuses } = useCalendar()
  const { emailAutopilot } = useEmailAutopilot(addToLLMQueue, userEmail, userName)
  const [feedContent, setFeedContent] = useState<Record<string, FeedItem[]>>({})
  const [selectedFeedItem, setSelectedFeedItem] = useState<FeedItem | null>(null)
  const [recordingFeedItem, setRecordingFeedItem] = useState<FeedItem | null>(null)
  const [subTab, setSubTab] = useState(SubTabChoices.Welcome)
  const [emailAutopilotStatus, setEmailAutopilotStatus] = useState<{
    status:
      | 'idle'
      | 'fetching-emails'
      | 'classifying-emails'
      | 'creating-threads'
      | 'complete'
      | 'error'
      | 'sync-email'
    message?: string
    progress?: { current: number; total: number }
  }>({ status: 'idle' })
  const [classifiedEmails, setClassifiedEmails] = useState<
    Partial<Record<EmailImportance, DisplayEmail[]>>
  >({})
  const emailAutopilotRunRef = useRef<Promise<void> | null>(null)
  const emailAutopilotRerunPendingRef = useRef(false)
  const emailAutopilotCycleMessageKeysRef = useRef(new Set<string>())
  const quickNoteCreationRef = useRef<{ owner: object; pending: ReturnType<IFeed['createNewMeeting']> } | null>(null)
  const adHocOwnerRef = useRef({ email: userEmail })
  if (adHocOwnerRef.current.email !== userEmail) adHocOwnerRef.current = { email: userEmail }
  const failedAdHocRef = useRef<{ owner: object; item: FeedItem; threadId: number } | null>(null)
  const [adHocAttempt, setAdHocAttempt] = useState<{ owner: object; phase: NonNullable<IFeed['adHocRecordingPhase']> } | null>(null)
  const adHocRecordingPhase = adHocAttempt?.owner === adHocOwnerRef.current ? adHocAttempt.phase : 'idle'
  const calendarCreationRef = useRef(new Map<string, Promise<FeedItem>>())
  const calendarItemRef = useRef(new Map<string, FeedItem>())
  const calendarRecordingRef = useRef(new Map<string, ReturnType<IFeed['startCalendarMeeting']>>())
  const feedContentRef = useRef(feedContent)
  feedContentRef.current = feedContent
  const emailAccounts = useMemo(() => emailSyncAccounts(connections), [connections])
  const connectedEmailAccountEmails = useMemo(() => emailAccounts.map(account => account.queryAccount), [emailAccounts])
  const [classificationActions, setClassificationActions] = useState<
    Partial<Record<EmailImportance, EmailAction>>
  >({
    [EmailImportance.IMPORTANT]: {
      leftAction: AutopilotActions.MARK_AS_READ,
      rightAction: AutopilotActions.SEND_REPLY,
    },
    [EmailImportance.IMPORTANT_NO_RESPONSE]: {
      leftAction: AutopilotActions.MARK_AS_READ,
      rightAction: AutopilotActions.SEND_REPLY,
    },
    [EmailImportance.INFORMATIONAL]: {
      leftAction: AutopilotActions.MARK_AS_READ,
      rightAction: AutopilotActions.SEND_REPLY,
    },
    [EmailImportance.MARKETING]: {
      leftAction: AutopilotActions.MARK_AS_READ,
      rightAction: AutopilotActions.SEND_REPLY,
    },
    [EmailImportance.UNCLASSIFIED]: {
      leftAction: AutopilotActions.MARK_AS_READ,
      rightAction: AutopilotActions.SEND_REPLY,
    },
    [EmailImportance.UNIMPORTANT]: {
      leftAction: AutopilotActions.MARK_AS_READ,
      rightAction: AutopilotActions.SEND_REPLY,
    },
  })

  const [emailPriorityQueue] = useState<PriorityQueue<DisplayEmail>>(
    new PriorityQueue<DisplayEmail>(),
  )
  const [isProcessingQueue, setIsProcessingQueue] = useState(false)
  const [selectedEmailCategory, setSelectedEmailCategory] = useState<EmailImportance | null>(
    EmailImportance.IMPORTANT,
  )

  const updateClassificationActions = useCallback(
    (classification: EmailImportance, actionSide: string, action: AutopilotActions) => {
      setClassificationActions(prevState => {
        const newState = { ...prevState }
        if (
          actionSide === 'LEFT' &&
          (action === AutopilotActions.MARK_AS_READ ||
            action === AutopilotActions.ARCHIVE ||
            action === AutopilotActions.DELETE)
        ) {
          if (newState[classification]) {
            newState[classification] = {
              ...newState[classification],
              leftAction: action,
            }
          }
        } else if (
          actionSide === 'RIGHT' &&
          (action === AutopilotActions.SEND_REPLY ||
            action === AutopilotActions.REPLY_ARCHIVE ||
            action === AutopilotActions.REPLY_DELETE)
        ) {
          if (newState[classification]) {
            newState[classification] = {
              ...newState[classification],
              rightAction: action,
            }
          }
        }
        return newState
      })
    },
    [],
  )

  const getTotalClassifiedEmailsCount = (): number => {
    return Object.values(classifiedEmails).reduce((total, emails) => {
      return total + (emails?.length || 0)
    }, 0)
  }

  const processQueueItems = useCallback(
    async (userEmail: string, userName?: string) => {
      if (emailPriorityQueue.isEmpty() || isProcessingQueue) {
        return
      }

      setIsProcessingQueue(true)

      while (!emailPriorityQueue.isEmpty()) {
        const email = emailPriorityQueue.dequeue()
        if (email) {
          // Process the email here — draft replies for IMPORTANT emails
          if (
            email.classification?.classification == 'IMPORTANT_NEEDS_RESPONSE' ||
            email.classification?.classification == 'IMPORTANT_NO_RESPONSE'
          ) {
            const draftedReply = await emailAutopilot.draftEmailReply(
              email.message,
              email.message.accountEmail
                ? emailAccountAddress(email.message.accountEmail)
                : userEmail,
              userName,
            )

            setClassifiedEmails(prevState => {
              const newState = { ...prevState }
              newState['IMPORTANT_NEEDS_RESPONSE'] = newState['IMPORTANT_NEEDS_RESPONSE']?.map(
                emailDisplay => {
                  if (emailDisplay.message.documentId === email.message.documentId) {
                    return { ...emailDisplay, draftedReply }
                  }
                  return emailDisplay
                },
              )
              newState['IMPORTANT_NO_RESPONSE'] = newState['IMPORTANT_NO_RESPONSE']?.map(
                emailDisplay => {
                  if (emailDisplay.message.documentId === email.message.documentId) {
                    return { ...emailDisplay, draftedReply }
                  }
                  return emailDisplay
                },
              )
              return newState
            })
          }
          // Add 50ms delay between processing items
          await new Promise(resolve => setTimeout(resolve, 50))
        }
      }

      setIsProcessingQueue(false)
    },
    [emailPriorityQueue, isProcessingQueue, userEmail, userName],
  )

  useEffect(() => {
    const intervalId = setInterval(() => {
      processQueueItems(userEmail, userName)
    }, 1000)

    return () => clearInterval(intervalId)
  }, [processQueueItems])

  const importancePriority: Record<EmailImportance, number> = {
    IMPORTANT_NEEDS_RESPONSE: 5,
    IMPORTANT_NO_RESPONSE: 4,
    INFORMATIONAL: 3,
    MARKETING: 2,
    UNIMPORTANT: 1,
    UNCLASSIFIED: 0,
  }

  const selectEmailCategory = useCallback(() => {
    const getTabCount = (category: EmailImportance): number => {
      if (!classifiedEmails) return 0

      if (category === EmailImportance.IMPORTANT_NO_RESPONSE) {
        return (
          (classifiedEmails[EmailImportance.IMPORTANT_NO_RESPONSE]?.filter(
            email => !email.wasIgnored && !email.wasReplySent,
          )?.length || 0) +
          (classifiedEmails[EmailImportance.INFORMATIONAL]?.filter(
            email => !email.wasIgnored && !email.wasReplySent,
          )?.length || 0)
        )
      }

      if (category === EmailImportance.MARKETING) {
        return (
          (classifiedEmails[EmailImportance.MARKETING]?.filter(
            email => !email.wasIgnored && !email.wasReplySent,
          )?.length || 0) +
          (classifiedEmails[EmailImportance.UNIMPORTANT]?.filter(
            email => !email.wasIgnored && !email.wasReplySent,
          )?.length || 0)
        )
      }

      return (
        classifiedEmails[category]?.filter(email => !email.wasIgnored && !email.wasReplySent)
          ?.length || 0
      )
    }

    const categoriesToTry = [
      EmailImportance.IMPORTANT,
      EmailImportance.IMPORTANT_NO_RESPONSE,
      EmailImportance.MARKETING,
    ]

    let selectedCategory = categoriesToTry[0]

    for (const category of categoriesToTry) {
      const count = getTabCount(category)
      if (count > 0) {
        selectedCategory = category
        break
      }
    }

    setSelectedEmailCategory(selectedCategory)
  }, [classifiedEmails, setSelectedEmailCategory])

  const selectFeedItem = async (key: string, index: number | undefined) => {
    if (!index) {
      return
    }

    const feedItem = feedContentRef.current[key]?.find(item => item.id === index)
    if (!feedItem) return
    setSelectedFeedItem(feedItem)
    setSubTab(SubTabChoices.Workspace)
    try {
      await createMeetingNotes(feedItem)
      if (
        feedItem.title === 'Email Autopilot' &&
        loggedEmailAutopilot &&
        getTotalClassifiedEmailsCount() <= 0
      ) {
        // When the user explicitly opens Email Autopilot, refresh immediately
        // instead of waiting for the background startup delay.
        runEmailAutopilot()
      }
    } catch (error) {
      console.error(error)
    }
  }

  const meetingNotesInProgress = new Set()

  const createMeetingNotes = async (feedItem: FeedItem) => {
    if (feedItem && feedItem.automation?.name === 'Meeting Prep') {
      if (!feedItem.id || meetingNotesInProgress.has(feedItem.id)) {
        return undefined
      }

      const hasMeetingNotes = feedItem.threads?.some(
        thread => thread.threadType === ThreadType.MEETING_NOTES,
      )

      if (!hasMeetingNotes) {
        try {
          meetingNotesInProgress.add(feedItem.id)

          const newThread = await createThread(
            new Date().getTime(),
            true,
            feedItem.id,
            'Meeting Notes',
            `${feedItem.getTitle()}, ${KNDateUtils.formatStandardDateTime(feedItem.timestamp)}`,
            ThreadType.MEETING_NOTES,
          )

          if (newThread) {
            const thread = {
              id: newThread.id,
              date: newThread.timestamp ? new Date(newThread.timestamp) : undefined,
              hideFollowUp: true,
              messages: [],
              isLoading: true,
              title: newThread.title,
              subtitle: newThread.subtitle,
              threadType: newThread.threadType,
            } as IThread
            insertThreadToFeedItem(feedItem, thread as IThread)
          }
          return newThread
        } finally {
          meetingNotesInProgress.delete(feedItem.id)
        }
      }
    }
    return undefined
  }

  const handleSuccessMessagesClassified = (
    emails: EmailDocument[],
    emailClassification: EmailClassification[],
  ) => {
    setEmailAutopilotStatus(prevState => ({
      ...prevState,
      progress: {
        current: Math.min(
          (prevState.progress?.current || 0) + emails.length,
          prevState.progress?.total ?? emails.length,
        ),
        total: prevState.progress?.total ?? emails.length,
      },
    }))

    const displayEmails = emailClassification
      .map(classification => {
        const email = emails.find(email => email.documentId === classification.documentId)
        const key: EmailImportance = classification.classification
        if (email && key !== null) {
          const displayEmail: DisplayEmail = {
            message: email,
            classification: classification,
            provider: emailProvider(email),
          }
          return displayEmail
        }
        return null
      })
      .filter(value => value)

    setClassifiedEmails(prevState => {
      const newState = { ...prevState }

      const newThreadIds = new Set(
        displayEmails
          .map(email => (email ? emailThreadKey(email.message) : undefined))
          .filter(Boolean),
      )

      const filteredState: Partial<Record<EmailImportance, DisplayEmail[]>> = {}

      Object.keys(newState).forEach(key => {
        const emails = newState[key as EmailImportance]
        if (emails) {
          filteredState[key as EmailImportance] = emails.filter(
            (email: DisplayEmail) => !newThreadIds.has(emailThreadKey(email.message)),
          )
        }
      })

      displayEmails.forEach(displayEmail => {
        if (displayEmail && displayEmail.classification) {
          const key: EmailImportance = displayEmail.classification.classification
          filteredState[key] = [...(filteredState[key] || []), displayEmail]
          // Sort emails by date in descending order
          filteredState[key].sort((a, b) => {
            const dateA = new Date(a.message.date).getTime()
            const dateB = new Date(b.message.date).getTime()
            return dateB - dateA
          })
        }
      })

      return filteredState
    })

    displayEmails.forEach(displayEmail => {
      if (displayEmail && displayEmail.classification) {
        const key: EmailImportance = displayEmail.classification?.classification
        emailPriorityQueue.enqueue(displayEmail, importancePriority[key])
      }
    })
  }

  useEffect(() => {
    if (emailAutopilotStatus.status != 'complete' && emailAutopilotStatus.progress)
      if (emailAutopilotStatus.progress?.total <= emailAutopilotStatus.progress?.current)
        setEmailAutopilotStatus(prev => ({ ...prev, status: 'complete' }))
  }, [emailAutopilotStatus])

  const handleFailMessagesClassified = async (emails: EmailDocument[], retry: number = 0) => {
    if (retry < MAX_RETRIES) {
      await executeClassification(emails, retry + 1)
      return
    }

    setEmailAutopilotStatus(prevState => ({
      ...prevState,
      progress: {
        current: Math.min(
          (prevState.progress?.current || 0) + emails.length,
          prevState.progress?.total ?? emails.length,
        ),
        total: prevState.progress?.total ?? emails.length,
      },
    }))

    setClassifiedEmails(prevState => {
      const newState = { ...prevState }
      const failedMessageKeys = new Set(emails.map(emailMessageKey))
      newState['UNCLASSIFIED'] = [
        ...(newState['UNCLASSIFIED'] || []).filter(
          email => !failedMessageKeys.has(emailMessageKey(email.message)),
        ),
        ...emails.map(message => ({
          message: message,
          classification: null,
          provider: emailProvider(message),
        })),
      ]
      return newState
    })
  }

  const createEmailAutoPilot = async (): Promise<FeedItem> => {
    const feedItemReturn = await insertFeedItemAPI(new Date().getTime(), 'Email Autopilot')
    const feedItem = new FeedItem({
      id: feedItemReturn.id,
      timestamp: new Date(feedItemReturn.timestamp),
      threads: undefined,
      run: undefined,
      isLoading: false,
      title: feedItemReturn.title,
    })

    return feedItem
  }

  const executeClassification = async (batch: EmailDocument[], retry: number = 0) => {
    try {
      await emailAutopilot.classifyEmails(batch, handleSuccessMessagesClassified, emails =>
        handleFailMessagesClassified(emails, retry),
      )
    } catch (error: any) {
      if (error instanceof ModelNotConfiguredError) throw error
      logError(new Error('Could not classify'), {
        additionalInfo: '',
        error: error.toString(),
      })
      await handleFailMessagesClassified(batch, retry)
      console.error('Error classifying emails:', error)
    }
  }

  const updateRecentClassifiedEmails = useCallback(async () => {
    if (!connectedEmailAccountEmails.length) return
    try {
      const dataFetcher = new DataFetcher()

      const allMessages = await dataFetcher.getRecentGmailMessages(
        7,
        5000,
        true,
        connectedEmailAccountEmails,
      )

      if (allMessages.length === 0) {
        return
      }

      // Identify threads where the user has sent a message (i.e. already replied)
      const repliedThreadIds = new Set<string>()
      allMessages.forEach(message => {
        const threadKey = emailThreadKey(message)
        if (wasSentByMailboxOwner(message, userEmail) && threadKey) {
          repliedThreadIds.add(threadKey)
        }
      })

      setClassifiedEmails(prevState => {
        const newState: Partial<Record<EmailImportance, DisplayEmail[]>> = { ...prevState }

        Object.keys(newState).forEach(category => {
          const emailImportanceCategory = category as EmailImportance
          const emails = newState[emailImportanceCategory]
          if (emails) {
            newState[emailImportanceCategory] = emails.map((displayEmail: DisplayEmail) => {
              const updatedMessage = allMessages.find(
                message => message.documentId === displayEmail.message.documentId,
              )
              if (updatedMessage) {
                // Mark as replied if the user has sent a message in the same thread,
                // or fall back to the read/archived/deleted heuristic.
                const userRepliedInThread =
                  updatedMessage.threadId != null &&
                  repliedThreadIds.has(emailThreadKey(updatedMessage) || '')

                return {
                  ...displayEmail,
                  message: updatedMessage,
                  wasReplySent:
                    userRepliedInThread ||
                    !(
                      (updatedMessage.isStarred || !updatedMessage.isRead) &&
                      !updatedMessage.isArchived &&
                      !updatedMessage.isDeleted
                    ),
                }
              }
              return displayEmail
            })
          }
        })

        return newState
      })
    } catch (error) {
      logError(new Error('Error updating emails status'), {
        additionalInfo: '',
        error: error instanceof Error ? error.toString() : String(error),
      })
    }
  }, [classifiedEmails, connectedEmailAccountEmails])

  const runEmailAutopilotOnce = async () => {
    if (!connectedEmailAccountEmails.length) {
      setEmailAutopilotStatus({ status: 'error', message: 'No saved mailbox identity is available. Review Connections in Settings.' })
      return
    }
    const dataFetcher = new DataFetcher()
    // const isSynced = handleSyncSources([AutomationDataSources.GMAIL])
    await updateRecentClassifiedEmails()
    if (emailAutopilotStatus.status === 'classifying-emails') {
      return
    }

    try {
      setEmailAutopilotStatus({ status: 'fetching-emails' })
      // Fetch 7 days so starred / unread emails older than 24h are still
      // picked up.  The unread+starred filter below keeps the set manageable.
      let allMessages = await dataFetcher.getRecentGmailMessages(
        7,
        5000,
        true,
        connectedEmailAccountEmails,
      )

      if (allMessages.length === 0) {
        setEmailAutopilotStatus({ status: 'complete' })
        return
      }

      // Before filtering to unread/starred, capture threads the user already
      // replied to (sent messages are read, so the filter below would drop them).
      const userRepliedThreadIds = new Set<string>()
      allMessages.forEach(message => {
        const threadKey = emailThreadKey(message)
        if (wasSentByMailboxOwner(message, userEmail) && threadKey) {
          userRepliedThreadIds.add(threadKey)
        }
      })

      allMessages = allMessages.filter(
        message => message.isStarred || (!message.isRead && !message.isArchived),
      )

      if (allMessages.length === 0) {
        setEmailAutopilotStatus({ status: 'complete' })
        return
      }

      // Reconsider messages that are new or previously failed classification,
      // while preserving successful classifications and generated drafts.
      // This avoids both a brittle document cursor and repeated LLM work.
      const successfullyClassifiedMessageKeys = new Set(
        Object.entries(classifiedEmails).flatMap(([importance, emails]) =>
          importance === EmailImportance.UNCLASSIFIED
            ? []
            : (emails || [])
                .filter(email => email.classification)
                .map(email => emailMessageKey(email.message)),
        ),
      )
      const messages = allMessages.filter(
        message =>
          !successfullyClassifiedMessageKeys.has(emailMessageKey(message)) &&
          !emailAutopilotCycleMessageKeysRef.current.has(emailMessageKey(message)),
      )

      if (messages.length === 0) {
        setEmailAutopilotStatus({ status: 'complete' })
        return
      }

      const emailThreadsSet = new Set<EmailDocument>()

      for (const message of messages) {
        try {
          const threadResponse = await getEmailThread(message.documentId)
          if (threadResponse && threadResponse.length > 0) {
            threadResponse.forEach(doc => {
              emailThreadsSet.add(doc)
            })
          } else {
            // During early app startup the thread endpoint can deliberately
            // return an empty, deferred response. The candidate already
            // contains the complete synced email, so keep it instead of
            // incorrectly completing Autopilot with an empty inbox.
            emailThreadsSet.add(message)
          }
        } catch (error) {
          logError(
            new Error(`Failed to fetch email thread for document ID ${message.documentId}:`),
            {
              additionalInfo: '',
              error: error instanceof Error ? error.toString() : String(error),
            },
          )
          emailThreadsSet.add(message)
        }
      }

      const allThreadMessages = Array.from(emailThreadsSet)

      // Also check thread messages for user replies (now that the backend
      // returns the full thread instead of only the latest message).
      allThreadMessages.forEach(message => {
        const threadKey = emailThreadKey(message)
        if (wasSentByMailboxOwner(message, userEmail) && threadKey) {
          userRepliedThreadIds.add(threadKey)
        }
      })

      let newMessages = allThreadMessages.filter(
        message =>
          !successfullyClassifiedMessageKeys.has(emailMessageKey(message)) &&
          !wasSentByMailboxOwner(message, userEmail) &&
          !(emailThreadKey(message) && userRepliedThreadIds.has(emailThreadKey(message)!)),
      )

      const uniqueUuids: Record<string, number> = {}

      newMessages = newMessages.reduce((finalEmails, message) => {
        const messageKey = emailMessageKey(message)
        if (uniqueUuids[messageKey] !== undefined) {
          const index = uniqueUuids[messageKey]
          finalEmails[index] = finalEmails[index].date > message.date ? finalEmails[index] : message
        } else {
          const pos = finalEmails.push(message)
          uniqueUuids[messageKey] = pos - 1
        }
        return finalEmails
      }, [] as EmailDocument[])

      if (newMessages.length === 0) {
        setEmailAutopilotStatus({ status: 'complete' })
        return
      }

      newMessages.forEach(message => {
        emailAutopilotCycleMessageKeysRef.current.add(emailMessageKey(message))
      })

      setEmailAutopilotStatus(prevState => ({
        status: 'classifying-emails',
        progress: {
          current: prevState.progress?.current ?? 0,
          total: prevState.progress?.total
            ? prevState.progress?.total + newMessages.length
            : newMessages.length,
        },
      }))

      const BATCH_SIZE = 3
      for (let i = 0; i < newMessages.length; i += BATCH_SIZE) {
        const batch = newMessages.slice(i, i + BATCH_SIZE)
        await executeClassification(batch)

        await new Promise(resolve => setTimeout(resolve, 1000))
      }

      setTimeout(() => {
        setEmailAutopilotStatus(prevState => prevState.status === 'error' ? prevState : ({ ...prevState, status: 'complete' }))
      }, 300000)
    } catch (error) {
      if (error instanceof ModelNotConfiguredError) {
        setEmailAutopilotStatus({
          status: 'error',
          message: 'Email classification stopped because the model is unavailable. Your pending emails and existing classifications have been kept.',
        })
        // Abort the cycle, including any refresh queued while it was running.
        return false
      }
      setEmailAutopilotStatus({ status: 'error', message: 'Could not read synced email. Existing messages have been kept. Try again or review Connections in Settings.' })
      if (error instanceof HttpError) {
        logError(new Error('insertFeedItemAPI or createThread failed'), {
          additionalInfo: 'Error occurred while creating Email Autopilot FeedItem.',
          error: error.message,
        })
        handleErrorContact('Error starting Email Autopilot, please try again later.')
      }
      throw error
    }
  }

  const runEmailAutopilot = async () => {
    if (emailAutopilotRunRef.current) {
      emailAutopilotRerunPendingRef.current = true
      return emailAutopilotRunRef.current
    }
    const run = (async () => {
      try {
        do {
          emailAutopilotRerunPendingRef.current = false
          if (await runEmailAutopilotOnce() === false) break
        } while (emailAutopilotRerunPendingRef.current)
      } finally {
        emailAutopilotCycleMessageKeysRef.current.clear()
      }
    })()
    emailAutopilotRunRef.current = run
    try {
      await run
    } finally {
      if (emailAutopilotRunRef.current === run) {
        emailAutopilotRunRef.current = null
      }
    }
  }

  const unselectFeedItem = () => {
    setSelectedFeedItem(null)
  }

  const currentFeedItem = useCallback(() => {
    return selectedFeedItem
  }, [selectedFeedItem])

  // const handleInsertNewMessagesFeedItem = useCallback(
  //   (feedItem: FeedItem, newMessages: KNChatMessage[], thread?: IThread) => {
  //     const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
  //     if (thread) {
  //       thread.messages = [...thread.messages, ...newMessages]
  //       thread.isLoading = false
  //     }
  //     feedItem.isLoading = false
  //     setFeedContent(prevState => {
  //       return {
  //         ...prevState,
  //         [timelineKey]: feedItem.id
  //           ? KNDateUtils.sortByTimestamp(
  //               [...prevState[timelineKey].filter(item => item.id !== feedItem.id), feedItem],
  //               false,
  //             )
  //           : KNDateUtils.sortByTimestamp([...(prevState[timelineKey] || []), feedItem], false),
  //       }
  //     })
  //   },
  //   [],
  // )

  const sucessHandler = async (
    feedItem: FeedItem,
    userEmail: string,
    userPrompt: string,
    botPrompt: string,
    documents: number[],
    userPromptFacade?: string,
    threadId?: number,
  ) => {
    const runId = feedItem.run?.id
    const updatedFeedItem = await insertAutomationRun({
      automationUuid: feedItem.run?.automationUuid
        ? automations[feedItem.run?.automationUuid].getUuid()
        : 'undefined',
      executionDate: new Date(),
      userEmail,
      userPrompt,
      userPromptFacade,
      botPrompt,
      threadId,
      runId,
      documents,
      feed_item_id: feedItem.id,
    })
    if (updatedFeedItem && updatedFeedItem.threads) {
      updateFeedItemThreads(feedItem, updatedFeedItem.threads)
    }
  }

  const errorCallback = async () => {
    refreshFeedItems()
  }

  const handleAutomationFeed = async (feedItem: FeedItem, automation?: Automation) => {
    setFeedItemIsLoading(feedItem, true)
    try {
      if (automation) {
        handleSyncKnapSources(automation)

        const needsAuth = await handleAutomation({
          automation: automation,
          trigger: AutomationTrigger.CLICK,
          run: feedItem.run,
          args: {
            feedItem,
            errorCallback,
            sucessHandler,
          },
        })

        if (needsAuth) {
          setFeedItemIsLoading(feedItem, false)
          return
        }
      }
    } catch {
      setFeedItemIsLoading(feedItem, false)
    }
  }

  const handleThreadFollowUpMessage = async (
    text: string,
    feedItem: FeedItem,
    documentIds?: number[],
    threadId?: number,
  ) => {
    KNAnalytics.trackEvent('SubmitFollowUpMessage', { threadId })

    if (userEmail === '') {
      throw new Error('User must be logged')
    }
    await insertMessageToFeedItem(feedItem, text, new Date(), userEmail, documentIds, threadId)
    setFeedItemIsLoading(feedItem, true)
    const messageStreamCallback = () => null
    const messageFinishCallback = async (message: string) => {
      try {
        await insertMessageToFeedItem(
          feedItem,
          message,
          new Date(),
          undefined,
          documentIds,
          threadId,
        )
      } catch {
        errorCallback()
      }
    }

    // TODO: add user recovery logic here
    const errorCallbackFollowUp = (error: Error) => {
      errorCallback()
      handleError(error)
    }
    const prompt =
      text + ' Limit your response to 200 characters and use markdown to structure your answer.'
    addToLLMQueue({
      documents: [],
      additionalDocuments: [],
      semanticSearchQuery: undefined,
      prompt: prompt,
      threadId: threadId,
      messageStreamCallback,
      messageFinishCallback,
      errorCallback: errorCallbackFollowUp,
    })
  }

  const insertMessageToFeedItem = async (
    feedItem: FeedItem,
    message: string,
    timestamp: Date,
    userEmail: string | undefined,
    documentIds?: number[],
    threadId?: number,
  ) => {
    const messageKN = {
      user_type: userEmail ? 'user' : 'bot',
      content_type: 'text',
      text: message,
      date: timestamp,
      document_ids: documentIds,
    } as KNChatMessage

    if (threadId) {
      const new_thread = await createMessage(
        messageKN,
        userEmail,
        timestamp.getTime(),
        documentIds,
        threadId,
      )
      if (new_thread) {
        feedItem.threads = feedItem.threads || []
        const existingThreadIndex = feedItem.threads.findIndex(
          thread => thread.id === new_thread.id,
        )
        if (existingThreadIndex !== -1) {
          feedItem.threads[existingThreadIndex] = new_thread
        } else {
          feedItem.threads.push(new_thread)
        }
      }
      feedItem.timestamp = feedItem.timestamp ? feedItem.timestamp : timestamp
      feedItem.isLoading = false

      const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
      setFeedContent(prevState => {
        if (!prevState[timelineKey]) {
          prevState[timelineKey] = []
        }
        prevState[timelineKey] = prevState[timelineKey].map(item =>
          item.id === feedItem.id && !feedItem.run ? feedItem : item,
        )
        return { ...prevState }
      })
    }
  }

  const insertFeedItem = async (
    timestamp: number,
    hideFollowUp: boolean,
    title: string,
    mockThread: boolean = false,
    automation?: Automation,
  ) => {
    try {
      const feedItemReturn = await insertFeedItemAPI(timestamp, title)

      const newThread = await createThread(timestamp, hideFollowUp, feedItemReturn.id)
      let threads = undefined
      if (newThread) {
        threads = [
          {
            id: newThread.id,
            date: newThread.timestamp ? new Date(newThread.timestamp) : undefined,
            hideFollowUp: true,
            messages: [],
            isLoading: true,
            title: newThread.title,
            subtitle: newThread.subtitle,
            threadType: newThread.threadType,
          },
        ] as IThread[]
      }
      const feedItem = new FeedItem({
        id: feedItemReturn.id,
        timestamp: new Date(feedItemReturn.timestamp),
        threads: mockThread
          ? [
              {
                id: 1,
                date: new Date(),
                hideFollowUp: true,
                messages: [],
                isLoading: true,
                threadType: ThreadType.CHAT,
              },
            ]
          : threads,
        run: undefined,
        isLoading: true,
        title: feedItemReturn.title,
        automation: automation,
      })
      const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
      await setFeedContent(prevState => {
        if (!prevState[timelineKey]) {
          prevState[timelineKey] = []
        }
        const existingFeedItem = prevState[timelineKey].find(item => item.id === feedItem.id)
        if (!existingFeedItem) {
          prevState[timelineKey].push(feedItem)
          prevState[timelineKey] = KNDateUtils.sortByTimestamp(prevState[timelineKey])
        }
        return { ...prevState }
      })
      setSelectedFeedItem(feedItem)
      setSubTab(SubTabChoices.Workspace)
      return { feedItem: feedItem, threadId: feedItem.threads?.[0].id }
    } catch (error) {
      if (error instanceof HttpError) {
        logError(new Error('insertFeedItemAPI or createThread failed'), {
          additionalInfo: 'Error occurred while inserting feed item and thread.',
          error: error.message,
        })
      }
      throw error
    }
  }

  const updateFeedItemThreads = useCallback((feedItem: FeedItem, threads: IThread[]) => {
    feedItem.isLoading = false
    feedItem.threads = threads

    const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
    setFeedContent(prevState => {
      prevState[timelineKey] = prevState[timelineKey].map(item =>
        item.id === feedItem.id ? feedItem : item,
      )
      return prevState
    })
  }, [])

  const insertThreadToFeedItem = useCallback((feedItem: FeedItem, newThread: IThread) => {
    feedItem.threads = feedItem.threads ? [...feedItem.threads, newThread] : [newThread]
    feedItem.isLoading = false
    const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
    setFeedContent(prevState => {
      if (!prevState[timelineKey]) {
        prevState[timelineKey] = []
      }
      prevState[timelineKey] = prevState[timelineKey].map(item =>
        item.run && item.id === feedItem.id ? feedItem : item,
      )
      return { ...prevState }
    })
  }, [])

  const refreshFeedItems = async () => {
    try {
      const recordingFeedItems = await isRecordingStatus()
      const fetchedFeedItems = await getFeedItems()
      let hasEmailAutopilot = false
      const groupedFeedItems = fetchedFeedItems.reduce(
        (acc: Record<string, FeedItem[]>, item: FeedItem) => {
          if (item.title == 'Email Autopilot') {
            hasEmailAutopilot = true
            if (STATIONARY_ITEMS in acc) {
              if (!acc[STATIONARY_ITEMS].find(currentItem => item.title == currentItem.title)) {
                acc[STATIONARY_ITEMS].push(item)
              }
            } else {
              acc[STATIONARY_ITEMS] = [item]
            }
          } else {
            const runParams =
              typeof item.run?.runParams === 'string'
                ? JSON.parse(item.run.runParams)
                : item.run?.runParams

            item.isRecording =
              recordingFeedItems &&
              recordingFeedItems.isRecording === true &&
              item.id === recordingFeedItems.feedItemId
                ? true
                : false
            // Look up the calendar event by event_id (meetings is keyed by title_start,
            // so we need to search by value).
            if (runParams?.event_id && meetings) {
              item.calendarEvent = Object.values(meetings).find(m => m.event_id === runParams.event_id)
            }
            // Fallback: match by title + start-minute so feed items without an
            // event_id (e.g. manually created sessions) still surface in Coming Up.
            if (!item.calendarEvent && item.title && item.timestamp && meetings) {
              const startMin = Math.floor(item.timestamp.getTime() / 60000)
              item.calendarEvent = Object.values(meetings).find(
                m => m.title === item.title && Math.floor(m.start / 60) === startMin,
              )
            }

            const timelineKey = KNDateUtils.timelineKeyFromTimestamp(item.timestamp)
            acc[timelineKey] = acc[timelineKey] || []
            acc[timelineKey].push(item)
          }
          return acc
        },
        {},
      )

      Object.keys(groupedFeedItems).forEach(key => {
        groupedFeedItems[key] = KNDateUtils.sortByTimestamp(groupedFeedItems[key])
      })

      // Inject upcoming calendar events that don't already have feed items
      if (meetings) {
        // Collect event_ids AND title_start keys from existing DB feed items so
        // we can skip calendar events that already have a corresponding feed item
        // (handles multi-account calendars where event_ids differ).
        const existingEventIds = new Set<string>()
        const existingMeetingKeys = new Set<string>();
        (Object.values(groupedFeedItems) as any[][]).forEach((items) => {
          items.forEach((item: any) => {
            const rp =
              typeof item.run?.runParams === 'string'
                ? JSON.parse(item.run.runParams)
                : item.run?.runParams
            if (rp?.event_id) {
              existingEventIds.add(String(rp.event_id))
            }
            // Also key by title + start-minute so the same meeting from a
            // different calendar account (different event_id) is still matched
            // even if timestamps differ by a few seconds.
            if (item.title && item.timestamp) {
              const startMin = Math.floor(item.timestamp.getTime() / 60000)
              existingMeetingKeys.add(`${item.title}_${startMin}`)
            }
          })
        })

        const nowSeconds = Date.now() / 1000
        // Keep the feed and sidebar aligned with useCalendar's one-week fetch
        // window. Limiting this to tomorrow made later events look as though
        // connected calendars had failed to sync.
        const endOfUpcomingWindowSeconds = nowSeconds + 7 * 24 * 60 * 60

        const seenMeetingKeys = new Set<string>()
        Object.entries(meetings).forEach(([_id, meeting]) => {
          const meetingKey = `${meeting.title}_${Math.floor(meeting.start / 60)}`
          if (
            meeting.end > nowSeconds &&
            meeting.start <= endOfUpcomingWindowSeconds &&
            !existingEventIds.has(meeting.event_id) &&
            !existingMeetingKeys.has(meetingKey) &&
            !seenMeetingKeys.has(meetingKey)
          ) {
            seenMeetingKeys.add(meetingKey)
            const feedItem = new FeedItem({
              timestamp: new Date(meeting.start * 1000),
              title: meeting.title,
              calendarEvent: meeting,
              isLoading: false,
              isRecording: false,
            })
            const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
            groupedFeedItems[timelineKey] = groupedFeedItems[timelineKey] || []
            groupedFeedItems[timelineKey].push(feedItem)
          }
        })

        // Re-sort any keys that received calendar events
        Object.keys(groupedFeedItems).forEach(key => {
          groupedFeedItems[key] = KNDateUtils.sortByTimestamp(groupedFeedItems[key])
        })
      }

      if (userEmail && !hasEmailAutopilot) {
        const emailAutopilotItem = feed.createEmailAutoPilot()
        groupedFeedItems[STATIONARY_ITEMS] = [emailAutopilotItem]
      }
      setFeedContent(groupedFeedItems)
    } catch (error) {
      if (error instanceof Error) {
        logError(error, {
          additionalInfo: '',
          error: error.message,
        })
      } else {
        logError(new Error('An unknown error occurred while fetching Feed.'), {
          additionalInfo: 'An unknown error occurred while fetching Feed.',
        })
      }
      return []
    }
  }

  const setFeedItemIsLoading = useCallback((feedItem: FeedItem, isLoading: boolean) => {
    const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
    feedItem.isLoading = isLoading
    setFeedContent(prevState => {
      return {
        ...prevState,
        [timelineKey]: feedItem.id
          ? KNDateUtils.sortByTimestamp(
              [...prevState[timelineKey].filter(item => item.id !== feedItem.id), feedItem],
              false,
            )
          : KNDateUtils.sortByTimestamp([...(prevState[timelineKey] || []), feedItem], false),
      }
    })
  }, [])

  const handleAutomationsFeedScheduleService = useCallback(
    async (now: Date) => {
      for (const feedItem of Object.values(feedContent)) {
        const readyRuns = feedItem.filter(item =>
          item.run &&
          !item.run.executionDate &&
          item.run.scheduleDate &&
          item.run.scheduleDate.getTime() < now.getTime() &&
          item.run?.automationUuid
            ? automations[item.run?.automationUuid].getIsActive()
            : false,
        )
        for (const feedItem of readyRuns) {
          // TODO: use handleFutureAutomation in the future,need to understand automationTigger impact
          const automation = feedItem.run?.automationUuid
            ? automations[feedItem.run?.automationUuid]
            : undefined
          const run = feedItem.run
          if (feedItem.run) {
            feedItem.run.executionDate = now
          }
          if (automation) {
            await handleAutomation({
              automation,
              trigger: AutomationTrigger.CADENCE,
              run,
              args: {
                feedItem,
                errorCallback,
                sucessHandler,
              },
            })
          }
        }
      }
    },
    [automations, handleAutomation],
  )

  const getTodayKey = useCallback(() => {
    const feedContentKeys = Object.entries(feedContent).map(([key, value]) => ({
      key,
      timestamp: value[0].timestamp,
    }))

    const todayKey = feedContentKeys
      .filter(item => item.key.includes('Today'))
      .map(item => item.key)
    return todayKey[0] || 'Today'
  }, [feedContent])

  useEffect(() => {
    const initializeFeed = async () => {
      refreshFeedItems()
    }
    initializeFeed()
  }, [automations, meetings])

  const feedContentKeys = Object.entries(feedContent).map(([key, value]) => ({
    key,
    timestamp: value[0].timestamp,
  }))

  const futureDays = feedContentKeys
    .filter(item => {
      if (
        item.key.includes('Today') ||
        item.key.includes('Yesterday') ||
        item.key === 'COMING UP'
      ) {
        return false
      }
      return KNDateUtils.isFutureDay(item.timestamp)
    })
    .map(item => item.key)

  const pastDays = feedContentKeys
    .filter(item => {
      if (
        item.key.includes('Today') ||
        item.key.includes('Yesterday') ||
        item.key.includes('Tomorrow')
      ) {
        return false
      }

      return KNDateUtils.isPastDay(item.timestamp)
    })
    .map(item => item.key)

  const isRecentDate = (date: string, showPastDates: boolean, showFutureDates: boolean) => {
    const recentDates = ['Today', 'Yesterday', 'COMING UP']
    if (showPastDates && showFutureDates) {
      return pastDays.includes(date) || futureDays.includes(date) || recentDates.some(recentDate => date.includes(recentDate))
    } else if (showPastDates) {
      return pastDays.includes(date) || recentDates.some(recentDate => date.includes(recentDate))
    } else if (showFutureDates) {
      return futureDays.includes(date) || recentDates.some(recentDate => date.includes(recentDate))
    }
    return recentDates.includes(date)
  }

  const checkSyncedSources = useCallback(
    (keys: (string | undefined)[]) => {
      const nonSyncedStates = [
        ConnectionStates.SYNCING,
        ConnectionStates.FAILED,
        ConnectionStates.FAILED,
      ]
      for (const key of keys) {
        if (key) {
          const connection = connections[key]
          if (
            nonSyncedStates.some(state => connection !== undefined && state === connection.state)
          ) {
            return false
          }
        }
      }
      return true
    },
    [connections],
  )

  const OpenNotSyncedToast = () => {
    handleOpenToastr(
      <span>Answers may be incomplete as some sources are still syncing.</span>,
      undefined,
      3000,
      false,
      { bgcolor: '#e5e7eb', color: '#3F3F46', 'font-weight': '700' },
      'See status',
      handleSyncStatusToastr,
    )
  }

  const handleSyncKnapSources = (automation: Automation) => {
    const sources = automation.getDataSources()
    const sourcesConnections = sources.map((source: string) =>
      convertAutomationDataSourceToConnectionKey(source),
    )
    const synced = checkSyncedSources(sourcesConnections)

    if (!synced) {
      OpenNotSyncedToast()
      return true
    }

    return false
  }

  // Commented to fix build errors
  // const handleSyncSources = (sources: AutomationDataSources[]) => {
  //   const sourcesConnections = sources.map((source: AutomationDataSources) =>
  //     convertAutomationDataSourceToConnectionKey(source),
  //   )
  //   const synced = checkSyncedSources(sourcesConnections)

  //   if (!synced) {
  //     // OpenNotSyncedToast()
  //     return false
  //   }

  //   return true
  // }

  const setIsRecording = useCallback(
    (feedItem: FeedItem, isRecording: boolean | undefined = undefined) => {
      const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
      // `false` is an explicit stop signal. The old truthiness check treated it
      // as "toggle", turning recording back on after a successful stop.
      feedItem.isRecording = isRecording === undefined ? !feedItem.isRecording : isRecording
      setRecordingFeedItem(feedItem.isRecording ? feedItem : null)
      setFeedContent(prevState => {
        const updatedFeedItems = (prevState[timelineKey] || [feedItem]).map(item => {
          if (item.id === feedItem.id) {
            return feedItem
          }
          return item
        })

        return {
          ...prevState,
          [timelineKey]: updatedFeedItems,
        }
      })
    },
    [],
  )

  const handleClickRecording = async (threadId?: number | null) => {
    // Native Stop carries the backend identity. The renderer's cached recording
    // item may be empty after a reload or a recording started outside this view.
    const matches = (item: FeedItem) => item.threads?.some(thread => thread.id === threadId)
    let activeItem = threadId
      ? Object.values(feedContent).flat().find(matches)
      : recordingFeedItem
    if (!activeItem && threadId) {
      activeItem = (await getFeedItems()).find(matches)
    }
    if (!activeItem) throw new Error('The active recording could not be opened.')
    const item = activeItem
    const key = KNDateUtils.timelineKeyFromTimestamp(item.timestamp)
    setFeedContent(previous => ({
      ...previous,
      [key]: [...(previous[key] || []).filter(entry => entry.id !== item.id), item],
    }))
    setSelectedFeedItem(item)
    setSubTab(SubTabChoices.Workspace)
  }

  const getRecordingFeedItemTitle = () => {
    return recordingFeedItem?.getTitle()
  }

  const startAdHocCapture = async (owner: object, item: FeedItem, threadId: number) => {
    const saveTranscript = await shouldSaveTranscript()
    if (adHocOwnerRef.current !== owner) return false
    await startRecord(threadId, item.id, 0, saveTranscript)
    // Native success follows microphone readiness; do not optimistically mark it.
    if (adHocOwnerRef.current !== owner) return false
    setIsRecording(item, true)
    return true
  }

  const createNewMeetingOnce = async (owner: object, retryFailed = false) => {
    const retry = retryFailed && failedAdHocRef.current?.owner === owner ? failedAdHocRef.current : null
    failedAdHocRef.current = null
    if (retry) {
      if (adHocOwnerRef.current !== owner) return
      setSelectedFeedItem(retry.item)
      setSubTab(SubTabChoices.Workspace)
      try {
        if (!await startAdHocCapture(owner, retry.item, retry.threadId)) return
        return { threadId: retry.threadId, feedItemId: retry.item.id }
      } catch {
        if (adHocOwnerRef.current === owner) failedAdHocRef.current = retry
        return
      }
    }
    try {
      const startedAt = new Date()
      const recordingTitle = `Recording · ${startedAt.toLocaleString(undefined, {
        month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit',
      })}`
      const feedItemReturn = await insertFeedItemAPI(startedAt.getTime(), recordingTitle)
      if (adHocOwnerRef.current !== owner) return
      const newThread = await createThread(
        startedAt.getTime(),
        true,
        feedItemReturn.id,
        '',
        recordingTitle,
        ThreadType.MEETING_NOTES,
      )
      if (adHocOwnerRef.current !== owner) return
      if (newThread) {
        const thread = {
          id: newThread.id,
          date: newThread.timestamp ? new Date(newThread.timestamp) : undefined,
          hideFollowUp: true,
          messages: [],
          isLoading: true,
          title: newThread.title,
          subtitle: newThread.subtitle,
          threadType: newThread.threadType,
        } as IThread
        const feedItem = new FeedItem({
          id: feedItemReturn.id,
          timestamp: new Date(feedItemReturn.timestamp),
          threads: [thread],
          run: undefined,
          isLoading: false,
          title: feedItemReturn.title,
        })
        const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
        setFeedContent(prevState => {
          if (!prevState[timelineKey]) {
            prevState[timelineKey] = []
          }
          const existingFeedItem = prevState[timelineKey].find(item => item.id === feedItem.id)
          if (!existingFeedItem) {
            prevState[timelineKey].push(feedItem)
            prevState[timelineKey] = KNDateUtils.sortByTimestamp(prevState[timelineKey])
          }
          return { ...prevState }
        })

        setSelectedFeedItem(feedItem)
        setSubTab(SubTabChoices.Workspace)

        try {
          if (!await startAdHocCapture(owner, feedItem, thread.id)) return
        } catch (recordErr: any) {
          if (adHocOwnerRef.current !== owner) return
          failedAdHocRef.current = { owner, item: feedItem, threadId: thread.id }
          // Recording failed (permissions, no audio device, etc.) but the meeting
          // was still created — user can type notes manually.
          logError(new Error('Failed to start recording for ad-hoc meeting'), {
            additionalInfo: recordErr.message || String(recordErr),
            error: recordErr.message || String(recordErr),
          })
          handleErrorContact(
            'Could not start recording. Check microphone permissions or your input device, then use Retry recording.',
          )
          return
        }

        return { threadId: thread.id, feedItemId: feedItem.id }
      }
    } catch (error) {
      const errMsg = error instanceof Error ? error.message : String(error)
      logError(new Error('insertFeedItemAPI or createThread failed'), {
        additionalInfo: 'Error occurred while creating new meeting.',
        error: errMsg,
      })
      handleErrorContact('Error creating new meeting, please try again later.')
      throw error
    }
  }

  // A double click (or a tray and sidebar action arriving together) must not
  // leave an unrecorded duplicate beside the recording that actually started.
  const createNewMeeting: IFeed['createNewMeeting'] = (retryFailed = false) => {
    const owner = adHocOwnerRef.current
    const current = quickNoteCreationRef.current
    if (current) return current.owner === owner ? current.pending : Promise.resolve(undefined)
    setAdHocAttempt({ owner, phase: 'starting' })
    const pending = createNewMeetingOnce(owner, retryFailed)
    quickNoteCreationRef.current = { owner, pending }
    const clear = (started: boolean) => {
      if (quickNoteCreationRef.current?.pending === pending) quickNoteCreationRef.current = null
      if (adHocOwnerRef.current === owner) setAdHocAttempt({ owner, phase: started ? 'idle' : 'failed' })
    }
    void pending.then(result => clear(Boolean(result)), () => clear(false))
    return pending
  }

  const ensureCalendarFeedItem = (meeting: Meeting): Promise<FeedItem> => {
    const key = `${meeting.calendar_account_email}|${meeting.event_id}`
    const existing = Object.values(feedContentRef.current).flat().find(item =>
      item.id != null && item.threads?.some(t => t.threadType === ThreadType.MEETING_NOTES) &&
      (item.calendarEvent?.event_id === meeting.event_id ||
        (item.title === meeting.title && Math.abs(item.timestamp.getTime() - meeting.start * 1000) < 60000)),
    ) || calendarItemRef.current.get(key)
    if (existing) return Promise.resolve(existing)
    const pending = calendarCreationRef.current.get(key)
    if (pending) return pending

    const creation = (async () => {
      const title = meeting.title || 'Untitled Meeting'
      const feedItemReturn = await insertFeedItemAPI(meeting.start * 1000, title)
      const newThread = await createThread(
        meeting.start * 1000, true, feedItemReturn.id, '', title, ThreadType.MEETING_NOTES,
      )
      if (!newThread) throw new Error('Could not create meeting notes thread')
      const thread = {
        id: newThread.id,
        date: newThread.timestamp ? new Date(newThread.timestamp) : undefined,
        hideFollowUp: true,
        messages: [],
        isLoading: true,
        title: newThread.title,
        subtitle: newThread.subtitle,
        threadType: newThread.threadType,
      } as IThread
      const feedItem = new FeedItem({
        id: feedItemReturn.id,
        timestamp: new Date(feedItemReturn.timestamp),
        threads: [thread],
        run: undefined,
        isLoading: false,
        title: feedItemReturn.title,
        calendarEvent: meeting,
      })
      calendarItemRef.current.set(key, feedItem)
      const timelineKey = KNDateUtils.timelineKeyFromTimestamp(feedItem.timestamp)
      setFeedContent(prevState => ({
        ...prevState,
        [timelineKey]: KNDateUtils.sortByTimestamp([
          ...(prevState[timelineKey] || []).filter(item =>
            !(item.calendarEvent?.event_id === meeting.event_id && !item.id) &&
            item.id !== feedItem.id,
          ),
          feedItem,
        ]),
      }))
      return feedItem
    })()
    calendarCreationRef.current.set(key, creation)
    const clear = () => calendarCreationRef.current.delete(key)
    creation.then(clear, clear)
    return creation
  }

  const openCalendarEvent = async (meeting: Meeting) => {
    try {
      const feedItem = await ensureCalendarFeedItem(meeting)
      const thread = feedItem.threads?.find(t => t.threadType === ThreadType.MEETING_NOTES)
      if (!thread) return
      setSelectedFeedItem(feedItem)
      setSubTab(SubTabChoices.Workspace)
      return { threadId: thread.id, feedItemId: feedItem.id }
    } catch (error) {
      logError(new Error('openCalendarEvent failed'), {
        additionalInfo: 'Error occurred while opening calendar event.',
        error: error instanceof Error ? error.message : String(error),
      })
      handleErrorContact('Error opening meeting, please try again later.')
      throw error
    }
  }

  const startCalendarMeetingOnce = async (item: FeedItem, automatic = false) => {
    const saveTranscript = await shouldSaveTranscript()
    const parseNumericEventId = (value: unknown): number => {
      if (typeof value === 'number' && Number.isFinite(value)) return value
      if (typeof value === 'string') {
        const parsed = Number.parseInt(value, 10)
        if (Number.isFinite(parsed)) return parsed
      }
      return 0
    }
    const runtimeEventId = (() => {
      if (item.run?.runParams) {
        try {
          const parsed = JSON.parse(item.run.runParams as string)
          if (typeof parsed?.event_id === 'number') return parsed.event_id
        } catch {
          // Fall through to the attached calendar event ID below.
        }
      }

      return parseNumericEventId(item.calendarEvent?.id)
    })()

    if (item.id != null) {
      // Calendar feed entries can already exist with only a prep thread (or
      // no threads). Recording must open a notes thread, never the first thread.
      let thread = item.threads?.find(t => t.threadType === ThreadType.MEETING_NOTES)
      if (!thread) {
        const created = await createThread(
          item.timestamp.getTime(), true, item.id, 'Meeting Notes',
          item.getTitle(), ThreadType.MEETING_NOTES,
        ).catch(error => {
          logError(new Error('Could not create calendar meeting notes'), { error })
          return undefined
        })
        if (!created) {
          handleErrorContact('Could not open meeting notes. Please try Start now again.')
          throw new Error('Could not create meeting notes thread')
        }
        thread = {
          id: created.id, date: created.timestamp ? new Date(created.timestamp) : undefined,
          hideFollowUp: true, messages: [], isLoading: false,
          title: created.title, subtitle: created.subtitle, threadType: created.threadType,
        } as IThread
      }
      const recordingItem = new FeedItem({
        ...item,
        threads: [...(item.threads || []).filter(t => t.id !== thread!.id), thread],
      })
      const timelineKey = KNDateUtils.timelineKeyFromTimestamp(item.timestamp)
      setFeedContent(previous => ({
        ...previous,
        [timelineKey]: KNDateUtils.sortByTimestamp([
          ...(previous[timelineKey] || []).filter(existing => existing.id !== item.id), recordingItem,
        ]),
      }))
      // Select the hydrated item directly; a previous render's feed snapshot
      // may not contain it or the newly created notes thread yet.
      setSelectedFeedItem(recordingItem)
      setSubTab(SubTabChoices.Workspace)
      try {
        if (automatic && !await canAutomaticallyRecord()) return undefined
        await startRecord(thread.id, item.id, runtimeEventId, saveTranscript)
        setIsRecording(recordingItem, true)
      } catch (recordErr: any) {
        logError(new Error('Failed to start recording for calendar meeting'), {
          additionalInfo: recordErr.message || String(recordErr),
          error: recordErr.message || String(recordErr),
        })
        handleErrorContact(
          'Could not start recording. Check audio permissions in System Settings and try again. You can still type notes manually.',
        )
        return undefined
      }
      return { threadId: thread.id, feedItemId: item.id }
    }

    if (!item.calendarEvent) return
    const meeting = item.calendarEvent
    try {
      const feedItem = await ensureCalendarFeedItem(meeting)
      const thread = feedItem.threads?.find(t => t.threadType === ThreadType.MEETING_NOTES)
      if (!thread) return
      // setFeedContent is asynchronous; selecting through the old render's
      // feedContent snapshot would fail for a freshly created item.
      setSelectedFeedItem(feedItem)
      setSubTab(SubTabChoices.Workspace)
      try {
        if (automatic && !await canAutomaticallyRecord()) return undefined
        await startRecord(
          thread.id,
          feedItem.id,
          parseNumericEventId(meeting.id),
          saveTranscript,
        )
        setIsRecording(feedItem, true)
      } catch (recordErr: any) {
        logError(new Error('Failed to start recording for calendar meeting'), {
          additionalInfo: recordErr.message || String(recordErr),
          error: recordErr.message || String(recordErr),
        })
        handleErrorContact(
          'Could not start recording. Check audio permissions in System Settings and try again. You can still type notes manually.',
        )
        return undefined
      }
      return { threadId: thread.id, feedItemId: feedItem.id }
    } catch (error) {
      const errMsg = error instanceof Error ? error.message : String(error)
      logError(new Error('startCalendarMeeting failed'), {
        additionalInfo: 'Error occurred while starting calendar meeting.',
        error: errMsg,
      })
      handleErrorContact('Error starting meeting, please try again later.')
      throw error
    }
  }

  const startCalendarMeeting: IFeed['startCalendarMeeting'] = (item, options) => {
    const key = item.calendarEvent
      ? `${item.calendarEvent.calendar_account_email}|${item.calendarEvent.event_id}`
      : `feed:${item.id}`
    const pending = calendarRecordingRef.current.get(key)
    if (pending) return options?.openMeetingLink
      ? startCalendarRecordingAction(item.getCalendarEvent(), () => pending)
      : pending
    const recording = options?.openMeetingLink
      ? startCalendarRecordingAction(item.getCalendarEvent(), () => startCalendarMeetingOnce(item, options?.automatic))
      : startCalendarMeetingOnce(item, options?.automatic)
    calendarRecordingRef.current.set(key, recording)
    const clear = () => calendarRecordingRef.current.delete(key)
    recording.then(clear, clear)
    return recording
  }

  const attachNotesToCalendarEvent = async (feedItemId: number, meeting: Meeting) => {
    for (const [timelineKey, feedItems] of Object.entries(feedContent)) {
      const feedItem = feedItems.find(fi => fi.id === feedItemId)
      if (!feedItem) continue

      const newTitle = meeting.title || feedItem.title
      const updatedThreads = feedItem.threads?.map(t => ({ ...t, subtitle: newTitle }))
      const updatedFeedItem = new FeedItem({
        ...feedItem,
        title: newTitle,
        threads: updatedThreads,
        calendarEvent: meeting,
      })

      try {
        await updateFeedItem(feedItemId, updatedFeedItem)
        if (updatedThreads?.[0]) {
          await updateThread(updatedThreads[0].id, updatedThreads[0] as IThread)
        }
      } catch (err) {
        logError(err instanceof Error ? err : new Error(String(err)), {
          additionalInfo: 'attachNotesToCalendarEvent: failed to persist changes',
          error: String(err),
        })
      }

      setFeedContent(prevState => {
        const updated = { ...prevState }
        // Replace the feed item with the updated (now-linked) version.
        updated[timelineKey] = feedItems.map(fi =>
          fi.id === feedItemId ? updatedFeedItem : fi,
        )
        // Remove the calendar-only placeholder for this meeting from every
        // timeline bucket. The placeholder has no DB id and carries the same
        // event_id as the meeting being attached.
        for (const key of Object.keys(updated)) {
          updated[key] = updated[key].filter(
            fi => !(fi.calendarEvent?.event_id === meeting.event_id && !fi.id),
          )
        }
        return updated
      })
      setSelectedFeedItem(updatedFeedItem)
      return
    }
  }

  const renameMeeting = async (threadId: number, newTitle: string, feedItemId?: number) => {
    if (!feedItemId) return

    try {
      let updatedFeedItem: FeedItem | undefined
      let updatedThread: IThread | undefined

      for (const feedItems of Object.values(feedContent)) {
        const selectedFeedItem = feedItems.find(item => item.id === feedItemId)
        if (selectedFeedItem) {
          const updatedThreads = selectedFeedItem.threads?.map(thread => {
            if (thread.id === threadId) {
              updatedThread = { ...thread, subtitle: newTitle }
              return { ...thread, subtitle: newTitle }
            }
            return thread
          })
          updatedFeedItem = new FeedItem({
            ...selectedFeedItem,
            title: newTitle,
            threads: updatedThreads,
          })
          break
        }
      }

      await updateFeedItem(feedItemId, updatedFeedItem!)
      await updateThread(threadId, updatedThread!)

      setFeedContent(prevState => {
        const updatedState = { ...prevState }

        for (const [timelineKey, feedItems] of Object.entries(prevState)) {
          updatedState[timelineKey] = feedItems.map(feedItem => {
            if (feedItem.id !== feedItemId) return feedItem

            const updatedThreads = feedItem.threads?.map(thread => {
              if (thread.id === threadId && updatedThread) {
                return updatedThread
              }
              return thread
            })

            return new FeedItem({
              ...feedItem,
              title: newTitle,
              threads: updatedThreads,
            })
          })
        }

        return updatedState
      })
    } catch (error) {
      if (error instanceof HttpError) {
        logError(new Error('updateFeedItem or updateThread failed'), {
          additionalInfo: 'Error occurred while updating meeting name.',
          error: 'updateFeedItem or updateThread failed',
        })
        handleErrorContact('Error updating meeting name, please try again.')
      }
    }
  }

  const setThread = async (
    updatedThread: IThread,
    feedItemId?: number,
    isCurrent = () => true,
  ): Promise<boolean> => {
    if (!updatedThread || !updatedThread.id || !feedItemId) {
      return false
    }

    try {
      return await withNotesTemplateWrite(updatedThread.id, async () => {
        if (!isCurrent()) return false
        const saved = await updateThread(updatedThread.id, updatedThread)
        if (!saved || !isCurrent()) return false
        const replaceThread = (feedItem: FeedItem): FeedItem => {
          if (
            feedItem.id !== feedItemId ||
            !feedItem.threads?.some(thread => thread.id === updatedThread.id)
          ) {
            return feedItem
          }
          return Object.assign(Object.create(Object.getPrototypeOf(feedItem)) as FeedItem, feedItem, {
            threads: feedItem.threads.map(thread =>
              thread.id === updatedThread.id ? updatedThread : thread,
            ),
          })
        }
        setFeedContent(prevState => {
          if (!isCurrent()) return prevState
          const updatedState = { ...prevState }

          for (const [timelineKey, feedItems] of Object.entries(prevState)) {
            updatedState[timelineKey] = feedItems.map(replaceThread)
          }
          return updatedState
        })

        setSelectedFeedItem(previous =>
          isCurrent() && previous ? replaceThread(previous) : previous,
        )
        return true
      })
    } catch (error) {
      if (error instanceof HttpError) {
        logError(new Error('setThread failed'), {
          additionalInfo: 'Error occurred while updating Thread.',
          error: 'setThread failed',
        })
        handleErrorContact('Error updating Thread, please try again.')
      }
      return false
    }
  }
  const updateFeedItemTitle = useCallback(
    async (_key: string, itemId: number, newTitle: string) => {
      if (itemId === undefined || itemId < 0) return

      try {
        let targetFeedItem: FeedItem | undefined

        for (const feedItems of Object.values(feedContent)) {
          const foundItem = feedItems.find(item => item.id === itemId)
          if (foundItem) {
            targetFeedItem = foundItem
            break
          }
        }

        if (!targetFeedItem) {
          console.error(`Feed item with ID ${itemId} not found`)
          return
        }

        const threadId =
          targetFeedItem.threads && targetFeedItem.threads.length > 0
            ? targetFeedItem.threads[0].id
            : undefined

        if (threadId) {
          await renameMeeting(threadId, newTitle, itemId)
        } else {
          const updatedFeedItem = new FeedItem({
            ...targetFeedItem,
            title: newTitle,
          })

          await updateFeedItem(itemId, updatedFeedItem)

          setFeedContent(prevState => {
            const newState = { ...prevState }

            for (const timelineKey of Object.keys(newState)) {
              const itemIndex = newState[timelineKey].findIndex(item => item.id === itemId)

              if (itemIndex !== -1) {
                newState[timelineKey] = [
                  ...newState[timelineKey].slice(0, itemIndex),
                  updatedFeedItem,
                  ...newState[timelineKey].slice(itemIndex + 1),
                ]
                break
              }
            }

            return newState
          })
        }
      } catch (error) {
        console.error('Error updating feed item title:', error)
        if (error instanceof HttpError) {
          logError(new Error('Error updating feed item title'), {
            additionalInfo: 'Error occurred while updating feed item title.',
            error: error.message,
          })
          handleErrorContact('Error updating title, please try again.')
        }
      }
    },
    [feedContent, setFeedContent, renameMeeting],
  )

  const deleteFeedItemFromState = useCallback(
    async (itemId: number) => {
      try {
        await deleteFeedItem(itemId)

        for (const [key, item] of calendarItemRef.current) {
          if (item.id === itemId) calendarItemRef.current.delete(key)
        }

        setFeedContent(prevState => {
          const newState = { ...prevState }

          for (const key of Object.keys(newState)) {
            newState[key] = newState[key].filter(item => item.id !== itemId)
          }

          return newState
        })
      } catch (error) {
        logError(new Error('Failed to delete item.'), {
          additionalInfo: '',
          error: error instanceof Error ? error.toString() : String(error),
        })
        handleErrorContact('Error deleting item, please try again.')
      }
    },
    [setFeedContent, handleErrorContact],
  )

  const deleteRecordingFromState = useCallback(
    async (item: FeedItem) => {
      if (item.id == null) throw new Error('Recording is missing its local identifier')
      try {
        const deleted = await deleteMeetingRecording(item.id)
        const threadIds = new Set([
          ...deleted.threadIds,
          ...(item.threads || []).map(thread => thread.id),
        ])
        threadIds.forEach(threadId => {
          localStorage.removeItem(`moltbot_chat_history:meeting:${threadId}`)
        })

        for (const [key, cachedItem] of calendarItemRef.current) {
          if (cachedItem.id === item.id) calendarItemRef.current.delete(key)
        }
        if (selectedFeedItem?.id === item.id) setSelectedFeedItem(null)
        setFeedContent(prevState => {
          const newState = { ...prevState }
          for (const key of Object.keys(newState)) {
            newState[key] = newState[key].filter(feedItem => feedItem.id !== item.id)
          }
          return newState
        })

        if (deleted.fileCleanupWarnings.length > 0) {
          console.warn('Recording note deleted with transcript cleanup warnings', deleted.fileCleanupWarnings)
        }
      } catch (error) {
        logError(new Error('Failed to permanently delete recording.'), {
          additionalInfo: `Recording ${item.id}`,
          error: error instanceof Error ? error.toString() : String(error),
        })
        handleErrorContact(error instanceof Error ? error.message : 'Error deleting recording')
        throw error
      }
    },
    [handleErrorContact, selectedFeedItem?.id, setFeedContent],
  )

  const takeEmailAction = (
    emailUid: string,
    action: AutopilotActions,
    userProvider: ConnectionKeys.GOOGLE_PROFILE | ConnectionKeys.MICROSOFT_PROFILE,
    draftedReply?: string,
    accountEmail?: string,
  ) => {
    setClassifiedEmails(prevState => {
      const newState = { ...prevState }
      let actionHandled = false

      // Search through all importance categories
      Object.keys(newState).forEach(importance => {
        if (actionHandled) return
        const emails = newState[importance as EmailImportance]
        if (!emails) return

        // Gmail message IDs are only unique inside a mailbox. Match both the
        // message and its connected account so an action cannot affect another
        // mailbox that happens to expose the same ID.
        const normalizedAccount = (accountEmail || userEmail).trim().toLowerCase()
        const emailIndex = emails.findIndex(
          email =>
            email.message.emailUid === emailUid &&
            (email.message.accountEmail || userEmail).trim().toLowerCase() === normalizedAccount,
        )

        if (emailIndex !== -1) {
          actionHandled = true
          const updatedEmail = { ...emails[emailIndex] }
          const dataFetcher = new DataFetcher()
          const actionOwnerEmail =
            userProvider === ConnectionKeys.MICROSOFT_PROFILE
              ? emailAccountAddress(updatedEmail.message.accountEmail || userEmail)
              : userEmail
          if (ignore_actions.includes(action)) {
            updatedEmail.wasIgnored = true
            dataFetcher
              .postMarkEmailRead(
                actionOwnerEmail,
                emailUid,
                userProvider,
                action,
                updatedEmail.message.accountEmail,
              )
              .catch(error => {
                console.error('Fail to mark email as read ', error)
              })
          } else if (reply_actions.includes(action)) {
            updatedEmail.wasReplySent = true
            dataFetcher
              .postMarkEmailRead(
                actionOwnerEmail,
                emailUid,
                userProvider,
                action,
                updatedEmail.message.accountEmail,
              )
              .catch(error => {
                console.error('Fail to mark email as read ', error)
              })
          } else if (action === 'GENERATE_DRAFT_REPLY' && draftedReply) {
            updatedEmail.draftedReply = draftedReply
          }

          emails[emailIndex] = updatedEmail
        }
      })

      return newState
    })
  }

  const getNextMeetId = useCallback(() => {
    const now = new Date().getTime()
    const allItems = Object.values(feedContent)
      .flat()
      .sort((a, b) => a.timestamp.getTime() - b.timestamp.getTime())

    const nextItem = allItems.find(item => {
      return item.timestamp.getTime() > now
    })

    return nextItem?.id
  }, [feedContent])

  const currentMeetId = useCallback(() => {
    const now = new Date().getTime()

    const allItems = Object.values(feedContent)
      .flat()
      .sort((a, b) => a.timestamp.getTime() - b.timestamp.getTime())

    const currentItems = allItems
      .filter(item => item.timestamp.getTime() <= now)
      .sort((a, b) => b.timestamp.getTime() - a.timestamp.getTime())

    const currentItem = currentItems[0]
    if (!currentItem?.calendarEvent) {
      return undefined
    }

    const startTime = currentItem.calendarEvent.start * 1000
    const endTime = currentItem.calendarEvent.end * 1000
    const isEventInProgress = now >= startTime && now <= endTime

    return isEventInProgress ? currentItem.id : undefined
  }, [feedContent])

  const loggedEmailAutopilot = useMemo(() => {
    return hasEmailCapability(connections)
  }, [connections])

  const [composedEmailDraft, setComposedEmailDraftState] = useState<ComposedEmailDraft | null>(null)
  const setComposedEmailDraft = useCallback((draft: ComposedEmailDraft | null) => {
    setComposedEmailDraftState(draft ? { ...draft, id: draft.id || `draft-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}` } : null)
  }, [])

  const feed: IFeed = {
    feedContent,
    meetings,
    insertFeedItem,
    handleAutomationFeed,
    insertMessageToFeedItem,
    errorCallback,
    handleThreadFollowUpMessage,
    isRecentDate,
    selectFeedItem,
    currentFeedItem,
    googleAuthControls,
    unselectFeedItem,
    handleSyncKnapSources,
    subTab,
    setSubTab,
    setIsRecording,
    handleClickRecording,
    getRecordingFeedItemTitle,
    adHocRecordingPhase,
    createNewMeeting,
    openCalendarEvent,
    startCalendarMeeting,
    attachNotesToCalendarEvent,
    renameMeeting,
    refreshFeedItems,
    runEmailAutopilot,
    createEmailAutoPilot,
    classifiedEmails,
    classificationActions,
    updateClassificationActions,
    emailAutopilotStatus,
    emailAccounts,
    setEmailAutopilotStatus,
    takeEmailAction,
    emailAutopilot,
    selectedEmailCategory,
    setSelectedEmailCategory,
    loggedEmailAutopilot,
    composedEmailDraft,
    setComposedEmailDraft,
    createMeetingNotes,
    currentMeetId,
    getNextMeetId,
    updateFeedItemTitle,
    deleteFeedItemFromState,
    deleteRecordingFromState,
    setThread,
    selectEmailCategory,
    getTodayKey,
  }

  return {
    feed,
    meetings,
    syncMeetings,
    handleAutomationsFeedScheduleService,
    updateMeetingStatuses,
  }
}
