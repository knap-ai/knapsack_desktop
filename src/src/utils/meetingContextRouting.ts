/**
 * OpenClaw owns its own tool catalog and cannot call the desktop's in-process
 * meeting-note tools. Route meeting-history questions through direct chat,
 * whose tool loop has authoritative access to the local transcript DB and
 * ~/.knapsack/notes files.
 */
export function shouldUseDirectMeetingContext(userText: string, chatId = ''): boolean {
  const text = userText.trim().toLowerCase()
  if (!text) return false
  // The inline panel already knows which meeting the user means. Short
  // recap questions should use its local evidence, not wait for Scout's
  // gateway or accidentally fall back to a different meeting.
  if (/^meeting:\d+$/.test(chatId) &&
      /^(?:what(?:\s+did\s+i\s+miss|(?:'|’)s\s+happened\s+so\s+far)|(?:can\s+you\s+)?catch\s+me\s+up(?:\s+on\s+(?:this|the)\s+meeting)?|(?:recap|summari[sz]e)\s+(?:this|the)\s+meeting(?:\s+so\s+far)?)[?!.]*$/.test(text)) return true
  if (/\b(our|the)\s+(chat|call|conversation|discussion)\s+with\b/.test(text)) return true
  if (/\bwhat\s+happened\s+(?:in|on|during)\s+(?:our|the|my)\s+(?:latest|last|previous)\s+(?:call|meeting|conversation|discussion)\b/.test(text)) return true
  if (/\bwhat\s+(?:did|was)\s+we\s+(?:discuss|decide|agree|cover)\b/.test(text)) return true

  const hasDatedConversation =
    /\b(chat|call|conversation|discussion|meeting)\b/.test(text) &&
    /\b(?:on\s+)?\d{1,2}[\/-]\d{1,2}(?:[\/-]\d{2,4})?\b/.test(text)
  if (hasDatedConversation) return true

  const hasRetrievalIntent = /\b(find|show|open|search|summari[sz]e|recap|tell|what|where|review|read)\b/.test(text)
  const hasHistoricalCue = /\b(last|previous|earlier|past|yesterday|today|with|from|about|notes?|transcript|said|discussed|decided)\b/.test(text)
  if (/\b(meeting notes?|transcript)\b/.test(text) && (hasRetrievalIntent || hasHistoricalCue)) return true
  if (/\brecording\b/.test(text) && hasRetrievalIntent &&
      /\b(said|discussed|summary|summari[sz]e|recap|transcript|notes?|from|of)\b/.test(text)) return true
  return /\bmeeting\b/.test(text) && hasRetrievalIntent && hasHistoricalCue
}
