export function nextInferenceSession(id: string, startedAt: number) {
  return { id, startedAt }
}

export function isInferenceQuestion(text: string) {
  const question = text.trim().toLowerCase().replace(/[?!.]+$/, '')
  return /^(what|which) (ai )?model are you (using|running( on)?)$/.test(question)
    || question === 'what model is this'
}

export function isWebCapabilityQuestion(text: string): boolean {
  const question = text.trim().toLowerCase().replace(/[?!.]+$/, '')
  return /^(?:do you have (?:internet|web) access|can you (?:access the internet|browse the web|search the web|go online)|are you (?:connected to the internet|able to browse the web))$/.test(question)
}

export function webCapabilityDescription(
  mode: 'local-only' | 'zero-retention' | 'normal',
  browserReady?: boolean,
): string {
  const inference = mode === 'local-only'
    ? 'On-device mode keeps AI inference local and blocks cloud fallback.'
    : mode === 'zero-retention'
      ? 'ZDR applies to the configured AI inference route.'
      : 'Privacy Off allows the configured model to use cloud inference.'
  const browser = browserReady === undefined ? 'I haven’t checked the browser’s status.'
    : browserReady ? 'Knapsack’s browser reports that it’s ready.' : 'Knapsack’s browser isn’t reporting ready right now.'
  return inference + ' Web access is separate and depends on available tools and privacy rules. ' +
    browser + ' No web request was made to answer this.'
}

export function isGatewayContextOverflowReply(reply: string): boolean {
  // This is the harness diagnostic envelope, not an answer that merely mentions context limits.
  return /^(?:context overflow\s*:|prompt (?:is )?too large for (?:the|this) model\b)/i.test(reply.trim())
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
    ? { sessionId: `fresh-${boundary.id}-${base}`, history: history.filter(item => item.ts > boundary.startedAt) }
    : { sessionId: base, history }
}

export function candidatesWithPreferredProvider<T extends {provider: string}>(candidates: T[], preferred: string | null) {
  if (!preferred) return candidates
  return [...candidates].sort((left, right) => Number(right.provider === preferred) - Number(left.provider === preferred))
}
