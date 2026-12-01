import { PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

// Only a successful native Stop authorizes a handoff. The receipt is ephemeral,
// carries no meeting content, and can outlive the renderer view that requested it.
type Owner = { uuid: string; email: string; profileRevision: number }
type Receipt = Readonly<Owner & { threadId: number }>

export function createFinalizedNotesHandoff() {
  const receipts = new Map<number, Receipt>()
  const listeners = new Set<() => void>()
  const notify = () => listeners.forEach(fn => fn())
  return {
    subscribe(fn: () => void) {
      listeners.add(fn)
      return () => { listeners.delete(fn) }
    },
    peek(threadId: number) { return receipts.get(threadId) },
    confirmed(threadId: number, owner: Owner) {
      if (!Number.isSafeInteger(threadId) || threadId <= 0 || !owner.uuid || !owner.email || receipts.has(threadId)) return
      if (receipts.size >= 32) receipts.delete(receipts.keys().next().value!)
      receipts.set(threadId, Object.freeze({ ...owner, threadId, email: owner.email.toLowerCase() }))
      notify()
    },
    claim(receipt: Receipt, owner: Owner) {
      if (receipts.get(receipt.threadId) !== receipt || receipt.uuid !== owner.uuid ||
          receipt.email !== owner.email.toLowerCase() || receipt.profileRevision !== owner.profileRevision) return false
      receipts.delete(receipt.threadId)
      notify()
      return true
    },
    clear() {
      if (!receipts.size) return
      receipts.clear()
      notify()
    },
  }
}
export const finalizedNotesHandoff = createFinalizedNotesHandoff()
if (typeof window !== 'undefined') {
  window.addEventListener(PROFILE_CHANGED_EVENT, () => finalizedNotesHandoff.clear())
}
