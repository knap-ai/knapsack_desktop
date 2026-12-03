type PageTarget = { targetId: string; url?: string; type?: string }
export function embeddedPageTabs<T extends PageTarget>(tabs: T[], closed: ReadonlySet<string>) {
  return tabs.filter(tab => tab.targetId && !closed.has(tab.targetId) &&
    (!tab.type || tab.type === 'page') && !/^(devtools|chrome-devtools):/i.test(tab.url || ''))
}

export function pickEmbeddedPage<T extends PageTarget>(
  tabs: T[], current: string, preferred: { targetId?: string; url?: string },
) {
  return tabs.find(tab => tab.targetId === current) ??
    tabs.find(tab => tab.targetId === preferred.targetId) ??
    (preferred.url ? tabs.find(tab => tab.url === preferred.url) : undefined) ??
    tabs[0]
}
