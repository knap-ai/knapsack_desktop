import ContactPhoto from 'src/components/atoms/ContactPhoto'
import { getProfileRevision, PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { open } from '@tauri-apps/api/dialog'
import RelationshipTimeline from './RelationshipTimeline'
import { workspaceDisplayName } from 'src/utils/relationshipTimeline'
import { getWorkspaceTimeline, type RelationshipEvidence, type RelationshipSource } from 'src/api/workspaces'
import {
  Workspace,
  WorkspaceDocument,
  getWorkspace,
  updateWorkspace,
  addDocumentToWorkspace,
  removeDocumentFromWorkspace,
  parseTags,
} from '../../../api/workspaces'
import { KN_API_STREAM_LLM_COMPLETE, KN_API_GET_USER_EMAIL } from '../../../utils/constants'

const SUMMARY_CACHE_PREFIX = 'knap.library.summary.'
const DOC_SUMMARY_CACHE_PREFIX = 'knap.library.docsummary.'

interface WorkspaceViewProps {
  workspace: Workspace
  photoOwner?: string
  onBack: () => void
  onOpenCalendarSource?: (source: RelationshipSource) => Promise<void>
  onOpenPersonChat?: (workspace: Workspace) => void
}

function WorkspaceView({ workspace, photoOwner = '', onBack, onOpenPersonChat, onOpenCalendarSource }: WorkspaceViewProps) {
  const [currentWorkspace, setCurrentWorkspace] = useState<Workspace>(workspace)
  const [documents, setDocuments] = useState<WorkspaceDocument[]>(workspace.documents ?? [])
  const [view, setView] = useState<'timeline' | 'documents'>(['person', 'project'].includes(workspace.entityType || '') ? 'timeline' : 'documents')
  const [timeline, setTimeline] = useState<RelationshipEvidence | null>(null)
  const [timelineLoading, setTimelineLoading] = useState(true)
  const [timelineError, setTimelineError] = useState(false)
  const [timelineRetry, setTimelineRetry] = useState(0)
  const displayName = workspaceDisplayName(currentWorkspace, timeline?.displayName)
  const mountedProfile = useRef(getProfileRevision())
  useEffect(() => {
    if (mountedProfile.current !== getProfileRevision()) return
    const controller = new AbortController()
    const revision = mountedProfile.current
    const invalidate = () => {
      controller.abort()
      setTimeline(null)
      setTimelineError(true)
      setTimelineLoading(false)
    }
    window.addEventListener(PROFILE_CHANGED_EVENT, invalidate)
    setTimelineLoading(true); setTimelineError(false); setTimeline(null)
    getWorkspaceTimeline(workspace.uuid, controller.signal).then(result => {
      if (!controller.signal.aborted && revision === getProfileRevision()) setTimeline(result)
    }).catch(() => { if (!controller.signal.aborted) setTimelineError(true) })
      .finally(() => { if (!controller.signal.aborted) setTimelineLoading(false) })
    return () => {
      controller.abort()
      window.removeEventListener(PROFILE_CHANGED_EVENT, invalidate)
    }
  }, [workspace.uuid, timelineRetry])
  const [searchQuery, setSearchQuery] = useState('')
  const [activeSearchQuery, setActiveSearchQuery] = useState('')
  const [isDragging, setIsDragging] = useState(false)
  const [isEditing, setIsEditing] = useState(false)
  const [editName, setEditName] = useState(workspace.name)
  const [editDescription, setEditDescription] = useState(workspace.description ?? '')
  const [activeTagFilter, setActiveTagFilter] = useState<string | null>(null)
  const [isSummarizing, setIsSummarizing] = useState(false)
  const [overallSummary, setOverallSummary] = useState<string | null>(() => {
    try {
      const raw = localStorage.getItem(SUMMARY_CACHE_PREFIX + workspace.uuid + '.overall')
      return raw ? raw : null
    } catch { return null }
  })
  const [docSummaries, setDocSummaries] = useState<Record<number, string>>(() => {
    try {
      const raw = localStorage.getItem(DOC_SUMMARY_CACHE_PREFIX + workspace.uuid)
      return raw ? JSON.parse(raw) : {}
    } catch { return {} }
  })
  const dropRef = useRef<HTMLDivElement>(null)

  // Load AI-generated card summary from localStorage (written by WorkspacesList).
  const aiSummary = useMemo(() => {
    try {
      const raw = localStorage.getItem(SUMMARY_CACHE_PREFIX + workspace.uuid)
      if (raw) return JSON.parse(raw) as { summary: string; nextAction: string }
    } catch { /* no-op */ }
    return null
  }, [workspace.uuid])

  const refreshWorkspace = useCallback(async () => {
    try {
      const res = await getWorkspace(currentWorkspace.uuid)
      if (res.success && res.data) {
        setCurrentWorkspace(res.data)
        setDocuments(res.data.documents ?? [])
      }
    } catch (err) {
      console.error('Failed to refresh workspace:', err)
    }
  }, [currentWorkspace.uuid])

  useEffect(() => {
    refreshWorkspace()
  }, [refreshWorkspace])

  /** Collect all unique tags across documents for the filter bar. */
  const allTags = useMemo(() => {
    const tagSet = new Set<string>()
    for (const doc of documents) {
      for (const tag of parseTags(doc.autoTags)) tagSet.add(tag)
      for (const tag of parseTags(doc.tags)) tagSet.add(tag)
    }
    return [...tagSet].sort()
  }, [documents])

  /** Filter documents by active tag and/or search query. */
  const filteredDocuments = useMemo(() => {
    let result = documents
    if (activeTagFilter) {
      result = result.filter(doc => {
        const docTags = [...parseTags(doc.autoTags), ...parseTags(doc.tags)]
        return docTags.includes(activeTagFilter)
      })
    }
    if (activeSearchQuery.trim()) {
      const q = activeSearchQuery.toLowerCase()
      result = result.filter(doc =>
        doc.documentName.toLowerCase().includes(q) ||
        (doc.summary?.toLowerCase().includes(q)) ||
        parseTags(doc.autoTags).some(t => t.toLowerCase().includes(q)) ||
        parseTags(doc.tags).some(t => t.toLowerCase().includes(q)),
      )
    }
    return result
  }, [documents, activeTagFilter, activeSearchQuery])

  const handleAddFiles = async () => {
    try {
      const selected = await open({
        multiple: true,
        filters: [
          {
            name: 'Documents',
            extensions: ['pdf', 'txt', 'md', 'doc', 'docx', 'csv', 'json', 'html', 'xml', 'rtf'],
          },
          {
            name: 'All Files',
            extensions: ['*'],
          },
        ],
      })

      if (!selected) return

      const files = Array.isArray(selected) ? selected : [selected]
      for (const filePath of files) {
        const fileName = filePath.split(/[/\\]/).pop() ?? filePath
        const ext = fileName.split('.').pop()?.toLowerCase() ?? ''
        await addDocumentToWorkspace(currentWorkspace.uuid, fileName, filePath, ext)
      }
      await refreshWorkspace()
      setTimelineRetry(value => value + 1)
    } catch (err) {
      console.error('Failed to add files:', err)
    }
  }

  const handleAddFolder = async () => {
    try {
      const selected = await open({
        directory: true,
        multiple: false,
      })

      if (!selected || typeof selected !== 'string') return

      // Add the folder path as a document entry
      const folderName = selected.split(/[/\\]/).pop() ?? selected
      await addDocumentToWorkspace(currentWorkspace.uuid, folderName, selected, 'folder')
      await refreshWorkspace()
      setTimelineRetry(value => value + 1)
    } catch (err) {
      console.error('Failed to add folder:', err)
    }
  }

  const handleRemoveDocument = async (docId: number) => {
    try {
      const res = await removeDocumentFromWorkspace(currentWorkspace.uuid, docId)
      if (res.success) {
        setDocuments(prev => prev.filter(d => d.id !== docId))
      }
    } catch (err) {
      console.error('Failed to remove document:', err)
    }
  }

  const handleSearch = () => {
    setActiveSearchQuery(searchQuery)
  }

  const handleClearSearch = () => {
    setSearchQuery('')
    setActiveSearchQuery('')
  }

  const streamLLM = async (prompt: string): Promise<string> => {
    let userEmail = ''
    try {
      const r = await fetch(KN_API_GET_USER_EMAIL)
      if (r.ok) userEmail = (await r.json()).email ?? ''
    } catch { /* no-op */ }

    const response = await fetch(KN_API_STREAM_LLM_COMPLETE, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ user_email: userEmail, user_name: '', prompt, semantic_search_query: null, documents: [], is_local: false }),
    })
    if (!response.ok || !response.body) return ''
    const reader = response.body.getReader()
    const decoder = new TextDecoder()
    let text = ''
    while (true) {
      const { done, value } = await reader.read()
      if (done) break
      for (const line of decoder.decode(value, { stream: true }).split('\n')) {
        if (!line.startsWith('data: ') || line.trim() === 'data: [DONE]') continue
        try { text += JSON.parse(line.slice(6)).choices[0].text } catch { /* malformed */ }
      }
    }
    return text.trim()
  }

  const handleSummarize = async () => {
    if (isSummarizing || documents.length === 0) return
    setIsSummarizing(true)
    try {
      const docList = documents.map(d => `- ${d.documentName}`).join('\n')

      // Overall 2-sentence summary
      const overallText = await streamLLM(
        `You are summarizing a collection called "${currentWorkspace.name}".\n` +
        `It contains these documents:\n${docList}\n\n` +
        `Write exactly 2 sentences summarizing what this collection is about and why it matters. ` +
        `Be specific and concise. Reply with only the 2 sentences, no preamble.`
      )
      if (overallText) {
        setOverallSummary(overallText)
        localStorage.setItem(SUMMARY_CACHE_PREFIX + workspace.uuid + '.overall', overallText)
      }

      // Per-document 1-sentence summaries
      const newDocSummaries: Record<number, string> = { ...docSummaries }
      for (const doc of documents) {
        if (!doc.id) continue
        const hint = [doc.documentName, doc.summary, doc.documentPath].filter(Boolean).join(' | ')
        const oneSentence = await streamLLM(
          `Write exactly 1 sentence summarizing this document: "${hint}". ` +
          `Be specific. Reply with only the sentence, no preamble.`
        )
        if (oneSentence && doc.id) {
          newDocSummaries[doc.id] = oneSentence
        }
      }
      setDocSummaries(newDocSummaries)
      localStorage.setItem(DOC_SUMMARY_CACHE_PREFIX + workspace.uuid, JSON.stringify(newDocSummaries))
    } finally {
      setIsSummarizing(false)
    }
  }

  const handleSaveEdit = async () => {
    try {
      const res = await updateWorkspace(
        currentWorkspace.uuid,
        editName.trim(),
        editDescription.trim() || undefined,
      )
      if (res.success && res.data) {
        setCurrentWorkspace(res.data)
      }
      setIsEditing(false)
    } catch (err) {
      console.error('Failed to update workspace:', err)
    }
  }

  // Drag and drop handlers
  const handleDragOver = useCallback((e: React.DragEvent) => {
    e.preventDefault()
    e.stopPropagation()
    setIsDragging(true)
  }, [])

  const handleDragLeave = useCallback((e: React.DragEvent) => {
    e.preventDefault()
    e.stopPropagation()
    setIsDragging(false)
  }, [])

  const handleDrop = useCallback(
    async (e: React.DragEvent) => {
      e.preventDefault()
      e.stopPropagation()
      setIsDragging(false)

      const files = e.dataTransfer.files
      if (files.length === 0) return

      for (let i = 0; i < files.length; i++) {
        const file = files[i]
        const ext = file.name.split('.').pop()?.toLowerCase() ?? ''
        await addDocumentToWorkspace(
          currentWorkspace.uuid,
          file.name,
          (file as any).path ?? undefined,
          ext,
        )
      }
      await refreshWorkspace()
      setTimelineRetry(value => value + 1)
    },
    [currentWorkspace.uuid, refreshWorkspace],
  )

  const formatDate = (timestamp: number | null) => {
    if (!timestamp) return ''
    return new Date(timestamp * 1000).toLocaleDateString()
  }

  /** Icon for document type / source. */
  const docIcon = (doc: WorkspaceDocument) => {
    // Source type takes priority — added by the library curator.
    switch (doc.sourceType) {
      case 'email': return '\u2709\uFE0F' // envelope
      case 'calendar': return '\uD83D\uDCC5' // calendar
      case 'meeting': return '\uD83C\uDFA4' // microphone
      case 'drive': return '\uD83D\uDCC4' // page
      case 'local_file': return '\uD83D\uDCBB' // laptop
      case 'chat_output': return '\uD83D\uDCAC' // speech bubble
    }
    if (doc.documentType === 'chat_output') return '\uD83D\uDCAC' // speech bubble
    if (doc.documentType === 'folder') return '\uD83D\uDCC2' // open folder
    return '\uD83D\uDCC4' // page
  }

  return (
    <div className="relationship-workspace flex flex-col p-6 h-full">
      {/* Back button and header */}
      <div className="flex items-center gap-3 mb-2">
        <button
          className="text-sm text-gray-500 hover:text-gray-800 flex items-center gap-1 transition-colors"
          onClick={onBack}
        >
          &larr; Back
        </button>
      </div>

      {/* Workspace header */}
      {isEditing ? (
        <div className="mb-6">
          <input
            type="text"
            className="font-semibold text-2xl border border-gray-300 rounded-md px-2 py-1 w-full mb-2 focus:outline-none focus:ring-2 focus:ring-blue-500"
            value={editName}
            onChange={e => setEditName(e.target.value)}
            aria-label="Display name"
            autoFocus
          />
          <textarea
            className="text-sm border border-gray-300 rounded-md px-2 py-1 w-full resize-none focus:outline-none focus:ring-2 focus:ring-blue-500"
            rows={2}
            value={editDescription}
            onChange={e => setEditDescription(e.target.value)}
            placeholder="Description (optional)"
          />
          <div className="flex gap-2 mt-2">
            <button
              className="text-sm px-3 py-1 bg-blue-500 text-white rounded-md hover:bg-blue-600 transition-colors"
              onClick={handleSaveEdit}
            >
              Save
            </button>
            <button
              className="text-sm px-3 py-1 text-gray-600 hover:text-gray-800 rounded-md hover:bg-gray-100 transition-colors"
              onClick={() => {
                setIsEditing(false)
                setEditName(currentWorkspace.name)
                setEditDescription(currentWorkspace.description ?? '')
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      ) : (
        <div className="mb-6">
          <div className="flex items-center gap-3">
            {currentWorkspace.entityType === 'person'
              ? <ContactPhoto name={displayName} email={currentWorkspace.entityKey} owner={photoOwner} editable />
              : <span className="relationship-profile-avatar" aria-hidden="true">{currentWorkspace.icon || '📁'}</span>}
            <div className="min-w-0 flex-1">
              <h1 className="font-semibold text-2xl">{displayName}</h1>
              {currentWorkspace.entityType === 'person' && currentWorkspace.entityKey && (
                <p className="mt-1 text-sm text-gray-500">{currentWorkspace.entityKey}</p>
              )}
            </div>
            <button
              className="text-xs text-gray-400 hover:text-gray-600 ml-2 transition-colors"
              onClick={() => { setEditName(displayName === 'Unnamed contact' ? '' : displayName); setIsEditing(true) }}
            >
              {displayName === 'Unnamed contact' ? 'Add name' : 'Edit'}
            </button>
          </div>
          {currentWorkspace.entityType === 'person' && onOpenPersonChat && (
            <div className="mt-4 flex flex-col items-start gap-1">
              <button type="button" className="rounded-full bg-zinc-800 px-4 py-2 text-sm font-medium text-white hover:bg-zinc-700 focus-visible:outline focus-visible:outline-2"
                onClick={() => onOpenPersonChat({ ...currentWorkspace, name: displayName })}>Chat about {displayName}</button>
            </div>
          )}
          {currentWorkspace.description && (
            <p className="text-sm text-gray-500 mt-1 ml-10">
              {currentWorkspace.description}
            </p>
          )}
          {view === 'documents' && aiSummary && !overallSummary && (
            <div className="ml-10 mt-2">
              <p className="text-sm text-gray-700">{aiSummary.summary}</p>
              {aiSummary.nextAction && currentWorkspace.entityType !== 'person' && (
                <button
                  className="text-xs text-left text-blue-600 bg-blue-50 hover:bg-blue-100 rounded px-2 py-1 mt-1.5 transition-colors"
                  onClick={() => {
                    const subject = currentWorkspace.entityType === 'person'
                      ? currentWorkspace.name
                      : `the ${currentWorkspace.name} project`
                    window.dispatchEvent(new CustomEvent('clawd-focus-chat'))
                    setTimeout(() => {
                      window.dispatchEvent(new CustomEvent('clawd-send-user', {
                        detail: `Regarding ${subject}: ${aiSummary.nextAction}`,
                      }))
                    }, 100)
                  }}
                  title="Send to Chat"
                >
                  → {aiSummary.nextAction}
                </button>
              )}
            </div>
          )}
          {view === 'documents' && overallSummary && (
            <div className="ml-10 mt-2">
              <p className="text-sm text-gray-700">{overallSummary}</p>
            </div>
          )}
        </div>
      )}

      {['person', 'project'].includes(currentWorkspace.entityType || '') && <nav className="relationship-workspace__switcher" aria-label="Workspace view">
        <button type="button" aria-pressed={view === 'timeline'} onClick={() => setView('timeline')}>Timeline</button>
        <button type="button" aria-pressed={view === 'documents'} onClick={() => setView('documents')}>Documents · {documents.length}</button>
      </nav>}
      {/* Tag filter bar */}
      {allTags.length > 0 && (
        <details className="mb-4" open={view === 'documents'}><summary className="text-xs text-gray-500 cursor-pointer mb-2">Filter by topic · {allTags.length}</summary><div className="flex flex-wrap gap-1.5">
          <button
            className={`text-xs px-2 py-1 rounded-full border transition-colors ${
              !activeTagFilter
                ? 'bg-blue-500 text-white border-blue-500'
                : 'bg-white text-gray-600 border-gray-200 hover:border-blue-300'
            }`}
            onClick={() => setActiveTagFilter(null)}
          >
            All
          </button>
          {allTags.map(tag => (
            <button
              key={tag}
              className={`text-xs px-2 py-1 rounded-full border transition-colors ${
                activeTagFilter === tag
                  ? 'bg-blue-500 text-white border-blue-500'
                  : 'bg-white text-gray-600 border-gray-200 hover:border-blue-300'
              }`}
              onClick={() => setActiveTagFilter(activeTagFilter === tag ? null : tag)}
            >
              {tag}
            </button>
          ))}
        </div></details>
      )}

      {/* Search */}
      <div className="mb-6">
        <div className="flex gap-2">
          <input
            type="text"
            className="min-w-0 flex-1 border border-gray-300 rounded-md px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500 focus:border-transparent"
            aria-label="Filter saved items"
            placeholder="Filter by title, summary, or tag…"
            value={searchQuery}
            onChange={e => {
              setSearchQuery(e.target.value)
              setActiveSearchQuery(e.target.value.trim())
            }}
            onKeyDown={e => e.key === 'Enter' && handleSearch()}
          />
          {activeSearchQuery && (
            <button
              className="px-4 py-2 text-sm border border-gray-300 rounded-md hover:bg-gray-50 transition-colors"
              onClick={handleClearSearch}
            >
              Clear
            </button>
          )}
        </div>
      </div>

      {/* Actions */}
      {view === 'documents' && <div className="flex flex-wrap gap-2 mb-4">
        <button
          className="px-4 py-2 text-sm border border-gray-300 rounded-md hover:bg-gray-50 transition-colors"
          onClick={handleAddFiles}
        >
          + Add Files
        </button>
        <button
          className="px-4 py-2 text-sm border border-gray-300 rounded-md hover:bg-gray-50 transition-colors"
          onClick={handleAddFolder}
        >
          + Add Folder
        </button>
        <button
          className="px-4 py-2 text-sm border border-gray-300 rounded-md hover:bg-gray-50 transition-colors disabled:opacity-50"
          onClick={handleSummarize}
          disabled={isSummarizing || documents.length === 0}
        >
          {isSummarizing ? 'Summarizing…' : '✦ Summarize'}
        </button>
      </div>}

      {view === 'timeline' && <RelationshipTimeline person={currentWorkspace.entityType === 'person'} documents={filteredDocuments} evidence={timeline}
        loading={timelineLoading} error={timelineError} onRetry={() => setTimelineRetry(value => value + 1)}
        onOpenCalendar={onOpenCalendarSource} />}

      {/* Document list with drop zone */}
      <div
        hidden={view !== 'documents'}
        ref={dropRef}
        className={`flex-1 rounded-lg py-4 transition-colors min-h-[200px] ${
          isDragging
            ? 'border-blue-400 bg-blue-50/50 border-dashed'
            : 'border-transparent'
        }`}
        onDragOver={handleDragOver}
        onDragLeave={handleDragLeave}
        onDrop={handleDrop}
      >
        <div className="text-sm font-medium text-gray-700 mb-3">
          Documents ({filteredDocuments.length}{(activeTagFilter || activeSearchQuery) ? ` of ${documents.length}` : ''})
        </div>

        {filteredDocuments.length === 0 ? (
          <div className="flex flex-col items-center justify-center h-32 text-gray-400">
            {activeTagFilter || activeSearchQuery ? (
              <>
                <div className="text-sm">
                  {activeSearchQuery
                    ? `No documents matching "${activeSearchQuery}"`
                    : `No documents matching tag "${activeTagFilter}"`}
                </div>
                <button
                  className="text-xs text-blue-500 hover:text-blue-600 mt-2"
                  onClick={() => { setActiveTagFilter(null); handleClearSearch() }}
                >
                  Clear filters
                </button>
              </>
            ) : (
              <>
                <div className="text-lg mb-1">Drop files here</div>
                <div className="text-sm">
                  or use the &quot;Add Files&quot; button above
                </div>
              </>
            )}
          </div>
        ) : (
          <div className="space-y-2">
            {filteredDocuments.map(doc => {
              const autoTags = parseTags(doc.autoTags)
              const userTags = parseTags(doc.tags)

              return (
                <div
                  key={doc.id}
                  className="border border-gray-100 rounded-md p-3 hover:bg-gray-50 transition-colors group"
                >
                  <div className="flex items-center justify-between">
                    <div className="flex items-center gap-3 min-w-0">
                      <span className="text-gray-400 text-sm flex-shrink-0">
                        {docIcon(doc)}
                      </span>
                      <div className="min-w-0">
                        <div className="text-sm font-medium truncate">{doc.documentName}</div>
                        {doc.documentPath && (
                          <div className="text-xs text-gray-400 truncate">{doc.documentPath}</div>
                        )}
                      </div>
                    </div>

                    <div className="flex items-center gap-3 flex-shrink-0">
                      {doc.createdAt && (
                        <span className="text-xs text-gray-400">
                          {formatDate(doc.createdAt)}
                        </span>
                      )}
                      <button
                        className="text-xs text-red-400 hover:text-red-600 opacity-0 group-hover:opacity-100 transition-opacity px-2 py-1 rounded hover:bg-red-50 focus:outline-none"
                        onClick={() => doc.id && handleRemoveDocument(doc.id)}
                        tabIndex={-1}
                      >
                        Remove
                      </button>
                    </div>
                  </div>

                  {/* Tags row */}
                  {(autoTags.length > 0 || userTags.length > 0) && (
                    <div className="flex flex-wrap gap-1 mt-2 ml-8">
                      {autoTags.map(tag => (
                        <span
                          key={`auto-${tag}`}
                          className="text-xs px-1.5 py-0.5 rounded-full bg-gray-100 text-gray-500 cursor-pointer hover:bg-gray-200 transition-colors"
                          onClick={() => setActiveTagFilter(activeTagFilter === tag ? null : tag)}
                        >
                          {tag}
                        </span>
                      ))}
                      {userTags.map(tag => (
                        <span
                          key={`user-${tag}`}
                          className="text-xs px-1.5 py-0.5 rounded-full bg-blue-50 text-blue-600 cursor-pointer hover:bg-blue-100 transition-colors"
                          onClick={() => setActiveTagFilter(activeTagFilter === tag ? null : tag)}
                        >
                          {tag}
                        </span>
                      ))}
                    </div>
                  )}

                  {/* Summary — per-doc AI summary takes priority, fallback to stored summary */}
                  {(doc.id && docSummaries[doc.id] ? docSummaries[doc.id] : doc.summary) && (
                    <div className="mt-2 ml-8 text-xs text-gray-600">
                      {doc.id && docSummaries[doc.id] ? docSummaries[doc.id] : doc.summary}
                    </div>
                  )}
                </div>
              )
            })}
          </div>
        )}
      </div>
    </div>
  )
}

export default WorkspaceView
