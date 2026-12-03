const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const test = require('node:test')

const recordingContextPath = path.resolve(
  __dirname,
  '..',
  'src/components/organisms/MeetingNotesMode/RecordingContext.tsx',
)
const meetingNotesModePath = path.resolve(
  __dirname,
  '..',
  'src/components/organisms/MeetingNotesMode/index.tsx',
)
const notesApiPath = path.resolve(__dirname, '..', 'src-tauri/src/api/notes.rs')

test('a backend-confirmed automatic stop queues meeting-note synthesis', () => {
  const source = fs.readFileSync(recordingContextPath, 'utf8')

  assert.match(source, /let backendConfirmedStop = false/)
  assert.match(
    source,
    /await stopRecord\([\s\S]*?backendConfirmedStop = true[\s\S]*?if \(backendConfirmedStop\) \{[\s\S]*?const persistedNotes = await fetchNotes\(\)[\s\S]*?persistedNotes \?\? notesMarkdown/,
  )
  assert.match(source, /if \(onConfirmedStop\) \{\s*if \(backendConfirmedStop\) onConfirmedStop\(\)/)
  const view = fs.readFileSync(meetingNotesModePath, 'utf8')
  assert.match(view, /finalizedNotesHandoff\.confirmed\(stopThreadId,/)
  assert.match(view, /const draft = await fetchNotes\(undefined, true\)[\s\S]*?finalizedNotesHandoff\.claim\(finalizedReceipt, finalizedReceipt\)[\s\S]*?recordingHandlers\.generateNotes\(/)
  assert.doesNotMatch(source, /if \(wasRecording && stopSucceeded\) \{\s*await generateNotes/)
})

test('opening a recorded meeting never regenerates notes as a navigation side effect', () => {
  const source = fs.readFileSync(meetingNotesModePath, 'utf8')
  const notesApiSource = fs.readFileSync(notesApiPath, 'utf8')

  const fetchNotesBody = source.match(/const fetchNotes = async[\s\S]*?\n  const checkTranscriptSaved = async/)?.[0] || ''
  assert.match(fetchNotesBody, /typeof data\.data\.exists !== 'boolean'/)
  assert.match(fetchNotesBody, /const notesExist\s*=\s*data\.data\.exists/)
  assert.doesNotMatch(fetchNotesBody, /generateNotes\(/)
  assert.doesNotMatch(source, /missingNotesRecoveryTriggeredRef/)
  assert.match(notesApiSource, /struct GetNotesResponse \{[\s\S]*?exists: bool/)
  assert.match(notesApiSource, /let exists = notes\.is_some\(\)/)
})

test('note generation exposes one inline progress treatment', () => {
  const source = fs.readFileSync(meetingNotesModePath, 'utf8')
  const styles = fs.readFileSync(path.resolve(__dirname, '..', 'src/main.css'), 'utf8')

  assert.doesNotMatch(source, /notetaker-note__post-meeting-banner/)
  assert.doesNotMatch(source, /notetaker-note__processing-pill/)
  assert.doesNotMatch(source, /notetaker-note__post-meeting-line/)
  assert.doesNotMatch(source, /notetaker-note__post-meeting-wave/)
  assert.doesNotMatch(styles, /notetaker-note__post-meeting-banner/)
  assert.doesNotMatch(styles, /notetaker-note__processing-pill/)
  assert.doesNotMatch(styles, /notetaker-note__post-meeting-line/)
  assert.doesNotMatch(styles, /notetaker-note__post-meeting-wave/)
  assert.match(source, /Stream synthesized notes into the page as they arrive/)
  assert.match(source, /notetaker-note__processing/)
})

test('meeting brief collapses when note generation begins', () => {
  const source = fs.readFileSync(meetingNotesModePath, 'utf8')

  assert.match(
    source,
    /React\.useLayoutEffect\(\(\) => \{\s*if \(showNotesProcessing\) \{\s*setBriefPrepExpanded\(false\)\s*\}\s*\}, \[showNotesProcessing, thread\.id\]\)/,
  )
  assert.match(source, /onClick=\{\(\) => setBriefPrepExpanded\(prev => !prev\)\}/)
})

test('meeting navigation clears notes and rejects a late response from the previous meeting', async () => {
  const source = fs.readFileSync(meetingNotesModePath, 'utf8')

  assert.match(
    source,
    /React\.useLayoutEffect\(\(\) => \{[\s\S]*?setNotesMarkdown\(''\)[\s\S]*?editor\?\.commands\.setContent\('', false\)[\s\S]*?}, \[thread\.id\]\)/,
  )
  assert.match(source, /const notesController = new AbortController\(\)/)
  assert.match(source, /void fetchNotes\(notesController\.signal\)/)
  assert.match(source, /notesController\.abort\(\)/)
  assert.match(source, /aborted:signal\?\.aborted === true/)
  assert.match(source, /sameMeeting:activeNotesThreadIdRef\.current === requestedThreadId && notesViewEpoch\.current === viewEpoch/)
  assert.match(source, /if \(outcome === 'ignore'\) return null/)
  const gate = fs.readFileSync(path.join(path.dirname(meetingNotesModePath), 'meetingNotesReadAdmission.ts'), 'utf8')
  assert.match(gate, /if \(s\.aborted \|\| !s\.sameMeeting \|\| !s\.sameProfile \|\| !s\.sameEdit\)\s*return s\.forSynthesis \? 'reject-synthesis' : 'ignore'/)

  let activeThreadId = 1
  let renderedNotes = ''
  const deferred = () => {
    let resolve
    const promise = new Promise(done => { resolve = done })
    return { promise, resolve }
  }
  const firstMeeting = deferred()
  const secondMeeting = deferred()

  const loadNotes = async (threadId, request) => {
    const notes = await request.promise
    if (activeThreadId !== threadId) return
    renderedNotes = notes
  }

  const firstLoad = loadNotes(1, firstMeeting)
  activeThreadId = 2
  renderedNotes = ''
  const secondLoad = loadNotes(2, secondMeeting)

  secondMeeting.resolve('Notes for meeting two')
  await secondLoad
  firstMeeting.resolve('Private notes for meeting one')
  await firstLoad

  assert.equal(renderedNotes, 'Notes for meeting two')
})
