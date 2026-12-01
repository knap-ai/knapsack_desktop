import { useCallback, useEffect, useState } from 'react'
import { isDeveloperChatRepo } from 'src/utils/developerChatRepo'

interface GitHubConnectProps {
  activeRepo?: string
}

interface SkillCatalogEntry {
  name: string
  enabled?: boolean
  eligible?: boolean
  missing?: string[]
}

const API_BASE = 'http://127.0.0.1:8897'

export default function GitHubConnect({ activeRepo }: GitHubConnectProps) {
  const [status, setStatus] = useState<'checking' | 'not_installed' | 'installed' | 'ready' | 'error'>('checking')
  const [installing, setInstalling] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [repoData, setRepoData] = useState<{
    open_issues: number
    open_prs: number
    repo: string
  } | null>(null)
  const [loadingData, setLoadingData] = useState(false)
  const [statsError, setStatsError] = useState('')
  const [statsAttempt, setStatsAttempt] = useState(0)

  // Check GitHub skill status
  const checkStatus = useCallback(async () => {
    try {
      const resp = await fetch(`${API_BASE}/api/clawd/skills/status`)
      const data = await resp.json()
      if (!resp.ok || !Array.isArray(data?.skills)) throw new Error('skill inventory unavailable')
      const skills: SkillCatalogEntry[] = data.skills
      const gh = skills.find((s: SkillCatalogEntry) => s.name === 'github')

      if (gh?.enabled && gh.eligible !== false && !gh.missing?.length) setStatus('ready')
      else setStatus(gh ? 'installed' : 'not_installed')
    } catch {
      setStatus('error')
      setError('Could not check skill status')
    }
  }, [])

  useEffect(() => {
    checkStatus()
  }, [checkStatus])

  // Install the GitHub skill
  const handleInstall = useCallback(async () => {
    setInstalling(true)
    setError(null)
    try {
      const resp = await fetch(`${API_BASE}/api/clawd/skills/install`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ source: 'clawhub', slug: 'github' }),
      })
      const data = await resp.json()
      if (resp.ok && data.success) {
        await checkStatus()
      } else {
        setError(data.error || data.message || 'Install failed')
      }
    } catch {
      setError('Network error during install')
    } finally {
      setInstalling(false)
    }
  }, [checkStatus])

  // Public stats are not proof of an authenticated GitHub connection.
  useEffect(() => {
    setRepoData(null)
    setStatsError('')
    setLoadingData(false)
    if (!isDeveloperChatRepo(activeRepo) || status !== 'ready') return
    const abort = new AbortController()
    const timer = setTimeout(() => {
      abort.abort()
      setLoadingData(false)
      setStatsError('Public repository statistics timed out. This does not indicate your GitHub sign-in status.')
    }, 12_000)
    setLoadingData(true)
    const read = async (type: 'issue' | 'pr') => {
      const query = new URLSearchParams({ q: `repo:${activeRepo} type:${type} state:open`, per_page: '1' })
      const resp = await fetch(`https://api.github.com/search/issues?${query}`, {
        signal: abort.signal,
        headers: { Accept: 'application/vnd.github.v3+json' },
      })
      if (!resp.ok) throw new Error('public repo unavailable')
      const data = await resp.json()
      if (!Number.isSafeInteger(data?.total_count) || data.total_count < 0 || data.incomplete_results)
        throw new Error('public stats incomplete')
      return data.total_count as number
    }
    void Promise.all([read('issue'), read('pr')]).then(([issues, prs]) => {
      if (!abort.signal.aborted) setRepoData({ repo: activeRepo, open_issues: issues, open_prs: prs })
    }).catch(() => {
      if (!abort.signal.aborted) setStatsError('Public statistics are unavailable for this repository. It may be private or GitHub may be rate-limiting.')
    }).finally(() => {
      clearTimeout(timer)
      if (!abort.signal.aborted) setLoadingData(false)
    })
    return () => { clearTimeout(timer); abort.abort() }
  }, [activeRepo, status, statsAttempt])

  return (
    <div className="DevModePanel__section">
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
          <span style={{ fontSize: 14 }}>&#128025;</span>
          <span style={{ fontWeight: 700, fontSize: 13 }}>GitHub</span>
          {status === 'ready' && (
            <span
              style={{
                fontSize: 10,
                fontWeight: 600,
                padding: '2px 6px',
                borderRadius: 4,
                background: 'rgba(34,197,94,0.1)',
                color: '#16a34a',
              }}
             >
              Skill available
            </span>
          )}
        </div>
        {status === 'ready' && (
          <button
            onClick={() => setStatsAttempt(value => value + 1)}
            disabled={loadingData}
            style={{
              fontSize: 10,
              padding: '2px 8px',
              border: '1px solid #e0e0e0',
              borderRadius: 4,
              background: '#fff',
              cursor: 'pointer',
              color: '#666',
            }}
          >
            {loadingData ? '...' : 'Refresh'}
          </button>
        )}
      </div>

      {status === 'checking' && (
        <div style={{ fontSize: 11, color: '#999' }}>Checking the GitHub skill…</div>
      )}

      {status === 'not_installed' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div style={{ fontSize: 11, color: '#666', lineHeight: 1.4 }}>
            Install the GitHub skill to use an existing GitHub CLI session. Installing does not sign in to GitHub.
          </div>
          <button
            onClick={handleInstall}
            disabled={installing}
            style={{
              fontSize: 11,
              fontWeight: 600,
              padding: '6px 12px',
              border: 'none',
              borderRadius: 6,
              background: installing ? '#e0e0e0' : '#24292e',
              color: installing ? '#999' : '#fff',
              cursor: installing ? 'default' : 'pointer',
              alignSelf: 'flex-start',
            }}
          >
            {installing ? 'Installing…' : 'Install GitHub skill'}
          </button>
        </div>
      )}

      {status === 'installed' && (
        <div style={{ fontSize: 11, color: '#d97706' }}>
          GitHub skill installed but not ready. Check that the GitHub CLI is installed and has the intended account signed in.
        </div>
      )}

      {status === 'ready' && <p>GitHub sign-in and private repository access have not been verified.</p>}
      {status === 'ready' && statsError && <p role="status">{statsError}</p>}
      {status === 'ready' && repoData && repoData.repo === activeRepo && (
        <div style={{ display: 'flex', gap: 12, fontSize: 11 }}>
          <div style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 2 }}>
            <span style={{ fontSize: 16, fontWeight: 700, color: '#333' }}>{repoData.open_issues}</span>
            <span style={{ color: '#999', fontSize: 10 }}>Open Issues</span>
          </div>
          <div style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 2 }}>
            <span style={{ fontSize: 16, fontWeight: 700, color: '#333' }}>{repoData.open_prs}</span>
            <span style={{ color: '#999', fontSize: 10 }}>Open PRs</span>
          </div>
        </div>
      )}

      {status === 'ready' && !activeRepo && (
        <div style={{ fontSize: 11, color: '#999' }}>
          Select a target repository above to see project data.
        </div>
      )}

      {error && (
        <div style={{ fontSize: 11, color: '#dc2626' }}>{error}</div>
      )}
    </div>
  )
}
