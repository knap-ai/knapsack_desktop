const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const source = file => fs.readFileSync(path.join(__dirname, '..', 'src', file), 'utf8').replace(/\r\n/g, '\n')

test('calendar reads recover stale linked accounts and notify the renderer', () => {
  const search = source('../src-tauri/src/search.rs')
  assert.match(search, /get_events\([\s\S]*?find_calendar_connections_by_user_email/)
  assert.match(search, /last_synced\.is_some_and/)
  assert.match(search, /CALENDAR_REFRESH_ATTEMPTS/)
  assert.match(search, /fetch_calendar\(/)
  const app = source('App.tsx')
  assert.match(app, /finish_fetch_calendar[\s\S]*?await syncMeetings\(\)/)
})

test('calendar open and record share a single idempotent note creation path', () => {
  const feed = source('hooks/feed/useFeed.tsx')
  assert.match(feed, /const ensureCalendarFeedItem =/)
  assert.match(feed, /calendarCreationRef\.current\.get\(key\)/)
  assert.match(feed, /const openCalendarEvent = async[\s\S]*?ensureCalendarFeedItem\(meeting\)/)
  assert.match(feed, /const startCalendarMeetingOnce = async[\s\S]*?ensureCalendarFeedItem\(meeting\)/)
  assert.match(feed, /calendarRecordingRef\.current\.get\(key\)/)
  assert.match(feed, /quickNoteCreationRef\.current/)
})

test('record action is immediate and meeting chats stay attached to meetings', () => {
  const home = source('components/templates/Home/Home.tsx')
  const sidebar = source('components/organisms/NotetakerSidebar/index.tsx')
  const meetingChatButton = source(
    'components/organisms/NotetakerSidebar/MeetingChatAvailableButton.tsx',
  )
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const panel = source('components/organisms/MeetingNotesMode/MeetingChatPanel.tsx')
  const action = home.slice(home.indexOf('quickNoteActionRef.current ='), home.indexOf("listen('create_quick_note'"))
  assert.match(action, /if \(recordingActionPending\) return/)
  assert.match(action, /if \(isAnyRecording\)[\s\S]*?handleClickRecording\(recordingHandlers.activeRecordingThreadId\)/)
  assert.match(action, /else \{[\s\S]*?createNewMeeting\(recordingActionFailed\)/)
  assert.doesNotMatch(action, /currentFeedItem|startCalendarMeeting|getCalendarEvent/)
  assert.match(home, /onQuickNote=\{\(\) => quickNoteActionRef.current\(\)\}/)
  assert.match(sidebar, /data-testid="qa-record-action"/)
  assert.match(sidebar, /Recent recordings/)
  assert.match(meetingChatButton, /moltbot_chat_history:meeting:/)
  assert.doesNotMatch(sidebar, /Meeting chats · Scout/)
  assert.match(meetingChatButton, /Meeting chat available/)
  assert.match(sidebar, /meeting-chat-indicator/)
  assert.match(notes, /meetingChatRequest\?\.threadId === thread\.id/)
  assert.match(notes, /agentName: 'Scout'/)
  assert.match(panel, /<ClawdChat \{\.\.\.chatProps\} belowHeader=\{review\} foregroundActive=\{!minimized\} onBusyChange=\{onBusyChange\} \/>/)
  assert.match(notes, /hasStoredMeetingChat/)
  assert.match(notes, /Continue meeting chat/)
})

test('recent recordings are a subtle jump target below primary meeting navigation', () => {
  const sidebar = source('components/organisms/NotetakerSidebar/index.tsx')
  assert.match(sidebar, /recentRecordingsRef/)
  assert.match(sidebar, /scrollIntoView\(\{ behavior: 'smooth', block: 'start' \}\)/)
  assert.match(sidebar, /className="notetaker-sidebar__recordings-jump"/)
  assert.match(sidebar, /aria-label="Recently saved recordings"/)
  assert.ok(
    sidebar.indexOf('notetaker-sidebar__coming-up') < sidebar.indexOf('aria-label="Recently saved recordings"'),
  )
})

test('goal and loop candidates surface as confirmation-first chat actions', () => {
  const chat = source('components/organisms/ClawdChat/index.tsx')
  assert.match(chat, /detectGoalLoopSuggestions/)
  assert.match(chat, /Review as a measurable goal/)
  assert.match(chat, /Review as a verifiable loop/)
  assert.match(chat, /Do not save anything yet/)
  assert.match(chat, /Do not activate anything yet/)
})

test('follow-up drafts use meeting substance and exclude all of the user identities', () => {
  const emails = source('utils/emails.tsx')
  const home = source('components/templates/Home/Home.tsx')
  const workspace = source('components/organisms/CenterWorkspace/index.tsx')
  assert.match(emails, /<strong>Key takeaways<\/strong>/)
  assert.match(emails, /<strong>Next steps<\/strong>/)
  assert.match(emails, /Decisions\|Key Decisions/)
  assert.doesNotMatch(emails, /Great meeting today/)
  for (const file of [home, workspace]) {
    assert.match(file, /meeting\?\.calendar_account_email/)
    assert.match(file, /getFollowUpRecipients\(participants, ownEmails\)/)
    assert.match(file, /replace\(\/\\\(\?\\s\*placeholder/)
  }
})

test('meeting selection and recording transitions keep the current window size', () => {
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  assert.match(notes, /const isMeetingRecording = recordingHandlers\.isRecording\(thread\.id\)/)
  assert.doesNotMatch(notes, /enterMeetingWindowLayout|\.setFullscreen\s*\(|\.maximize\s*\(|\.setSize\s*\(|\.setPosition\s*\(/)
})

test('upcoming meetings produce a native reminder without requiring proactive mode', () => {
  const app = source('App.tsx')
  const capture = source('utils/meetingCapture.ts')
  const notifications = source('utils/permissions/notification.tsx')

  assert.match(app, /import \{ sendNotification \} from 'src\/utils\/permissions\/notification'/)
  assert.match(
    app,
    /announcedMeetingCapturesRef\.current\.add\(key\)[\s\S]*?if \(!LOCAL_QA_SAFE\) \{[\s\S]*?void sendNotification\(\{[\s\S]*?title: 'Meeting starting soon'/,
  )
  assert.doesNotMatch(
    app,
    /announcedMeetingCapturesRef\.current\.add\(key\)[\s\S]{0,800}moltbot_proactive_mode/,
  )
  assert.match(capture, /requireMicWindow === false \? 5 \* 60 \* 1000/)
  assert.match(notifications, /await tauriSendNotification\(options\)/)
})

test('meeting chat handle resizes, toggles, and persists panel height', () => {
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const panel = source('components/organisms/MeetingNotesMode/MeetingChatPanel.tsx')
  const styles = source('main.css')
  assert.match(notes, /MEETING_CHAT_MIN_HEIGHT = 280/)
  assert.match(notes, /MEETING_CHAT_HEIGHT_STORAGE_KEY = 'knapsack:meeting-chat-height'/)
  assert.match(notes, /setPointerCapture\(event\.pointerId\)/)
  assert.match(notes, /drag\.startHeight \+ delta/)
  assert.match(notes, /localStorage\.setItem\(MEETING_CHAT_HEIGHT_STORAGE_KEY/)
  assert.match(panel, /onPointerDown=\{onResizePointerDown\}/)
  assert.match(panel, /onPointerMove=\{onResizePointerMove\}/)
  assert.match(panel, /onPointerUp=\{onResizePointerUp\}/)
  assert.match(panel, /onKeyDown=\{onResizeKeyDown\}/)
  assert.match(panel, /aria-label="Resize meeting chat\. Drag up to expand or down to collapse\."/)
  assert.doesNotMatch(panel, /chat-overlay-handle" aria-hidden="true"/)
  assert.match(styles, /\.notetaker-note__chat-overlay-handle[\s\S]*?cursor: ns-resize;/)
  assert.match(styles, /\.notetaker-note__chat-overlay--resizing/)
})

test('inline meeting chat owns the visible recording surface', () => {
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const spotlight = source('../src-tauri/src/spotlight.rs')
  assert.match(notes, /!recordingHandlers\.isAnyRecording \|\| \(isMeetingRecording && focused\)\s*\? 'hide_recording_indicator'\s*:\s*'restore_recording_indicator'/)
  assert.match(notes, /window.addEventListener\('focus', onFocus\)/)
  assert.match(notes, /window.addEventListener\('blur', onBlur\)/)
  assert.match(notes, /recordingHandlers\.isAnyRecording/)
  assert.match(notes, /void invoke\(command\)\.catch\(\(\) => \{\}\)/)
  assert.match(notes, /if \(isAnyRecordingRef\.current\) \{\s*void invoke\('restore_recording_indicator'\)\.catch\(\(\) => \{\}\)/)
  assert.match(spotlight, /pub fn restore_recording_indicator[\s\S]*?window\.show\(\)/)
  assert.doesNotMatch(spotlight.match(/pub fn restore_recording_indicator[\s\S]*?(?=\n\#\[tauri::command\]|$)/)?.[0] || '', /recording-indicator-show/)
})

test('meeting follow-up actions visibly expand and reliably refill Scout', () => {
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const panel = source('components/organisms/MeetingNotesMode/MeetingChatPanel.tsx')
  const chat = source('components/organisms/ClawdChat/index.tsx')
  assert.match(
    notes,
    /openActionItemInMeetingChat[\s\S]*?setMeetingChatInitialInput\(actionItemPrompt\(taskText\)\)[\s\S]*?setMeetingChatInputNonce[\s\S]*?expandMeetingChat\(\)[\s\S]*?dispatchMeetingChatLifecycle\(\{ type: 'open' \}\)/,
  )
  assert.match(notes, /onMinimize=\{\(\) => dispatchMeetingChatLifecycle\(\{ type: 'minimize' \}\)\}/)
  assert.match(panel, /hidden=\{minimized\}/)
  assert.match(panel, /foregroundActive=\{!minimized\}/)
  assert.doesNotMatch(panel, /active=\{!minimized\}/)
  assert.match(chat, /useVoiceDialogFocusTrap\(\{\s*active: ownsForeground && voiceSessionOpen/)
  assert.match(chat, /useForegroundNativeFileDropEvents\(\{\s*active: ownsForeground/)
  assert.match(chat, /if \(!ownsForeground\) return[\s\S]*?clawd-send-user/)
  assert.match(notes, /initialInputKey: meetingChatInputNonce/)
  assert.match(chat, /initialValueKey\?: number/)
  assert.match(chat, /\}, \[initialValue, initialValueKey, autoResize\]\)/)
  assert.match(chat, /initialValueKey=\{scheduleDraft\?\.key \?\? initialInputKey\}/)
})

test('isolated UI QA cannot schedule production automations or start a second gateway', () => {
  const app = source('App.tsx')
  const automations = source('hooks/automation/useAutomations.tsx')
  const localStorage = source('utils/KNLocalStorage.ts')
  const launcher = fs.readFileSync(path.join(__dirname, 'qa-dev-run.cjs'), 'utf8')
  assert.match(app, /const LOCAL_QA_SAFE =/)
  assert.match(app, /if \(!LOCAL_QA_SAFE\) \{[\s\S]*?await scheduleRuns\(userEmail\)/)
  assert.match(automations, /VITE_KNAPSACK_LOCAL_QA_SAFE !== '1'/)
  assert.match(localStorage, /if \(import\.meta\.env\.VITE_KNAPSACK_LOCAL_QA_SAFE === '1'\) return/)
  assert.match(launcher, /env\.KNAPSACK_QA_SKIP_GATEWAY = "1"/)
  assert.match(launcher, /assertGatewaySnapshotUnchanged\(gatewayBefore\)/)
  assert.doesNotMatch(launcher, /startDirectGateway|bootoutLaunchAgent|killStaleGateways|launchctl/)
})


test('explicit meeting starts open the event link while automatic capture stays browser-free', () => {
  const feed = source('hooks/feed/useFeed.tsx')
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const app = source('App.tsx')
  const sidebar = source('components/organisms/NotetakerSidebar/index.tsx')
  assert.match(feed, /options\?\.openMeetingLink\s*\? startCalendarRecordingAction\(item\.getCalendarEvent\(\), \(\) => startCalendarMeetingOnce\(item, options\?\.automatic\)\)/)
  assert.match(sidebar, /feed\.startCalendarMeeting\(item, \{ openMeetingLink: true \}\)/)
  assert.match(notes, /const handleRecordClick = \(isStart: boolean\) => isStart\s*\? startCalendarRecordingAction\(meeting/)
  assert.match(app, /feedRef\.current\.startCalendarMeeting\(item, \{ openMeetingLink: true \}\)/)
  const home = source('components/templates/Home/Home.tsx')
  assert.doesNotMatch(home, /startCalendarMeeting\(selected, \{ openMeetingLink: true \}\)/)
  const automaticCapture = app.slice(app.indexOf('const beginAutomaticMeetingCapture ='), app.indexOf('const beginAutomaticMeetingCapture =') + 1600)
  assert.match(automaticCapture, /startCalendarMeeting\(item, \{ automatic: !explicit \}\)/)
  assert.doesNotMatch(automaticCapture, /openMeetingLink: true/)
})


test('global recorder never starts the selected event, waits for ack, and opens active capture', async () => {
  const vm = require('node:vm')
  const home = source('components/templates/Home/Home.tsx')
  const start = home.indexOf('quickNoteActionRef.current = () => {')
  const end = home.indexOf('\n  useEffect(() => {', start)
  assert.ok(start >= 0 && end > start)
  const body = home.slice(start, end).trim()
  const calls = []
  let resolveStart
  const pending = new Promise(resolve => { resolveStart = resolve })
  const context = {
    quickNoteActionRef: {},
    recordingActionPending: false,
    recordingActionFailed: false,
    isAnyRecording: false,
    TabChoices: { Meeting: 'Meeting' },
    setCurrentTab: () => {},
    setMeetingSubView: () => {},
    handleErrorContact: message => { throw new Error(message) },
    recordingHandlers: { activeRecordingThreadId: 77, setIsRecording: (...args) => calls.push(['active', ...args]) },
    feed: {
      currentFeedItem: () => { throw new Error('must not read the selected event') },
      startCalendarMeeting: () => { throw new Error('must not start the selected event') },
      createNewMeeting: retry => { calls.push(['new', retry]); return pending },
      handleClickRecording: async id => { calls.push(['open', id]) },
    },
  }
  let ts
  try { ts = require('typescript') } catch { ts = require('../src-tauri/resources/clawdbot/node_modules/typescript') }
  const compiled = ts.transpileModule(body, {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.None },
  }).outputText
  vm.runInNewContext(compiled, context)
  context.quickNoteActionRef.current()
  assert.deepEqual(calls, [['new', false]])
  context.recordingActionPending = true
  context.quickNoteActionRef.current()
  assert.deepEqual(calls, [['new', false]])
  resolveStart({ threadId: 41 })
  await pending
  assert.deepEqual(calls, [['new', false], ['active', 41, true]])
  context.recordingActionPending = false
  context.isAnyRecording = true
  context.quickNoteActionRef.current()
  assert.deepEqual(calls.at(-1), ['open', 77])
  context.isAnyRecording = false
  context.recordingActionFailed = true
  context.feed.createNewMeeting = async retry => { calls.push(['new', retry]) }
  context.quickNoteActionRef.current()
  assert.deepEqual(calls.at(-1), ['new', true])
})

test('a failed ad-hoc capture retries its own note and waits for native confirmation', () => {
  const feed = source('hooks/feed/useFeed.tsx')
  const home = source('components/templates/Home/Home.tsx')
  const nav = source('components/organisms/NotetakerSidebar/index.tsx')
  const welcome = source('components/organisms/MeetingsTabView/index.tsx')
  assert.match(feed, /retryFailed && failedAdHocRef\.current\?\.owner === owner/)
  assert.match(feed, /if \(retry\)[\s\S]*?startAdHocCapture\(owner, retry\.item, retry\.threadId\)[\s\S]*?insertFeedItemAPI/)
  assert.match(feed, /await startRecord\(threadId, item\.id, 0, saveTranscript\)[\s\S]*?adHocOwnerRef\.current !== owner[\s\S]*?setIsRecording\(item, true\)/)
  assert.match(home, /'Starting…'[\s\S]*?'Open recording'[\s\S]*?'Retry recording' : 'New recording'/)
  assert.match(nav, /aria-busy=\{recordingActionPending\}/)
  assert.match(welcome, /onClick=\{onRecordingAction \?\?/)
  assert.doesNotMatch(welcome, />\s*\+ Quick note/)
})

test('meeting title spans the header and controls wrap on the metadata row', () => {
  const styles = source('main.css')
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  assert.match(styles, /\.notetaker-note__heading-layout > div\s*\{\s*width: 100%;/)
  assert.match(styles, /\.notetaker-note__meta\s*\{[^}]*display: flex;[^}]*align-items: center;[^}]*flex-wrap: wrap;/)
  assert.match(styles, /\.notetaker-note__record-controls\s*\{[^}]*max-width: 100%;[^}]*flex-wrap: wrap;/)
  const metadataRows = notes.split('className="notetaker-note__meta"').slice(1)
  assert.equal(metadataRows.length, 2)
  for (const row of metadataRows) {
    assert.match(row.slice(0, row.indexOf('</RecordControlPanel>') === -1 ? row.indexOf('isSynthesizing={isSynthesizing()}') + 36 : row.indexOf('</RecordControlPanel>')), /className="notetaker-note__record-controls"/)
  }
})

test('meeting date and attendee chips match the action buttons in height', () => {
  const styles = source('main.css')
  assert.match(styles, /\.notetaker-note__heading \.notetaker-note__meta-item,\s*\.notetaker-note__record-controls button,\s*\.meeting-link-button\s*\{\s*min-height: 36px;/)
  assert.doesNotMatch(styles, /\.notetaker-note__heading \.notetaker-note__meta-item\s*\{[^}]*min-height:/)
})

test('brief actions share a row and catch-up submits only the visible question', () => {
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  assert.match(notes, /brief-drawer-actions[\s\S]*?brief-drawer-refresh[\s\S]*?Refresh brief[\s\S]*?brief-drawer-miss/)
  assert.match(notes, /setMeetingChatSubmitRequest\(\{ id: Date\.now\(\), text: 'What did I miss\?' \}\)/)
  assert.doesNotMatch(notes, /What did I miss\? First state|What did I miss\? Summarize only/)
})

test('the recording status replaces the sidebar record action in both layouts, not the app header', () => {
  const home = source('components/templates/Home/Home.tsx')
  const sidebar = source('components/organisms/NotetakerSidebar/index.tsx')
  const controls = source('components/molecules/HeaderRecording/index.tsx')
  assert.doesNotMatch(home, /<HeaderRecording/)
  assert.match(home, /activeRecordingThreadId=\{recordingHandlers.activeRecordingThreadId\}/)
  assert.match(sidebar, /<HeaderRecording[^\n]+compact[^\n]+onOpenMeeting=\{onQuickNote\}/)
  assert.match(sidebar, /notetaker-sidebar__bottom"[\s\S]*?<HeaderRecording[^\n]+onOpenMeeting=\{onQuickNote\}/)
  assert.match(sidebar, /activeRecordingThreadId == null && <button/)
  assert.match(controls, /onClick=\{onOpenMeeting\}/)
  assert.match(controls, /disabled=\{stopPending \|\| !captureId\}/)
  assert.match(controls, /invoke\('emit_stop_events', \{ captureId \}\)/)
})

test('external indicator is vertical in both the web view and native window', () => {
  const pill = source('components/molecules/RecordingIndicator/index.tsx')
  const native = source('../src-tauri/src/main.rs')
  assert.match(pill, /flexDirection: 'column'/)
  assert.match(pill, /width: 25, height: 25, flexShrink: 0, objectFit: 'contain'/)
  assert.match(native, /"recording-indicator",[\s\S]*?\.inner_size\(64\.0, if cfg!\(target_os = "macos"\) \{ 146\.0 \} else \{ 112\.0 \}\)/)
})

test('the mic meter belongs to the active-recording status', () => {
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  assert.equal(notes.match(/aria-label="Live microphone signal"/g)?.length, 1)
  assert.match(notes, /recordingStatusBadge = isMeetingRecording[\s\S]*?meta-item--recording[\s\S]*?recording-meter[\s\S]*?Live microphone signal/)
  assert.equal(notes.match(/\{recordingStatusBadge\}/g)?.length, 2)
})


test('active capture keeps a visible finish-and-generate action and uses the normal stop handoff', () => {
  const app = source('App.tsx')
  assert.match(app, /\{isAnyRecording \? \([\s\S]*?onClick=\{\(\) => void finishActiveRecording\(\)\}[\s\S]*?Stop & generate notes/)
  assert.match(app, /const finishActiveRecording = async \(\) => \{[\s\S]*?if \(!isAnyRecording \|\| !activeCaptureId \|\| finishRecordingFlight\.current\) return[\s\S]*?await invoke\('emit_stop_events', \{ captureId: activeCaptureId \}\)/)
  assert.doesNotMatch(app, /setTimeout\(\(\) => setMeetingCaptureNotice\(null\), 6500\)/)
})

test('native Stop events and renderer POST remain bound to the same capture generation', () => {
  const native = source('../src-tauri/src/audio/audio.rs')
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const context = source('components/organisms/MeetingNotesMode/RecordingContext.tsx')
  const api = source('api/recording.tsx')
  assert.match(native, /"stop_recording", json!\(\{ "threadId": thread_id, "captureId": expected_gate.capture_id\(\) \}\)/)
  assert.match(native, /resolve_bound_stop_gate\(&recording_state, data.thread_id, data.capture_id.as_deref\(\)\)/)
  assert.match(native, /finalize_recording\(data, &recording_state, &app_handle, Some\(&gate\)\)/)
  assert.match(notes, /statusDisable.captureId !== captureId/)
  assert.match(notes, /requestStopRecording\('Automatic', captureId\)/)
  assert.match(context, /stopRecord\(threadId, saveTranscript, eventId, captureId\)/)
  assert.match(api, /capture_id: captureId/)
})

test('all Stop controls carry the displayed generation, never a freshly resolved replacement', () => {
  const app = source('App.tsx')
  const native = source('../src-tauri/src/audio/audio.rs')
  const pill = source('components/molecules/RecordingIndicator/index.tsx')
  const notes = source('components/organisms/MeetingNotesMode/index.tsx')
  const spotlight = source('../src-tauri/src/spotlight.rs')
  assert.match(app, /stopMeetingNotificationRef.current\(captureId\)/)
  assert.match(app, /openNotificationWindow\(\s*captureId,/)
  assert.match(notes, /const captureId = expectedCaptureId \|\| recordingHandlers.activeCaptureId/)
  assert.match(native, /if gate.capture_id\(\) != capture_id/)
  assert.match(pill, /invoke\('emit_stop_events', \{ captureId \}\)/)
  assert.match(pill, /if \(!active\) await invoke\('hide_inactive_recording_indicator'\)/)
  assert.match(spotlight, /fn hide_inactive_recording_indicator[\s\S]*?RECORDING_LIFECYCLE_LOCK.lock\(\)[\s\S]*?capture_is_active\(\) \{ return; \}/)
})
