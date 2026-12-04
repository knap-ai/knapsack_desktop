import {
  parseTags,
  type RelationshipSource,
  type Workspace,
  type WorkspaceDocument,
} from 'src/api/workspaces'

export function workspaceDisplayName(
  workspace: Pick<Workspace, 'name' | 'entityType'>,
  resolved?: string | null,
): string {
  for (const value of [workspace.name, resolved]) {
    const name = value
      ?.trim()
      .replace(/^(.+?)\s*<[^>]+@[^>]+>$/, '$1')
      .trim()
    if (name && !name.includes('@') && !/^Unnamed contact$/i.test(name)) return name
  }
  return workspace.entityType === 'person' ? 'Unnamed contact' : 'Untitled project'
}

type SavedEvidence = { document: WorkspaceDocument; evidence: RelationshipSource }
type StoryBeat = { summary: string; source: SavedEvidence }

/** Convert only an exact source sender's opening subject; leave quotes,
 * ambiguous grammar and other references alone. Stored summaries never change. */
function readerPerspective(summary: string, source: RelationshipSource): string {
  const name = source.readerSenderName
  if (!source.available || source.kind !== 'email' || !name ||
      !summary.startsWith(name + ' ')) return summary

  const predicate = summary.slice(name.length + 1)
  const verb = predicate.match(/^(is|was|has|requests|asks|writes|proposes|follows up|sent|asked|requested|wrote|proposed|followed up|shared|confirmed|replied|offered|suggested)\b/)
  if (!verb) return summary
  const readerForm = { is: 'are', was: 'were', has: 'have', requests: 'request',
    asks: 'ask', writes: 'write', proposes: 'propose', 'follows up': 'follow up' } as Record<string, string>
  return 'You ' + (readerForm[verb[0]] ?? verb[0]) + predicate.slice(verb[0].length)
}

export interface RelationshipMilestone {
  id: string
  title: string
  beats: StoryBeat[]
  lastDate: number | null
  date: number | null
  dateKind: RelationshipSource['dateKind']
  significance: 'major' | 'notable' | 'touchpoint'
  sources: SavedEvidence[]
}

/** Suggested visual weight, never a claim that a proposed deal actually closed. */
function significance(doc: WorkspaceDocument): RelationshipMilestone['significance'] {
  const text = [doc.documentName, ...parseTags(doc.tags), ...parseTags(doc.autoTags)].join(' ')
  if (
    /\b(kick[ -]?off|signed|launch|milestone|agreement|partnership|approved|contract|decision|handover)\b/i.test(
      text,
    )
  )
    return 'major'
  if (/\b(review|proposal|planning|introduction|roadmap|workshop|budget|qbr)\b/i.test(text))
    return 'notable'
  return 'touchpoint'
}

export function buildRelationshipTimeline(
  documents: WorkspaceDocument[],
  evidence: RelationshipSource[],
): RelationshipMilestone[] {
  const byId = new Map(evidence.map(source => [source.documentId, source]))
  const seen = new Set<string>()
  const groups = new Map<string, RelationshipMilestone>()
  const weight = { touchpoint: 0, notable: 1, major: 2 }
  for (const doc of documents) {
    if (doc.id == null) continue
    const source = byId.get(doc.id)
    if (!source) continue
    const identity = `${doc.sourceType || 'manual'}:${doc.sourceId || doc.id}:${source.account || ''}`
    if (seen.has(identity)) continue
    seen.add(identity)
    const date = source.occurredAt && Number.isFinite(source.occurredAt) ? source.occurredAt : null
    const title = doc.documentName.trim() || 'Untitled saved item'
    const account = source.account?.trim().toLowerCase() || null
    // Exact Gmail thread identity can group several weeks without mixing
    // mailboxes or collapsing the same recurring meeting across occurrences.
    let thread: string | undefined
    if (source.kind === 'email' && source.url && account) {
      try {
        const url = new URL(source.url)
        if (url.protocol === 'https:' && url.hostname === 'mail.google.com' &&
            !url.username && !url.password && url.searchParams.get('authuser')?.toLowerCase() === account) {
          thread = url.hash.match(/^#all\/([^/?#]+)$/)?.[1]
        }
      } catch { /* Unverified links do not establish a common thread. */ }
    }
    const key = date && thread
      ? JSON.stringify(['mail', account, thread, new Date(date * 1000).toISOString().slice(0, 7)])
      : `document:${doc.id}`
    const rank = significance(doc)
    const current = groups.get(key)
    if (current) {
      current.sources.push({ document: doc, evidence: source })
      if (date && (!current.date || date < current.date)) current.date = date
      if (weight[rank] > weight[current.significance]) current.significance = rank
    } else
      groups.set(key, {
        id: key,
        title: title.replace(/^(?:(?:re|fw|fwd):\s*)+/i, ''),
        beats: [],
        lastDate: date,
        date,
        dateKind: source.dateKind,
        significance: rank,
        sources: [{ document: doc, evidence: source }],
      })
  }
  for (const item of groups.values()) {
    item.sources.sort((a, b) => (a.evidence.occurredAt ?? Infinity) -
      (b.evidence.occurredAt ?? Infinity) || a.evidence.documentId - b.evidence.documentId)
    // Use the earliest available subject for the chapter even if Documents
    // lists the workspace's saved records in reverse order.
    item.title = item.sources[0].document.documentName.trim().replace(/^(?:(?:re|fw|fwd):\s*)+/i, '') || item.title
    item.lastDate = item.sources[item.sources.length - 1].evidence.occurredAt ?? item.date
    const seenSummaries = new Set<string>()
    const beats: StoryBeat[] = []
    for (const source of item.sources) {
      const original = source.document.summary?.trim()
      if (!original || seenSummaries.has(original)) continue
      seenSummaries.add(original)
      const summary = readerPerspective(original, source.evidence)
      beats.push({ summary, source })
    }
    // Show the opening and the two most recent distinct updates. Keep every
    // original accessible; don't imply omitted or unsaved replies never happened.
    item.beats = beats.length > 3 ? [beats[0], ...beats.slice(-2)] : beats
  }
  return [...groups.values()].sort(
    (a, b) => (a.date ?? Infinity) - (b.date ?? Infinity) || a.id.localeCompare(b.id),
  )
}

export function safeTimelineDestination(
  value: string | null,
  documentType?: string | null,
): { kind: 'web' | 'file'; value: string } | null {
  if (!value || Array.from(value).some(char => char.charCodeAt(0) < 32)) return null
  try {
    const url = new URL(value)
    if (
      !['https:', 'http:'].includes(url.protocol) ||
      url.username ||
      url.password ||
      /^(?:localhost|127\.|0\.|\[?::1\]?)/i.test(url.hostname)
    )
      return null
    return { kind: 'web', value: url.href }
  } catch {
    /* Local documents open only on an explicit click. */
  }
  if (
    (value.startsWith('/') || /^[A-Za-z]:[\\/]/.test(value)) &&
    (documentType === 'folder' ||
      /\.(?:pdf|docx?|xlsx?|pptx?|txt|md|csv|rtf|png|jpe?g)$/i.test(value))
  )
    return { kind: 'file', value }
  return null
}
