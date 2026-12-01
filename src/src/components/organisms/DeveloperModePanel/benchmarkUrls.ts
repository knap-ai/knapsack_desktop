export const MAX_BENCHMARK_URLS = 8

/** A configuration reference, never authorization for a network request. */
export function normalizeBenchmarkUrl(input: string): string | null {
  const raw = input.trim()
  if (!raw || raw.length > 512 || /[\s\u0000-\u001f\u007f\\]/.test(raw)) return null
  try {
    const url = new URL(raw)
    const host = url.hostname.toLowerCase()
    if (
      url.protocol !== 'https:' ||
      url.username ||
      url.password ||
      url.port ||
      raw.includes('?') ||
      raw.includes('#') ||
      !/^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z][a-z0-9-]{1,62}$/.test(host) ||
      /\.(?:local|localhost|internal|lan|home|test|example|invalid)$/.test(host)
    ) return null
    return url.href
  } catch {
    return null
  }
}
