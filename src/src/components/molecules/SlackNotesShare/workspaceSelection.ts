import type { SlackNotesDestination, SlackNotesWorkspace } from 'src/api/slackNotes'

export function uniqueSlackWorkspaces(rows: SlackNotesWorkspace[]) {
  const counts = new Map<string, number>()
  for (const row of rows) counts.set(row.accountId, (counts.get(row.accountId) || 0) + 1)
  return rows.filter(row => !row.unavailable && !!row.accountId && !!row.teamId && counts.get(row.accountId) === 1)
}

export function selectSlackWorkspace(rows: SlackNotesWorkspace[], saved?: SlackNotesDestination) {
  const eligible = uniqueSlackWorkspaces(rows)
  if (saved) {
    const account = eligible.find(row => row.accountId === saved.accountId && row.teamId === saved.teamId)
    return { account, useSaved: !!account }
  }
  return { account: eligible.length === 1 ? eligible[0] : undefined, useSaved: false }
}
