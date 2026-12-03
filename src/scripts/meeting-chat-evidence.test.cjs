const assert = require('node:assert/strict')
const { test } = require('node:test')
const { readFileSync } = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')
const ts = require('typescript')
const src = path.join(__dirname, '../src')
const meeting = readFileSync(path.join(src, 'components/organisms/MeetingNotesMode/index.tsx'), 'utf8')
const chat = readFileSync(path.join(src, 'components/organisms/ClawdChat/index.tsx'), 'utf8')
const source = readFileSync(path.join(src, 'utils/meetingChatEvidence.ts'), 'utf8')
const exportsObject = {}
vm.runInNewContext(ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText, { exports: exportsObject })
const { meetingChatNotesSection, meetingChatBriefSection } = exportsObject

test('meeting view puts current note evidence ahead of long prep and metadata', () => {
  const context = meeting.slice(meeting.indexOf('const meetingChatContext ='), meeting.indexOf('// Completed meetings should'))
  assert.ok(context.indexOf('meetingChatNotesSection(notesMarkdown)') >= 0)
  assert.ok(context.indexOf('meetingChatNotesSection(notesMarkdown)') < context.indexOf('meetingChatBriefSection(briefPrepContent)'))
  assert.match(context, /\}, \[.*notesMarkdown/)
  const budget = Number(chat.match(/MAX_AGENT_PERSONA_CONTEXT_CHARS = ([\d_]+)/)[1].replaceAll('_', ''))
  const mark = 'Decided today: retain the draft.'
  const composed = ['Meeting chat. Thread id: 44.', meetingChatNotesSection(mark), meetingChatBriefSection('b'.repeat(20000)), 'd'.repeat(20000)].join('\n')
  assert.ok(composed.slice(0, budget).includes(mark))
  assert.ok(!meetingChatNotesSection('new note after save').includes(mark))
})

test('notes and brief are independently bounded and empty notes are explicit', () => {
  assert.ok(meetingChatNotesSection('n'.repeat(8192)).length < 2350)
  assert.ok(meetingChatBriefSection('b'.repeat(8192)).length < 900)
  assert.match(meetingChatNotesSection(' '), /No notes yet/)
  assert.match(meetingChatNotesSection('n'.repeat(8192)), /read the full local meeting/)
  assert.match(meeting, /context: meetingChatContext.replace\(\x60\$\{meetingChatNotesSection\(notesMarkdown\)\}\\n\x60, ''\)/)
})
