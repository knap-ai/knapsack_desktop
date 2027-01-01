// A fictional, self-contained first task. Nothing is sent until the user chooses it.
export const FIRST_VALUE_SAMPLE_PROMPT =
  'Organize this fictional project note into actionable bullets, each with owner and due date if stated. Identify one open question. Use only the supplied note; do not use tools, look up external information, or take any actions. Fictional note: Jordan will proofread the brochure by Tuesday. Casey will get design feedback by Thursday. The release date remains undecided.'

export function firstValueDestination(paidStarter: boolean, sampleFirst: boolean): string | null {
  if (paidStarter) return '/home?onboarding=paid-role'
  return sampleFirst ? '/home?onboarding=sample' : null
}

export function isFirstValueSampleRoute(search: string): boolean {
  return new URLSearchParams(search).get('onboarding') === 'sample'
}

export function shouldAutoStartFirstChat(input: {
  sampleFirst: boolean
  paidStarter: boolean
  teamIntro: boolean
  nativeEmailConnected: boolean
  assistMode: boolean
}): boolean {
  if (input.sampleFirst) return false
  if (input.paidStarter) return true
  return input.assistMode && (input.teamIntro || input.nativeEmailConnected)
}
