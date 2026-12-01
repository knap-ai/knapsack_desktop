import { useCallback, useEffect, useRef, useState } from 'react'

import { ConnectionKeys, googleConnections, microsoftConnections } from 'src/api/connections'
import { Profile } from 'src/hooks/auth/useAuth'
import { OnboardingPrimaryButton } from 'src/pages/onboarding/template'

import { ButtonSize } from 'src/components/atoms/button'
import LoadingIcon from 'src/components/atoms/loading-icon'
import { Dialog } from 'src/components/molecules/Dialog'

type SignInDialogProps = {
  isOpen: boolean
  handleClose: () => void
  profile: Profile | undefined
  onConnectAccountClick: (keys: ConnectionKeys[], provider: 'Google' | 'Microsoft') => Promise<void>
  reconnectKeys: ConnectionKeys[]
}

export const SignInDialog = ({
  isOpen,
  handleClose,
  profile,
  onConnectAccountClick,
  reconnectKeys,
}: SignInDialogProps) => {
  const [activeProvider, setActiveProvider] = useState<'Google' | 'Microsoft' | null>(null)
  const attempt = useRef(0)
  const locked = useRef(false)
  const [error, setError] = useState('')

  useEffect(() => {
    ++attempt.current
    locked.current = false
    setActiveProvider(null)
    setError('')
  }, [isOpen])

  useEffect(() => {
    if (!activeProvider) return
    const timeout = window.setTimeout(() => {
      ++attempt.current
      locked.current = false
      setActiveProvider(null)
      setError('Sign-in has not completed. Finish in your browser, or try again. You can close this window and keep using Knapsack.')
    }, 60_000)
    return () => window.clearTimeout(timeout)
  }, [activeProvider])

  const googleKeys = reconnectKeys.filter(key => Object.prototype.hasOwnProperty.call(googleConnections, key))
  const microsoftKeys = reconnectKeys.filter(key => Object.prototype.hasOwnProperty.call(microsoftConnections, key))
  const handleConnect = useCallback(async (provider: 'Google' | 'Microsoft', keys: ConnectionKeys[]) => {
    if (!keys.length || locked.current) return
    locked.current = true
    const current = ++attempt.current
    setError('')
    setActiveProvider(provider)
    try {
      await onConnectAccountClick(keys, provider)
    } catch {
      if (current !== attempt.current) return
      locked.current = false
      setActiveProvider(null)
      setError(`Could not open ${provider} sign-in. Try again.`)
    }
  }, [onConnectAccountClick])

  return (
    <Dialog
      onClose={handleClose}
      isOpen={isOpen}
      dismissable
      className="flex items-center justify-center my-[88px] h-[100vh]"
    >
      <div className="relative flex flex-col items-center w-[420px] rounded-lg border border-zinc-200 bg-white p-6 shadow-lg">
        <h2 className="text-center text-lg text-gray-900 font-Lora">Reconnect a connection</h2>
        {profile?.email && <p className="text-sm text-gray-600 mt-2">{profile.email}</p>}
        <p className="text-sm text-gray-600 mt-2 text-center">
          {activeProvider ? `Finish ${activeProvider} sign-in in your browser.` : 'Sign in to resume syncing. Your local notes stay available.'}
        </p>
        <div className="flex flex-col gap-2 mt-4">
          {googleKeys.length > 0 && <OnboardingPrimaryButton
            size={ButtonSize.small}
            disabled={!!activeProvider}
            label="Reconnect Google now"
            onClick={() => void handleConnect('Google', googleKeys)}
          />}
          {microsoftKeys.length > 0 && <OnboardingPrimaryButton
            size={ButtonSize.small}
            disabled={!!activeProvider}
            label="Reconnect Microsoft now"
            onClick={() => void handleConnect('Microsoft', microsoftKeys)}
          />}
        </div>
        {!googleKeys.length && !microsoftKeys.length && <p className="text-sm">Open Connections to check the current account.</p>}
        {error && <p role="alert" className="mt-4 text-sm text-red-700">{error}</p>}
        {activeProvider && <LoadingIcon className="w-6 h-6 mt-4" />}
      </div>
    </Dialog>
  )
}
