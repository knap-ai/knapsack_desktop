import { useSearchResultInteraction } from './useSearchResultInteraction'
import { workspaceDisplayName } from 'src/utils/relationshipTimeline'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'

import dayjs from 'dayjs'
import {
  createTeamAgent,
  createTeamGroup,
  getPrimaryScout,
  saveTeamGroups,
  saveTeamRoster,
  nextCustomAgentBrowserProfile,
  TeamAgent,
  TeamGroup,
} from 'src/agents/teamRoster'
import HeaderRecording from 'src/components/molecules/HeaderRecording'
import UpcomingCalendarEvents from './UpcomingCalendarEvents'
import { Connection, hasCalendarCapability } from 'src/api/connections'
import { FeedItem } from 'src/api/feed_items'
import { isRecordingStatus } from 'src/api/recording'
import { ThreadType } from 'src/api/threads'
import { Workspace } from 'src/api/workspaces'
import { useScopedLibrarySearch } from './useScopedLibrarySearch'
import type { IFeed } from 'src/hooks/feed/useFeed'
import { STATIONARY_ITEMS } from 'src/hooks/feed/feedConstants'
import KNDateUtils from 'src/utils/KNDateUtils'

import { RecordingContextProps } from 'src/components/organisms/MeetingNotesMode/RecordingContext'
import { TabChoices } from 'src/components/TabBar'


import MeetingChatAvailableButton, {
  findStoredMeetingChatThreadId,
} from './MeetingChatAvailableButton'

import './style.scss'

interface NotetakerSidebarProps {
  feed: IFeed
  connections: Record<string, Connection>
  currentTab: TabChoices
  onTabChange: (tab: TabChoices, subView?: 'meetings' | 'chat') => void
  onQuickNote: () => void
  recordingActionLabel?: string
  recordingActionPending?: boolean
  recordingActionFailed?: boolean
  activeRecordingThreadId?: number | null
  activeCaptureId?: string | null
  recordingPaused?: boolean
  isAnyRecording?: boolean
  onConnectCalendar: () => void
  onMeetingSelect?: () => void
  onMeetingChatSelect?: (threadId: number) => void
  activeView?: 'home' | 'chat'
  onLibraryWorkspaceOpen?: (ws: Workspace) => void
  recordingHandlers?: RecordingContextProps
  teamAgents?: TeamAgent[]
  teamGroups?: TeamGroup[]
  activeAgentId?: string | null
  activeGroupId?: string | null
  onAgentSelect?: (agent: TeamAgent) => void
  onAgentRemove?: (agent: TeamAgent) => void
  onGroupSelect?: (group: TeamGroup) => void
  onTeamChatSelect?: () => void
  unreadChatIds?: Set<string>
}

type TeamComposerMode = 'agent' | 'group'

const TEAM_EMOJI_OPTIONS = [
  '🤖', '🧠', '🎯', '🚀', '💡', '🔍', '📬', '🤝',
  '📊', '🛠️', '✍️', '🧭', '🦉', '🦞', '🌟', '👥',
]

function TeamComposerDialog({
  mode,
  agents,
  groups,
  onClose,
}: {
  mode: TeamComposerMode
  agents: TeamAgent[]
  groups: TeamGroup[]
  onClose: () => void
}) {
  const [name, setName] = useState('')
  const [emoji, setEmoji] = useState(mode === 'agent' ? '🤖' : '👥')
  const [role, setRole] = useState('')
  const [instructions, setInstructions] = useState('')
  const [selectedAgentIds, setSelectedAgentIds] = useState<string[]>([])
  const canSave =
    mode === 'agent'
      ? name.trim().length > 0 && role.trim().length > 0
      : name.trim().length > 0 && selectedAgentIds.length >= 2

  const save = () => {
    if (!canSave) return
    if (mode === 'agent') {
      const base = createTeamAgent({
        name,
        emoji,
        personality: role,
        soul:
          instructions ||
          `You are ${name}, ${role}. Help the user proactively and stay focused on your specialty.`,
      })
      let id = base.id
      let suffix = 2
      while (agents.some(agent => agent.id === id)) id = `${base.id}-${suffix++}`
      saveTeamRoster([
        ...agents,
        { ...base, id, browserProfile: nextCustomAgentBrowserProfile(agents) },
      ])
    } else {
      const base = createTeamGroup({ name, emoji, agentIds: selectedAgentIds })
      let id = base.id
      let suffix = 2
      while (groups.some(group => group.id === id)) id = `${base.id}-${suffix++}`
      saveTeamGroups([...groups, { ...base, id }])
    }
    onClose()
  }

  return (
    <div className="notetaker-sidebar__composer-backdrop" role="presentation" onMouseDown={onClose}>
      <div
        className="notetaker-sidebar__composer"
        role="dialog"
        aria-modal="true"
        aria-labelledby="team-composer-title"
        onMouseDown={event => event.stopPropagation()}
      >
        <div className="notetaker-sidebar__composer-header">
          <div>
            <h2 id="team-composer-title">
              {mode === 'agent' ? 'Create an agent' : 'Create a group chat'}
            </h2>
            <p>
              {mode === 'agent'
                ? 'Give your teammate a clear role and point of view.'
                : 'Choose the agents who should collaborate in this room.'}
            </p>
          </div>
          <button type="button" onClick={onClose} aria-label="Close">
            ×
          </button>
        </div>

        <label className="notetaker-sidebar__composer-label">
          {mode === 'agent' ? 'Agent name' : 'Group name'}
          <div className="notetaker-sidebar__composer-name-row">
            <input
              className="notetaker-sidebar__composer-emoji"
              value={emoji}
              onChange={event => setEmoji(event.target.value.slice(0, 4))}
              aria-label="Emoji"
            />
            <input
              autoFocus
              value={name}
              onChange={event => setName(event.target.value)}
              placeholder={mode === 'agent' ? 'e.g. Maya' : 'e.g. Launch team'}
            />
          </div>
        </label>
        <fieldset className="notetaker-sidebar__composer-emoji-picker">
          <legend>Choose an emoji</legend>
          <div>
            {TEAM_EMOJI_OPTIONS.map(option => (
              <button
                type="button"
                key={option}
                className={emoji === option ? 'is-selected' : ''}
                aria-label={`Use ${option}`}
                aria-pressed={emoji === option}
                onClick={() => setEmoji(option)}
              >
                {option}
              </button>
            ))}
          </div>
        </fieldset>

        {mode === 'agent' ? (
          <>
            <label className="notetaker-sidebar__composer-label">
              Role
              <input
                value={role}
                onChange={event => setRole(event.target.value)}
                placeholder="e.g. Product strategist"
              />
            </label>
            <label className="notetaker-sidebar__composer-label">
              Working style and instructions <span>Optional</span>
              <textarea
                value={instructions}
                onChange={event => setInstructions(event.target.value)}
                placeholder="What should this agent own, prioritize, and sound like?"
                rows={4}
              />
            </label>
          </>
        ) : (
          <fieldset className="notetaker-sidebar__composer-members">
            <legend>
              Members <span>Select at least two</span>
            </legend>
            {agents.map(agent => {
              const selected = selectedAgentIds.includes(agent.id)
              return (
                <button
                  type="button"
                  key={agent.id}
                  className={selected ? 'is-selected' : ''}
                  aria-pressed={selected}
                  onClick={() =>
                    setSelectedAgentIds(current =>
                      selected ? current.filter(id => id !== agent.id) : [...current, agent.id],
                    )
                  }
                >
                  <span>{agent.emoji}</span>
                  <span>
                    <strong>{agent.name}</strong>
                    <small>{agent.personality}</small>
                  </span>
                  <span className="notetaker-sidebar__composer-check">{selected ? '✓' : ''}</span>
                </button>
              )
            })}
          </fieldset>
        )}

        <div className="notetaker-sidebar__composer-actions">
          <button type="button" className="is-secondary" onClick={onClose}>
            Cancel
          </button>
          <button type="button" className="is-primary" disabled={!canSave} onClick={save}>
            {mode === 'agent' ? 'Create agent' : 'Create group'}
          </button>
        </div>
      </div>
    </div>
  )
}

function NotetakerSidebar({
  feed,
  connections,
  currentTab,
  onTabChange,
  onQuickNote,
  isAnyRecording = false,
  recordingActionLabel = isAnyRecording ? 'Open recording' : 'New recording',
  recordingActionPending = false,
  recordingActionFailed = false,
  activeRecordingThreadId,
  activeCaptureId,
  recordingPaused = false,
  onConnectCalendar,
  onMeetingSelect,
  onMeetingChatSelect,
  activeView = 'home',
  onLibraryWorkspaceOpen,
  recordingHandlers,
  teamAgents = [],
  teamGroups = [],
  activeAgentId,
  activeGroupId,
  onAgentSelect,
  onAgentRemove,
  onGroupSelect,
  onTeamChatSelect,
  unreadChatIds = new Set<string>(),
}: NotetakerSidebarProps) {
  const [isCollapsed, setIsCollapsed] = useState(false)
  const [searchQuery, setSearchQuery] = useState('')
  const [searchFocused, setSearchFocused] = useState(false)
  const searchInteraction = useSearchResultInteraction(() => setSearchFocused(false))
  const resetSearch = useCallback(() => { setSearchQuery(''); setSearchFocused(false) }, [])
  const { results: libraryResults, loading: searchLoading, error: searchError } = useScopedLibrarySearch(searchQuery, resetSearch)
  const [composerMode, setComposerMode] = useState<TeamComposerMode | null>(null)
  const [agentPendingRemoval, setAgentPendingRemoval] = useState<TeamAgent | null>(null)
  const [recordingPendingDeletion, setRecordingPendingDeletion] = useState<FeedItem | null>(null)
  const [recordingDeletionError, setRecordingDeletionError] = useState<string | null>(null)
  const [isDeletingRecording, setIsDeletingRecording] = useState(false)
  const [teamPaneHeight, setTeamPaneHeight] = useState(() => {
    const stored = Number(localStorage.getItem('knapsack.sidebar.team-height'))
    return Number.isFinite(stored) && stored > 0 ? stored : 286
  })
  const searchInputRef = useRef<HTMLInputElement>(null)
  const contentRef = useRef<HTMLDivElement>(null)
  const recentRecordingsRef = useRef<HTMLElement>(null)

  const clampTeamPaneHeight = useCallback((height: number) => {
    const available = contentRef.current?.clientHeight ?? window.innerHeight - 190
    return Math.max(176, Math.min(Math.max(176, available - 150), height))
  }, [])

  const resizeTeamPane = useCallback(
    (nextHeight: number) => {
      const clamped = clampTeamPaneHeight(nextHeight)
      setTeamPaneHeight(clamped)
      localStorage.setItem('knapsack.sidebar.team-height', String(Math.round(clamped)))
    },
    [clampTeamPaneHeight],
  )

  const startTeamResize = useCallback(
    (event: React.MouseEvent) => {
      event.preventDefault()
      const startY = event.clientY
      const startHeight = teamPaneHeight
      const onMove = (moveEvent: MouseEvent) =>
        resizeTeamPane(startHeight + moveEvent.clientY - startY)
      const onUp = () => {
        document.removeEventListener('mousemove', onMove)
        document.removeEventListener('mouseup', onUp)
        document.body.style.cursor = ''
        document.body.style.userSelect = ''
      }
      document.body.style.cursor = 'row-resize'
      document.body.style.userSelect = 'none'
      document.addEventListener('mousemove', onMove)
      document.addEventListener('mouseup', onUp)
    },
    [resizeTeamPane, teamPaneHeight],
  )

  useEffect(() => {
    const handleResize = () => {
      if (window.innerWidth < 900) {
        setIsCollapsed(true)
      }
    }
    window.addEventListener('resize', handleResize)
    return () => window.removeEventListener('resize', handleResize)
  }, [])

  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key === 'k') {
        e.preventDefault()
        searchInputRef.current?.focus()
      }
    }
    window.addEventListener('keydown', handler)
    return () => window.removeEventListener('keydown', handler)
  }, [])

  const hasCalendarConnected = useMemo(() => hasCalendarCapability(connections), [connections])


  const currentFeedItem = feed.currentFeedItem()

  const getMeetingEndTime = useCallback((item: FeedItem) => {
    const start = item.timestamp.getTime()
    if (!item.calendarEvent?.end) return start + 30 * 60 * 1000
    return item.calendarEvent.end < start / 100
      ? item.calendarEvent.end * 1000
      : item.calendarEvent.end
  }, [])

  const upcomingEvents = useMemo(() => {
    if (!feed.feedContent) return {}
    const now = Date.now()
    const events: { item: FeedItem; key: string }[] = []
    const seenEventKeys = new Set<string>()
    Object.entries(feed.feedContent).forEach(([key, items]) => {
      if (key === STATIONARY_ITEMS) return
      items.forEach(item => {
        if (!item.calendarEvent) return
        const hasCompletedNotes = item.threads?.some(
          thread => thread.threadType === ThreadType.MEETING_NOTES && thread.recorded,
        )
        if (hasCompletedNotes) return
        const dedupeKey =
          item.calendarEvent.event_id ||
          `${item.title}_${Math.floor(item.timestamp.getTime() / 60000)}`
        if (seenEventKeys.has(dedupeKey)) return
        if (getMeetingEndTime(item) >= now) {
          seenEventKeys.add(dedupeKey)
          events.push({ item, key })
        }
      })
    })
    events.sort((a, b) => a.item.timestamp.getTime() - b.item.timestamp.getTime())
    const grouped: Record<string, { item: FeedItem; key: string }[]> = {}
    events.forEach(ev => {
      const dateKey = dayjs(ev.item.timestamp).format('YYYY-MM-DD')
      if (!grouped[dateKey]) grouped[dateKey] = []
      grouped[dateKey].push(ev)
    })
    return grouped
  }, [feed.feedContent, getMeetingEndTime])

  const pastNotes = useMemo(() => {
    if (!feed.feedContent) return {}
    const now = Date.now()
    const groups: Record<string, { item: FeedItem; key: string }[]> = {}
    Object.entries(feed.feedContent).forEach(([key, items]) => {
      if (key === STATIONARY_ITEMS) return
      items.forEach(item => {
        const hasMeetingNotes = item.threads?.some(t => t.threadType === ThreadType.MEETING_NOTES)
        const recordingHasEnded = item.threads?.some(
          thread => thread.threadType === ThreadType.MEETING_NOTES && thread.recorded,
        )
        const meetingHasEnded = recordingHasEnded || !item.calendarEvent || getMeetingEndTime(item) < now
        if (hasMeetingNotes && item.timestamp.getTime() < now && meetingHasEnded) {
          if (!groups[key]) groups[key] = []
          groups[key].push({ item, key })
        }
      })
    })
    Object.keys(groups).forEach(key => {
      groups[key].sort((a, b) => b.item.timestamp.getTime() - a.item.timestamp.getTime())
    })
    return groups
  }, [feed.feedContent, getMeetingEndTime])

  const meetingChatThreadId = useCallback(
    (item: FeedItem) => findStoredMeetingChatThreadId(item.threads),
    [],
  )

  const hasMeetingChat = useCallback(
    (item: FeedItem) => meetingChatThreadId(item) !== undefined,
    [meetingChatThreadId],
  )

  const localRecordings = useMemo(() =>
    Object.entries(feed.feedContent || {})
      .flatMap(([key, items]) => key === STATIONARY_ITEMS ? [] : items
        .filter(item => item.id != null && !item.calendarEvent && item.threads?.some(
          thread => thread.threadType === ThreadType.MEETING_NOTES,
        ))
        .map(item => ({ item, key })))
      .sort((a, b) => b.item.timestamp.getTime() - a.item.timestamp.getTime())
      .slice(0, 3), [feed.feedContent])

  const orderedPastKeys = useMemo(() => {
    const keys = Object.entries(pastNotes)
      .filter(([_, items]) => (items as { item: FeedItem; key: string }[]).length > 0)
      .map(([key, items]) => ({
        key,
        timestamp: (items as { item: FeedItem; key: string }[])[0].item.timestamp,
      }))
    return KNDateUtils.sortByTimestamp(keys, false).map(k => k.key)
  }, [pastNotes])

  const isNowMeeting = useCallback(
    (item: FeedItem) => {
    const now = Date.now()
    const start = item.timestamp.getTime()
    const end = getMeetingEndTime(item)
    return start <= now && now <= end
    },
    [getMeetingEndTime],
  )

  const formatTimeRange = useCallback((item: FeedItem) => {
    const start = dayjs(item.timestamp).format('h:mm A')
    if (item.calendarEvent?.end) {
      const endTs =
        item.calendarEvent.end < item.timestamp.getTime() / 100
          ? item.calendarEvent.end * 1000
          : item.calendarEvent.end
      return `${start} \u2013 ${dayjs(endTs).format('h:mm A')}`
    }
    return start
  }, [])

  const filterBySearch = useCallback(
    (items: { item: FeedItem; key: string }[]) => {
      if (!searchQuery.trim()) return items
      const q = searchQuery.toLowerCase()
      return items.filter(({ item }) => {
        const title = (typeof item.getTitle === 'function' ? item.getTitle() : item.title) || ''
        const subtitle = item.getSubtitle?.() || ''
        return title.toLowerCase().includes(q) || subtitle.toLowerCase().includes(q)
      })
    },
    [searchQuery],
  )

  const matchingMeetings = useMemo(() => searchQuery.trim() ?
    filterBySearch(Object.entries(feed.feedContent || {}).flatMap(([key, items]) =>
      items.map(item => ({ key, item })))).slice(0, 30) : [], [feed.feedContent, filterBySearch, searchQuery])

  const isChatActive =
    currentTab === TabChoices.Openclaw ||
    (currentTab === TabChoices.Meeting && activeView === 'chat')
  const isEmailActive = currentTab === TabChoices.Email
  const isLibraryActive = currentTab === TabChoices.Library
  const isGBrainActive = currentTab === TabChoices.GBrain
  const primaryAgent = getPrimaryScout(teamAgents)
  const secondaryAgents = teamAgents.filter(agent => agent.id !== primaryAgent.id)

  const chatIcon = (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
    </svg>
  )

  const emailIcon = (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d="M4 4h16c1.1 0 2 .9 2 2v12c0 1.1-.9 2-2 2H4c-1.1 0-2-.9-2-2V6c0-1.1.9-2 2-2z" />
      <polyline points="22,6 12,13 2,6" />
    </svg>
  )

  const libraryIcon = (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20" />
      <path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z" />
    </svg>
  )

  const gbrainIcon = (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d="M9.5 2A2.5 2.5 0 0 1 12 4.5v15a2.5 2.5 0 0 1-4.96-.46 2.5 2.5 0 0 1-1.67-3.6A3 3 0 0 1 3 12a3 3 0 0 1 2.37-2.94A2.5 2.5 0 0 1 9.5 2z" />
      <path d="M14.5 2A2.5 2.5 0 0 0 12 4.5v15a2.5 2.5 0 0 0 4.96-.46 2.5 2.5 0 0 0 1.67-3.6A3 3 0 0 0 21 12a3 3 0 0 0-2.37-2.94A2.5 2.5 0 0 0 14.5 2z" />
    </svg>
  )

  const noteIcon = (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      aria-hidden="true"
    >
      <circle cx="12" cy="12" r="10" />
      <circle cx="12" cy="12" r="5" fill="currentColor" stroke="none" />
    </svg>
  )

  if (isCollapsed) {
    return (
      <div className="notetaker-sidebar notetaker-sidebar--collapsed">
        <button
          className="notetaker-sidebar__icon-btn"
          onClick={() => setIsCollapsed(false)}
          title="Expand sidebar"
        >
          <svg
            width="14"
            height="14"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
            strokeLinejoin="round"
          >
            <line x1="4" y1="6" x2="20" y2="6" />
            <line x1="4" y1="12" x2="20" y2="12" />
            <line x1="4" y1="18" x2="20" y2="18" />
          </svg>
        </button>
        <div className="notetaker-sidebar__icon-bottom">
          {activeRecordingThreadId != null ? (
            <HeaderRecording key={activeCaptureId || activeRecordingThreadId} captureId={activeCaptureId} compact isPaused={recordingPaused} onOpenMeeting={onQuickNote} />
          ) : <button className="notetaker-sidebar__icon-btn notetaker-sidebar__record-action" onClick={onQuickNote} title={recordingActionLabel} aria-label={recordingActionLabel}
            disabled={recordingActionPending}
            aria-busy={recordingActionPending}>
            {noteIcon}
          </button>}
          <button
            className={`notetaker-sidebar__icon-btn ${isChatActive ? 'notetaker-sidebar__icon-btn--active' : ''}`}
            onClick={() => onTabChange(TabChoices.Openclaw)}
            title="Chat"
          >
            {chatIcon}
          </button>
          <button
            className={`notetaker-sidebar__icon-btn ${isEmailActive ? 'notetaker-sidebar__icon-btn--active' : ''}`}
            onClick={() => onTabChange(TabChoices.Email)}
            title="Email Autopilot"
          >
            {emailIcon}
          </button>
          <button
            className={`notetaker-sidebar__icon-btn ${isLibraryActive ? 'notetaker-sidebar__icon-btn--active' : ''}`}
            onClick={() => onTabChange(TabChoices.Library)}
            title="Library"
          >
            {libraryIcon}
          </button>
        </div>
      </div>
    )
  }

  return (
    <div className="notetaker-sidebar">
      <button
        className="notetaker-sidebar__collapse-btn"
        onClick={() => setIsCollapsed(true)}
        title="Collapse sidebar"
      >
        <svg
          width="14"
          height="14"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <polyline points="15 18 9 12 15 6" />
        </svg>
      </button>

      {/* Search */}
      <div className="notetaker-sidebar__search" ref={searchInteraction.root}
        onPointerDownCapture={searchInteraction.onPointerDownCapture}
        onMouseDownCapture={searchInteraction.onMouseDownCapture}
        onClickCapture={searchInteraction.onClickCapture}
        onKeyDownCapture={searchInteraction.onKeyDownCapture}
        onBlur={searchInteraction.onBlur} onKeyDown={event => {
        if (event.key === 'Escape') { event.preventDefault(); setSearchFocused(false); searchInputRef.current?.blur() }
        if (event.key === 'ArrowDown' && event.target === searchInputRef.current) {
          event.preventDefault(); event.currentTarget.querySelector<HTMLButtonElement>('.notetaker-sidebar__search-overlay button')?.focus()
        }
      }}>
        <div
          className={`notetaker-sidebar__search-box ${searchFocused ? 'notetaker-sidebar__search-box--focused' : ''}`}
        >
          <svg
            width="14"
            height="14"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
            strokeLinejoin="round"
            className="notetaker-sidebar__search-icon"
          >
            <circle cx="11" cy="11" r="8" />
            <line x1="21" y1="21" x2="16.65" y2="16.65" />
          </svg>
          <input
            ref={searchInputRef}
            type="text"
            placeholder="Search meetings & library"
            aria-label="Search meetings and library"
            aria-controls="sidebar-search-results"
            aria-expanded={searchFocused && Boolean(searchQuery.trim())}
            value={searchQuery}
            onChange={e => setSearchQuery(e.target.value)}
            onFocus={() => setSearchFocused(true)}
            className="notetaker-sidebar__search-input"
          />
          {searchQuery ? (
            <button onClick={() => setSearchQuery('')} className="notetaker-sidebar__search-clear">
              <svg
                width="12"
                height="12"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2.5"
                strokeLinecap="round"
              >
                <line x1="18" y1="6" x2="6" y2="18" />
                <line x1="6" y1="6" x2="18" y2="18" />
              </svg>
            </button>
          ) : (
            <kbd className="notetaker-sidebar__search-shortcut">
              {navigator.platform?.includes('Mac') ? '\u2318' : 'Ctrl+'}K
            </kbd>
          )}
        </div>
        {searchFocused && searchQuery.trim() && <section id="sidebar-search-results" role="region" aria-label="Search results" className="notetaker-sidebar__search-overlay">
          {matchingMeetings.length > 0 && <><h2>Meetings</h2>{matchingMeetings.map(({item,key}) => <button type="button" data-search-result key={`${key}:${item.id}`} onClick={() => {
            if (item.id == null) return
            feed.selectFeedItem(key,item.id); onMeetingSelect?.(); onTabChange(TabChoices.Meeting,'meetings'); setSearchQuery(''); setSearchFocused(false)
          }}><strong>{item.getTitle?.() || item.title || 'Meeting'}</strong><span>{dayjs(item.timestamp).format('MMM D, h:mm A')}</span></button>)}</>}
          {libraryResults.length > 0 && <><h2>Library</h2>{libraryResults.map(ws => <button type="button" data-search-result key={ws.uuid} onClick={() => {
            onTabChange(TabChoices.Library); onLibraryWorkspaceOpen?.(ws); setSearchQuery(''); setSearchFocused(false)
          }}><strong>{workspaceDisplayName(ws)}</strong>{ws.description && <span>{ws.description}</span>}</button>)}</>}
          {searchLoading && <p role="status">Searching library…</p>}
          {searchError && <p role="status">Library search is unavailable. Meeting results are still shown.</p>}
          {!searchLoading && !searchError && !matchingMeetings.length && !libraryResults.length && <p>No matching meetings or library items.</p>}
        </section>}
      </div>

      {/* Independently sizable team and calendar/notes panes */}
      <div className="notetaker-sidebar__content" ref={contentRef}>
        <div
          className="notetaker-sidebar__team-pane"
          style={{ height: clampTeamPaneHeight(teamPaneHeight) }}
        >
          <section className="notetaker-sidebar__team" aria-label="Your team">
            <div className="notetaker-sidebar__team-header">
              <h2 className="notetaker-sidebar__section-title">Your team</h2>
              <div className="notetaker-sidebar__team-actions">
                <button
                  type="button"
                  onClick={() => setComposerMode('group')}
                  title="New group chat"
                  aria-label="New group chat"
                >
                  👥+
                </button>
                <button
                  type="button"
                  onClick={() => setComposerMode('agent')}
                  title="Create agent"
                  aria-label="Create agent"
                >
                  +
                </button>
              </div>
            </div>
            <div className="notetaker-sidebar__team-list">
              <div
                className={`notetaker-sidebar__team-agent ${activeAgentId == null && activeGroupId == null ? 'notetaker-sidebar__team-agent--active' : ''}`}
              >
                <button
                  type="button"
                  className="notetaker-sidebar__team-agent-select"
                  onClick={onTeamChatSelect}
                  aria-pressed={activeAgentId == null && activeGroupId == null}
                >
                  <span className="notetaker-sidebar__team-avatar" aria-hidden="true">
                    {primaryAgent.emoji}
                  </span>
                  <span className="notetaker-sidebar__team-copy">
                    <span className="notetaker-sidebar__team-name">{primaryAgent.name}</span>
                    <span className="notetaker-sidebar__team-role">{primaryAgent.personality}</span>
                  </span>
                  {unreadChatIds.has('main') && (
                    <span className="notetaker-sidebar__team-unread" aria-label="New response" />
                  )}
                  <span className="notetaker-sidebar__team-chat" aria-hidden="true">›</span>
                </button>
                <button
                  type="button"
                  className="notetaker-sidebar__team-remove"
                  onClick={() => setAgentPendingRemoval(primaryAgent)}
                  aria-label={`Remove ${primaryAgent.name}`}
                  title={`Remove ${primaryAgent.name}`}
                >
                  ×
                </button>
              </div>
              {teamGroups.map(group => {
                const members = group.agentIds
                  .map(id => teamAgents.find(agent => agent.id === id))
                  .filter((agent): agent is TeamAgent => Boolean(agent))
                return (
                  <button
                    type="button"
                    key={group.id}
                    className={`notetaker-sidebar__team-agent notetaker-sidebar__team-agent--group ${activeGroupId === group.id ? 'notetaker-sidebar__team-agent--active' : ''}`}
                    onClick={() => onGroupSelect?.(group)}
                    aria-pressed={activeGroupId === group.id}
                  >
                    <span className="notetaker-sidebar__team-avatar" aria-hidden="true">
                      {group.emoji}
                    </span>
                    <span className="notetaker-sidebar__team-copy">
                      <span className="notetaker-sidebar__team-name">{group.name}</span>
                      <span className="notetaker-sidebar__team-role">
                        {members.map(agent => agent.name).join(', ')}
                      </span>
                    </span>
                    {unreadChatIds.has(`group-${group.id}`) && (
                      <span className="notetaker-sidebar__team-unread" aria-label="New response" />
                    )}
                    <span className="notetaker-sidebar__team-chat" aria-hidden="true">
                      ›
                    </span>
                  </button>
                )
              })}
              {secondaryAgents.map(agent => (
                <div
                  key={agent.id}
                  className={`notetaker-sidebar__team-agent ${activeAgentId === agent.id ? 'notetaker-sidebar__team-agent--active' : ''}`}
                >
                  <button
                    type="button"
                    className="notetaker-sidebar__team-agent-select"
                    onClick={() => onAgentSelect?.(agent)}
                    aria-pressed={activeAgentId === agent.id}
                  >
                    <span className="notetaker-sidebar__team-avatar" aria-hidden="true">
                      {agent.emoji}
                      <span className="notetaker-sidebar__team-presence" />
                    </span>
                    <span className="notetaker-sidebar__team-copy">
                      <span className="notetaker-sidebar__team-name">{agent.name}</span>
                      <span className="notetaker-sidebar__team-role">{agent.personality}</span>
                    </span>
                    {unreadChatIds.has(`agent-${agent.id}`) && (
                      <span className="notetaker-sidebar__team-unread" aria-label="New response" />
                    )}
                    <span className="notetaker-sidebar__team-chat" aria-hidden="true">›</span>
                  </button>
                  <button
                    type="button"
                    className="notetaker-sidebar__team-remove"
                    onClick={() => setAgentPendingRemoval(agent)}
                    aria-label={`Remove ${agent.name}`}
                    title={`Remove ${agent.name}`}
                  >
                    ×
                  </button>
                </div>
              ))}
            </div>
          </section>
        </div>

        <div
          className="notetaker-sidebar__team-resizer"
          role="separator"
          aria-label="Resize agents and calendar sections"
          aria-orientation="horizontal"
          aria-valuenow={Math.round(teamPaneHeight)}
          tabIndex={0}
          onMouseDown={startTeamResize}
          onKeyDown={event => {
            if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
              event.preventDefault()
              resizeTeamPane(teamPaneHeight + (event.key === 'ArrowDown' ? 24 : -24))
            }
          }}
        >
          <span />
        </div>

        <div className="notetaker-sidebar__meeting-pane">
        {localRecordings.length > 0 && (
          <button
            type="button"
            className="notetaker-sidebar__recordings-jump"
            onClick={() => recentRecordingsRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' })}
          >
            <span>Recent recordings</span>
            <span aria-hidden="true">{localRecordings.length} ↓</span>
          </button>
        )}
        {/* Connect calendar prompt */}
        {!hasCalendarConnected && (
          <div className="notetaker-sidebar__connect-prompt">
            <div className="notetaker-sidebar__connect-prompt-icon">
              <svg
                width="32"
                height="32"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.5"
                strokeLinecap="round"
                strokeLinejoin="round"
              >
                <rect x="3" y="4" width="18" height="18" rx="2" ry="2" />
                <line x1="16" y1="2" x2="16" y2="6" />
                <line x1="8" y1="2" x2="8" y2="6" />
                <line x1="3" y1="10" x2="21" y2="10" />
                <line x1="12" y1="14" x2="12" y2="18" />
                <line x1="10" y1="16" x2="14" y2="16" />
              </svg>
            </div>
            <div className="notetaker-sidebar__connect-prompt-title">Connect your calendar</div>
            <div className="notetaker-sidebar__connect-prompt-desc">
              See upcoming meetings and take notes automatically
            </div>
              <button className="notetaker-sidebar__connect-prompt-btn" onClick={onConnectCalendar}>
              Connect calendar
            </button>
          </div>
        )}

        {/* Coming Up calendar widget */}
        {hasCalendarConnected && Object.keys(upcomingEvents).length > 0 && (
          <div className="notetaker-sidebar__coming-up">
            <h2 className="notetaker-sidebar__section-title">Coming up</h2>
            <div className="notetaker-sidebar__calendar-card">
              {Object.entries(upcomingEvents)
                .map(([dateStr, events]) => {
                  const date = dayjs(dateStr)
                  const isToday = date.isSame(dayjs(), 'day')
                  const filteredEvents = filterBySearch(events)
                  if (filteredEvents.length === 0) return null
                  return (
                    <div key={dateStr} className="notetaker-sidebar__calendar-day">
                      <div className="notetaker-sidebar__calendar-date">
                        <span className="notetaker-sidebar__calendar-date-num">
                          {date.format('D')}
                        </span>
                        <div className="notetaker-sidebar__calendar-date-meta">
                          <span className="notetaker-sidebar__calendar-month">
                            {date.format('MMM')}
                          </span>
                          {isToday && <span className="notetaker-sidebar__calendar-today-dot" />}
                          <span className="notetaker-sidebar__calendar-day-name">
                            {date.format('ddd')}
                          </span>
                        </div>
                      </div>
                      <UpcomingCalendarEvents items={filteredEvents} dateLabel={date.format('MMM D')}
                        showAll={isToday || Boolean(searchQuery.trim())} renderItem={({ item, key }) => {
                          const isNow = isNowMeeting(item)
                          const title =
                            typeof item.getTitle === 'function'
                              ? item.getTitle()
                              : item.title || ''
                            const isActivelyRecording =
                              recordingHandlers != null &&
                            item.threads?.some(
                                t =>
                                  t.threadType === ThreadType.MEETING_NOTES &&
                                  t.id != null &&
                                  recordingHandlers.isRecording(t.id),
                            )
                          return (
                            <div
                              key={item.id ?? `cal-${item.calendarEvent?.id ?? title}`}
                              className={`notetaker-sidebar__calendar-event ${isNow ? 'notetaker-sidebar__calendar-event--now' : ''} ${isActivelyRecording ? 'notetaker-sidebar__calendar-event--recording' : ''}`}
                              onClick={() => {
                                if (item.id != null) {
                                  feed.selectFeedItem(key, item.id)
                                } else if (item.calendarEvent) {
                                  feed.openCalendarEvent(item.calendarEvent)
                                }
                                onMeetingSelect?.()
                                onTabChange(TabChoices.Meeting, 'meetings')
                              }}
                            >
                                <div
                                  className={`notetaker-sidebar__calendar-event-bar ${isActivelyRecording ? 'notetaker-sidebar__calendar-event-bar--recording' : ''}`}
                                />
                              <div className="notetaker-sidebar__calendar-event-content">
                                <div className="notetaker-sidebar__calendar-event-title-row">
                                  <div className="notetaker-sidebar__calendar-event-title">
                                    {title}
                                  </div>
                                    {!isActivelyRecording &&
                                      item.threads?.some(
                                        t =>
                                          t.threadType === ThreadType.MEETING_NOTES && t.recorded,
                                  ) && (
                                    <svg
                                      width="12"
                                      height="12"
                                      viewBox="0 0 24 24"
                                      fill="none"
                                      stroke="#6474AC"
                                      strokeWidth="2"
                                      strokeLinecap="round"
                                      strokeLinejoin="round"
                                      className="notetaker-sidebar__note-has-notes"
                                      aria-label="Has meeting notes"
                                    >
                                      <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
                                      <polyline points="14 2 14 8 20 8" />
                                      <line x1="16" y1="13" x2="8" y2="13" />
                                      <line x1="16" y1="17" x2="8" y2="17" />
                                    </svg>
                                  )}
                                </div>
                                <div className="notetaker-sidebar__calendar-event-time">
                                  {isActivelyRecording ? (
                                    <span className="notetaker-sidebar__recording-label">
                                      <span className="notetaker-sidebar__recording-dot-pulse" />
                                      Recording
                                    </span>
                                  ) : isNow ? (
                                    <span className="notetaker-sidebar__now-label">
                                      Now &middot;{' '}
                                    </span>
                                  ) : null}
                                  {!isActivelyRecording && formatTimeRange(item)}
                                  {isActivelyRecording && (
                                    <span className="notetaker-sidebar__recording-time">
                                        {' '}
                                        &middot; {formatTimeRange(item)}
                                    </span>
                                  )}
                                  {hasMeetingChat(item) && (
                                    <span className="notetaker-sidebar__meeting-chat-indicator"> · Chat</span>
                                  )}
                                </div>
                                {isNow && !isActivelyRecording && (
                                  <button
                                    className="notetaker-sidebar__start-now-btn"
                                    onClick={async e => {
                                      e.stopPropagation()
                                      try {
                                        const started = await feed.startCalendarMeeting(item, { openMeetingLink: true })
                                        if (!started) return
                                        const native = await isRecordingStatus()
                                        if (native && native.isRecording && native.threadId === started.threadId) {
                                          recordingHandlers?.setIsRecording(started.threadId, true)
                                        }
                                        onMeetingSelect?.()
                                        onTabChange(TabChoices.Meeting, 'meetings')
                                      } catch (error) {
                                        // The feed reports the actionable error; stay on
                                        // the current view instead of opening empty notes.
                                        console.error('Could not start calendar meeting', error)
                                      }
                                    }}
                                  >
                                    Start now
                                  </button>
                                )}
                              </div>
                            </div>
                          )
                        }} />
                    </div>
                  )
                })}
            </div>
          </div>
        )}

        {/* Past notes */}
        {orderedPastKeys.map(dateKey => {
          const items = filterBySearch(pastNotes[dateKey])
          if (!items || items.length === 0) return null
          if (!feed.isRecentDate(dateKey, true, false)) return null
          return (
            <div key={dateKey} className="notetaker-sidebar__notes-group">
              <div className="notetaker-sidebar__notes-date">{dateKey}</div>
              {items.map(({ item, key }) => {
                const isSelected = currentFeedItem?.id === item.id
                const title =
                  typeof item.getTitle === 'function' ? item.getTitle() : item.title || ''
                const subtitle = item.getSubtitle?.() || ''
                const time = dayjs(item.timestamp).format('h:mm A')
                const storedMeetingChatThreadId = meetingChatThreadId(item)
                return (
                  <div
                    key={item.id ?? `note-${title}`}
                    className={`notetaker-sidebar__note-card ${isSelected ? 'notetaker-sidebar__note-card--selected' : ''}`}
                    onClick={() => {
                      if (item.id != null) {
                        feed.selectFeedItem(key, item.id)
                        onMeetingSelect?.()
                        onTabChange(TabChoices.Meeting, 'meetings')
                      }
                    }}
                  >
                    <div className="notetaker-sidebar__note-avatar">
                      {title.charAt(0).toUpperCase()}
                    </div>
                    <div className="notetaker-sidebar__note-info">
                      <div className="notetaker-sidebar__note-title">{title}</div>
                      {subtitle && (
                        <div className="notetaker-sidebar__note-subtitle">{subtitle}</div>
                      )}
                      {storedMeetingChatThreadId !== undefined && item.id != null && (
                        <MeetingChatAvailableButton
                          feedKey={key}
                          itemId={item.id}
                          threadId={storedMeetingChatThreadId}
                          onSelectMeeting={feed.selectFeedItem}
                          onOpen={threadId => onMeetingChatSelect?.(threadId)}
                        />
                      )}
                    </div>
                    <div className="notetaker-sidebar__note-meta">
                      {item.threads?.some(
                        t => t.threadType === ThreadType.MEETING_NOTES && t.recorded,
                      ) && (
                        <svg
                          width="12"
                          height="12"
                          viewBox="0 0 24 24"
                          fill="none"
                          stroke="#6474AC"
                          strokeWidth="2"
                          strokeLinecap="round"
                          strokeLinejoin="round"
                          className="notetaker-sidebar__note-has-notes"
                          aria-label="Has meeting notes"
                        >
                          <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
                          <polyline points="14 2 14 8 20 8" />
                          <line x1="16" y1="13" x2="8" y2="13" />
                          <line x1="16" y1="17" x2="8" y2="17" />
                        </svg>
                      )}
                      <svg
                        width="12"
                        height="12"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        strokeWidth="2"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                        className="notetaker-sidebar__note-lock"
                      >
                        <rect x="3" y="11" width="18" height="11" rx="2" ry="2" />
                        <path d="M7 11V7a5 5 0 0 1 10 0v4" />
                      </svg>
                      <span className="notetaker-sidebar__note-time">{time}</span>
                    </div>
                  </div>
                )
              })}
            </div>
          )
        })}

        {/* Today's notes without meeting threads */}
        {(() => {
          const todayKey = Object.keys(feed.feedContent || {}).find(k => k.includes('Today'))
          if (!todayKey || !feed.feedContent[todayKey]) return null
          const todayItems = filterBySearch(
            feed.feedContent[todayKey]
              .filter(item => !item.threads?.some(t => t.threadType === ThreadType.MEETING_NOTES))
              .map(item => ({ item, key: todayKey })),
          )
          if (todayItems.length === 0) return null
          return (
            <div className="notetaker-sidebar__notes-group">
              <div className="notetaker-sidebar__notes-date">Today</div>
              {todayItems.map(({ item }) => {
                const isSelected = currentFeedItem?.id === item.id
                const title =
                  typeof item.getTitle === 'function' ? item.getTitle() : item.title || ''
                const time = dayjs(item.timestamp).format('h:mm A')
                return (
                  <div
                    key={item.id}
                    className={`notetaker-sidebar__note-card ${isSelected ? 'notetaker-sidebar__note-card--selected' : ''}`}
                    onClick={() => {
                      if (item.id != null) {
                        feed.selectFeedItem(todayKey, item.id)
                        onMeetingSelect?.()
                        onTabChange(TabChoices.Meeting, 'meetings')
                      }
                    }}
                  >
                    <div className="notetaker-sidebar__note-avatar">
                      {title.charAt(0).toUpperCase()}
                    </div>
                    <div className="notetaker-sidebar__note-info">
                      <div className="notetaker-sidebar__note-title">{title}</div>
                    </div>
                    <div className="notetaker-sidebar__note-meta">
                      <span className="notetaker-sidebar__note-time">{time}</span>
                    </div>
                  </div>
                )
              })}
            </div>
          )
        })()}

        {localRecordings.length > 0 && (
          <section
            ref={recentRecordingsRef}
            className="notetaker-sidebar__meeting-chats notetaker-sidebar__meeting-chats--recent"
            aria-label="Recently saved recordings"
          >
            <h2 className="notetaker-sidebar__section-title">Recently saved</h2>
            {localRecordings.map(({ item, key }) => (
              <div className="notetaker-sidebar__recording-row" key={item.id}>
                <button
                  type="button"
                  className="notetaker-sidebar__meeting-chat-link"
                  onClick={() => {
                    feed.selectFeedItem(key, item.id)
                    onMeetingSelect?.()
                    onTabChange(TabChoices.Meeting, 'meetings')
                  }}
                >
                  <span className="notetaker-sidebar__meeting-chat-title">{item.title || 'Untitled recording'}</span>
                  <span className="notetaker-sidebar__meeting-chat-tag">
                    {item.isRecording ? 'Recording now' : item.threads?.some(t => t.recorded) ? 'Saved in Knapsack' : 'Note · recording not started'} · {dayjs(item.timestamp).format('MMM D, h:mm A')}
                  </span>
                </button>
                <button
                  type="button"
                  className="notetaker-sidebar__recording-delete"
                  aria-label={`Delete ${item.title || 'Untitled recording'}`}
                  title={item.isRecording ? 'Stop recording before deleting' : 'Delete recording'}
                  disabled={item.isRecording}
                  onClick={() => {
                    setRecordingDeletionError(null)
                    setRecordingPendingDeletion(item)
                  }}
                >
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" aria-hidden="true">
                    <path d="M4 7h16M9 7V4h6v3m-8 0 1 13h8l1-13M10 11v5m4-5v5" strokeLinecap="round" strokeLinejoin="round" />
                  </svg>
                </button>
              </div>
            ))}
          </section>
        )}
      </div>

      {recordingPendingDeletion && (
        <div
          className="notetaker-sidebar__composer-backdrop"
          role="presentation"
          onMouseDown={() => {
            if (!isDeletingRecording) setRecordingPendingDeletion(null)
          }}
        >
          <div
            className="notetaker-sidebar__remove-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="delete-recording-title"
            onMouseDown={event => event.stopPropagation()}
          >
            <h2 id="delete-recording-title">Delete this recording?</h2>
            <p>
              “{recordingPendingDeletion.title || 'Untitled recording'}” and its transcript, notes,
              insights, and meeting chat will be permanently removed from this Mac.
            </p>
            {recordingDeletionError && (
              <p className="notetaker-sidebar__remove-warning" role="alert">{recordingDeletionError}</p>
            )}
            <div className="notetaker-sidebar__remove-actions">
              <button
                type="button"
                disabled={isDeletingRecording}
                onClick={() => setRecordingPendingDeletion(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                className="notetaker-sidebar__remove-confirm"
                disabled={isDeletingRecording}
                onClick={async () => {
                  setIsDeletingRecording(true)
                  setRecordingDeletionError(null)
                  try {
                    if (!feed.deleteRecordingFromState) {
                      throw new Error('Recording deletion is not available')
                    }
                    await feed.deleteRecordingFromState(recordingPendingDeletion)
                    setRecordingPendingDeletion(null)
                  } catch (error) {
                    setRecordingDeletionError(
                      error instanceof Error ? error.message : 'The recording could not be deleted',
                    )
                  } finally {
                    setIsDeletingRecording(false)
                  }
                }}
              >
                {isDeletingRecording ? 'Deleting…' : 'Delete recording'}
              </button>
            </div>
          </div>
        </div>
      )}

      {agentPendingRemoval && (
        <div
          className="notetaker-sidebar__composer-backdrop"
          role="presentation"
          onMouseDown={() => setAgentPendingRemoval(null)}
        >
          <div
            className="notetaker-sidebar__remove-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="remove-agent-title"
            onMouseDown={event => event.stopPropagation()}
          >
            <h2 id="remove-agent-title">Remove {agentPendingRemoval.name}?</h2>
            <p>
              Their chat will disappear from Your Team. Existing browser data remains stored in
              that agent profile.
            </p>
            {teamAgents.length === 1 && (
              <p className="notetaker-sidebar__remove-warning">
                Create another agent first. Your team must always have at least one agent.
              </p>
            )}
            <div className="notetaker-sidebar__remove-actions">
              <button type="button" onClick={() => setAgentPendingRemoval(null)}>Cancel</button>
              <button
                type="button"
                className="notetaker-sidebar__remove-confirm"
                disabled={teamAgents.length === 1}
                onClick={() => {
                  onAgentRemove?.(agentPendingRemoval)
                  setAgentPendingRemoval(null)
                }}
              >
                Remove agent
              </button>
            </div>
          </div>
        </div>
      )}
      </div>

      {composerMode && (
        <TeamComposerDialog
          mode={composerMode}
          agents={teamAgents}
          groups={teamGroups}
          onClose={() => setComposerMode(null)}
        />
      )}

      {/* Bottom action bar */}
      <div className="notetaker-sidebar__bottom">
        {recordingActionFailed && (
          <p className="px-2 text-xs" role="status">Recording didn’t start. Check your microphone and retry.</p>
        )}
        {activeRecordingThreadId != null && (
          <HeaderRecording key={activeCaptureId || activeRecordingThreadId} captureId={activeCaptureId} isPaused={recordingPaused} onOpenMeeting={onQuickNote} />
        )}
        <div className="notetaker-sidebar__bottom-actions">
          {activeRecordingThreadId == null && <button
            className="notetaker-sidebar__bottom-action notetaker-sidebar__record-action"
            onClick={onQuickNote}
            title={recordingActionLabel}
            aria-label={recordingActionLabel}
            disabled={recordingActionPending}
            aria-busy={recordingActionPending}
            data-testid="qa-record-action"
          >
            {noteIcon}
            <span>{recordingActionLabel === 'New recording' ? 'New' : recordingActionLabel}</span>
          </button>}
          <button
            className={`notetaker-sidebar__bottom-action ${isChatActive ? 'notetaker-sidebar__bottom-action--active' : ''}`}
            onClick={() => onTabChange(TabChoices.Openclaw)}
            title="Chat"
          >
            {chatIcon}
            <span>Chat</span>
          </button>
          <button
            className={`notetaker-sidebar__bottom-action ${isEmailActive ? 'notetaker-sidebar__bottom-action--active' : ''}`}
            onClick={() => onTabChange(TabChoices.Email)}
            title="Email Autopilot"
            data-testid="qa-nav-email-autopilot"
          >
            {emailIcon}
            <span>Email</span>
          </button>
          <button
            className={`notetaker-sidebar__bottom-action ${isGBrainActive ? 'notetaker-sidebar__bottom-action--active' : ''}`}
            onClick={() => onTabChange(TabChoices.GBrain)}
            title="GBrain"
            data-testid="qa-nav-gbrain"
          >
            {gbrainIcon}
            <span>GBrain</span>
          </button>
        </div>
      </div>
    </div>
  )
}

export default NotetakerSidebar
