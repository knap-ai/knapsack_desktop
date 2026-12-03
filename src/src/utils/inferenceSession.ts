export function nextInferenceSession(id: string, startedAt: number) {
  return { id, startedAt }
}

export function isInferenceQuestion(text: string) {
  const question = text.trim().toLowerCase().replace(/[?!.]+$/, '')
  return /^(what|which) (ai )?model are you (using|running( on)?)$/.test(question)
    || question === 'what model is this'
}

export function configuredInferenceDescription(
  mode: 'local-only' | 'zero-retention' | 'normal',
  provider: string,
  modelLabel: string,
) {
  if (mode === 'local-only') return provider === 'ollama'
    ? `**On-device · ${modelLabel}.** This mode requires a local Ollama model and blocks cloud fallback.`
    : '**On-device.** Cloud inference is blocked. Select a downloaded Ollama model to chat.'
  if (provider === 'knapsack') return mode === 'zero-retention'
    ? '**ZDR · Knapsack cloud.** Desktop sends requests through its local bridge to Knapsack’s hosted inference service. Auto does not identify a specific upstream model.'
    : '**Knapsack cloud.** Desktop uses a local bridge to the hosted service. Auto does not identify a specific upstream model.'
  if (mode === 'zero-retention') return provider === 'ollama'
    ? `**ZDR selected · ${modelLabel} configured on-device.** The current provider is local, not hosted.`
    : `**ZDR selected · ${modelLabel}.** This is the configured model; Desktop only sends requests through routes allowed by the current policy.`
  return `**Privacy Off · ${modelLabel} selected.** The configured provider may use a cloud service. This is the selection, not a receipt for the previous reply.`
}

export function inferenceSessionContext<T extends {ts: number}>(
  base: string,
  history: T[],
  boundary: ReturnType<typeof nextInferenceSession> | null,
) {
  return boundary
    ? { sessionId: `${base}-fresh-${boundary.id}`, history: history.filter(item => item.ts > boundary.startedAt) }
    : { sessionId: base, history }
}

export function candidatesWithPreferredProvider<T extends {provider: string}>(candidates: T[], preferred: string | null) {
  if (!preferred) return candidates
  return [...candidates].sort((left, right) => Number(right.provider === preferred) - Number(left.provider === preferred))
}
