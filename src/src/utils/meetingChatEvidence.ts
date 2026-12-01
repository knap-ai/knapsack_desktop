// These budgets fit inside ClawdChat's 6,000-character context-prefix limit
// after reserving space for routing guidance and meeting identity.
function excerpt(value: string, limit: number, label: string) {
  if (value.length <= limit) return value
  const notice = `\n[${label} excerpt; read the full local meeting source if needed.]`
  return value.slice(0, limit - notice.length).trimEnd() + notice
}

export function meetingChatNotesSection(notes: string) {
  return `Current notes:\n${excerpt(notes.trim() || 'No notes yet.', 2300, 'Notes')}`
}

export function meetingChatBriefSection(brief: string) {
  return `Current meeting brief:\n${excerpt(brief.trim() || 'No brief is available yet.', 850, 'Brief')}`
}
