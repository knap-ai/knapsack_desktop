import EmailSyncNotice from 'src/components/molecules/EmailAutopilot/EmailSyncNotice'
import { useEffect, useMemo, useRef, useState } from 'react'

import { ConnectionKeys } from 'src/api/connections'
import { EmailImportance } from 'src/hooks/dataSources/useEmailAutopilot'
import { IFeed } from 'src/hooks/feed/useFeed'

import { EmailAutopilot } from 'src/components/molecules/EmailAutopilot'
import LoginWarningAutopilot from 'src/components/molecules/LoginWarningAutopilot'
import EmailCategoryTabs from 'src/components/organisms/EmailCategoryTabs'
import SettingsButton from 'src/components/atoms/settings-button'

import './style.scss'

interface EmailTabViewProps {
  feed: IFeed
  userEmail: string
  userName: string
  profileProvider?: string
  onConnectAccountClick: (keys: ConnectionKeys[]) => void
  onRefresh: () => Promise<void>
}

const EmailTabView = ({
  feed,
  userEmail,
  userName,
  profileProvider,
  onConnectAccountClick,
  onRefresh,
}: EmailTabViewProps) => {
  const [showEmailSettings, setShowEmailSettings] = useState(false)
  const refreshStartedRef = useRef(false)

  useEffect(() => {
    if (!feed.loggedEmailAutopilot || refreshStartedRef.current) return
    refreshStartedRef.current = true
    void onRefresh().catch(() => undefined)
  }, [feed.loggedEmailAutopilot, onRefresh])

  const emailCategories = useMemo(() => {
    const categories: Record<EmailImportance, { total: number; active: number }> = {
      [EmailImportance.IMPORTANT]: { total: 0, active: 0 },
      [EmailImportance.IMPORTANT_NO_RESPONSE]: { total: 0, active: 0 },
      [EmailImportance.INFORMATIONAL]: { total: 0, active: 0 },
      [EmailImportance.MARKETING]: { total: 0, active: 0 },
      [EmailImportance.UNIMPORTANT]: { total: 0, active: 0 },
      [EmailImportance.UNCLASSIFIED]: { total: 0, active: 0 },
    }

    if (feed?.classifiedEmails) {
      Object.entries(feed.classifiedEmails).forEach(([category, emails]) => {
        const importanceValue = Object.values(EmailImportance).find(value => value === category)
        if (importanceValue) {
          const activeEmails =
            emails?.filter(email => !email.wasIgnored && !email.wasReplySent) || []
          categories[category as EmailImportance] = {
            total: emails?.length || 0,
            active: activeEmails.length,
          }
        }
      })
    }

    return categories
  }, [feed?.classifiedEmails])

  // If not logged in to email, show login prompt
  if (!feed.loggedEmailAutopilot) {
    return (
      <div className="EmailTabView w-full h-full" data-testid="qa-email-autopilot-panel">
        <LoginWarningAutopilot
          onConnectAccountClick={(key: ConnectionKeys) => {
            feed.setEmailAutopilotStatus({ status: 'sync-email' })
            onConnectAccountClick([key])
          }}
          onSkip={() => {}}
          provider={profileProvider}
        />
      </div>
    )
  }

  return (
    <div className="EmailTabView w-full h-full overflow-hidden" data-testid="qa-email-autopilot-panel">
      <div className="EmailTabView__header">
        <h1 className="EmailTabView__title">Email Autopilot</h1>
      </div>

      <div className="EmailTabView__content">
        <div className="EmailTabView__toolbar">
          <div className="EmailTabView__tabs">
            <EmailCategoryTabs
              selectedCategory={feed.selectedEmailCategory}
              onSelectCategory={(category) => {
                if (feed.setSelectedEmailCategory) {
                  feed.setSelectedEmailCategory(category)
                }
              }}
              emailCounts={emailCategories}
            />
          </div>
          <div className="EmailTabView__tools">
            <EmailSyncNotice accounts={feed.emailAccounts} busy={false}
              onRetry={() => {}} variant="accounts" />
            <SettingsButton
              onClick={() => setShowEmailSettings(true)}
              title="Email Autopilot Settings"
            />
          </div>
        </div>
        <EmailSyncNotice
          accounts={feed.emailAccounts}
          error={feed.emailAutopilotStatus.status === 'error' ? feed.emailAutopilotStatus.message || 'Email refresh did not finish. Existing messages have been kept.' : undefined}
          busy={['fetching-emails', 'classifying-emails', 'sync-email'].includes(feed.emailAutopilotStatus.status)}
          onRetry={() => { void onRefresh().catch(() => undefined) }}
          variant="warnings"
        />
        <div className="EmailTabView__emails">
          <EmailAutopilot
            feed={feed}
            profileProvider={profileProvider}
            userEmail={userEmail}
            userName={userName}
            showSettings={showEmailSettings}
            setShowSettings={setShowEmailSettings}
            onRefresh={onRefresh}
          />
        </div>
      </div>
    </div>
  )
}

export default EmailTabView
