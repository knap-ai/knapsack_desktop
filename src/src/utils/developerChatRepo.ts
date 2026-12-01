function key(email?: string) {
  const normalized = email?.trim().toLowerCase()
  return normalized ? 'kn_dev_chat_repo:' + encodeURIComponent(normalized) : undefined
}

export function isDeveloperChatRepo(value: unknown): value is string {
  if (typeof value !== 'string' || value.length > 140) return false
  const scopes = value.split('/')
  return scopes.length === 2 && scopes.every(s => /^[a-z0-9_-]+(?:[a-z0-9_.-]*[a-z0-9_-])?$/i.test(s))
}

export function bindDeveloperChatRepo(storage: Pick<Storage, 'setItem'>, email: string | undefined, repo: string) {
  const storageKey = key(email)
  if (!storageKey || !isDeveloperChatRepo(repo)) return
  try { storage.setItem(storageKey, repo) } catch { /* Optional grounding. */ }
}

export function selectedDeveloperChatRepo(storage: Pick<Storage, 'getItem'>, email: string | undefined, developerMode: boolean, inline: boolean, request: string, buildIntent: boolean) {
  const storageKey = key(email)
  if (!developerMode || inline || !storageKey || (!buildIntent && !/\b(?:repo(?:sitory)?|codebase|github|pull request|git diff|checkout)\b/i.test(request))) return undefined
  try {
    const repo = storage.getItem(storageKey)
    return isDeveloperChatRepo(repo) ? repo : undefined
  } catch { return undefined }
}
