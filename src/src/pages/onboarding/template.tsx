import InferenceSetup from './InferenceSetup'
import { ChangeEvent, ReactNode } from 'react'

import cn from 'classnames'
import { PRIVACY_POLICY_LINK, TERMS_LINK } from 'src/utils/constants'

import { Button, ButtonSize, IButtonProps } from 'src/components/atoms/button'
import LoadingIcon from 'src/components/atoms/loading-icon'
import {
  Typography,
  TypographySize,
  TypographyVariant,
  TypographyWeight,
} from 'src/components/atoms/typography'

import { open } from '@tauri-apps/api/shell'

import AgentPickerScreen, { AgentSelection } from './AgentPickerScreen'
import { TelegramAccountsScreen, AgentTelegramEntry } from './TelegramAccountsScreen'
import styles from './styles.module.scss'
import PrivacySetup from './PrivacySetup'
import KnapsackLogoMedium from '/assets/images/knap-logo-medium.png'
// import NotificationDefault from '/assets/images/notification-default.png'
import HipaaLogo from '/assets/images/OnboardingGraphics.svg'
// import Permission from '/assets/images/perms.png'


type OnboardingScreenProps = {
  index: number
  currentSlideInScreen?: number
  currentSlideOutScreen?: number
}

type OnboardingScreenContainerProps = {
  index: number
  children: ReactNode
  currentSlideInScreen?: number
  currentSlideOutScreen?: number
  className?: string
}

const OnboardingScreenContainer = ({
  index,
  children,
  currentSlideInScreen,
  currentSlideOutScreen,
  className,
}: OnboardingScreenContainerProps) => {
  return (
    <div
      className={cn(
        'w-full max-w-6xl mx-auto flex flex-col items-center h-full overflow-y-auto px-4 py-6',
        className,
        {
          hidden: currentSlideInScreen !== index && currentSlideOutScreen !== index,
          [styles.entranceTransition]: currentSlideInScreen === index,
          [styles.exitTransition]: currentSlideOutScreen === index,
        }
      )}
    >
      {children}
    </div>
  )
}

export const OnboardingPrimaryButton = ({ disabled, label, size, className, ...props }: IButtonProps) => (
  <Button
    disabled={disabled}
    label={label ?? "Let's go"}
    size={size ?? ButtonSize.large}
    className={cn(
      'w-80 h-16 px-6 py-3 bg-[#913631] rounded-[40px] shadow-[inset_0px_0px_1px_0px_rgba(0,0,0,0.25)] justify-center items-center gap-6 inline-flex text-white text-xl font-semibold font-InterTight leading-[30px]',
      className,
    )}
    {...props}
  />
)

const OnboardingError = ({
  children,
  className,
}: {
  children: React.ReactNode
  className?: string
}) => (
  <Typography
    variant={TypographyVariant.h5}
    weight={TypographyWeight.semibold}
    size={TypographySize.md}
    className={cn('mt-2', styles.error, className)}
  >
    {children}
  </Typography>
)

type WelcomeScreenProps = {
  onContinueClick: (index: number) => void
  acceptedTerms: boolean
  setAcceptedTerms: (value: boolean) => void
} & OnboardingScreenProps

const WelcomeScreen = ({
  onContinueClick,
  currentSlideInScreen,
  currentSlideOutScreen,
  index,
}: WelcomeScreenProps) => {
  return (
    <OnboardingScreenContainer
      currentSlideInScreen={currentSlideInScreen}
      currentSlideOutScreen={currentSlideOutScreen}
      index={index}
      className="max-w-[1124px] flex flex-1 flex-col justify-center items-center "
    >
      <div className="flex flex-row gap-2 items-center  justify-center">
        <div className="text-center text-black text-4xl font-semibold font-Lora leading-10">
          Welcome to Knapsack
        </div>
        <img src={KnapsackLogoMedium} alt="Knapsack" className="w-[42px]" />
      </div>

      <OnboardingPrimaryButton
        className="mt-14 flex  items-center justify-center"
        label="Next"
        onClick={() => onContinueClick(index)}
      />

      <Typography className=" mt-6 text-black text-sm font-normal font-InterTight leading-tight">
        By proceeding you are agreeing to our{' '}
        <a
          className="text-black text-sm font-bold font-InterTight underline leading-tight cursor-pointer"
          onClick={() => open(PRIVACY_POLICY_LINK)}
          rel="noopener noreferrer"
        >
          Privacy Policy
        </a>{' '}
        and our{' '}
        <a
          className="text-black text-sm font-bold font-InterTight underline leading-tight cursor-pointer"
          onClick={() => open(TERMS_LINK)}
          rel="noopener noreferrer"
        >
          Terms of Use
        </a>
      </Typography>
      <img className="mt-6" src={HipaaLogo} alt="HIPAA Compliant" />
    </OnboardingScreenContainer>
  )
}

type DataSourcePermissionsScreenProps = {
  onGrantClick: (index: number) => void
  googlePermissions: Record<string, boolean>
  onChangeGooglePermissions: (key: string) => (e: ChangeEvent<HTMLInputElement>) => void
  onMicrosoftGrantClick: (index: number) => void
  onSkipClick?: (index: number) => void
  onTrySampleClick: () => void
  isLoading: boolean
  error: string
} & OnboardingScreenProps

const DataSourcePermissionsScreen = ({
  onGrantClick,
  currentSlideInScreen,
  currentSlideOutScreen,
  index,
  isLoading,
  error,
  onMicrosoftGrantClick,
  onSkipClick,
  onTrySampleClick,
}: DataSourcePermissionsScreenProps) => {
  return (
    <OnboardingScreenContainer
      currentSlideInScreen={currentSlideInScreen}
      currentSlideOutScreen={currentSlideOutScreen}
      index={index}
      className="flex flex-col justify-center items-center flex-1"
    >
      {/* <div className="text-center text-zinc-700 text-[10px] font-bold font-InterTight uppercase leading-[10px] tracking-wide">
        Step 1 of 2
      </div> */}
      <div className=" mt-2 text-center text-black text-4xl font-semibold font-Lora leading-10">
        Start with a task
      </div>
      <p className="mt-5 max-w-xl text-center text-zinc-600">
        Try Knapsack with a fictional project note before connecting personal accounts.
        You'll choose your AI provider first.
      </p>
      <OnboardingPrimaryButton
        label="Try with fictional sample data"
        className="mt-8"
        disabled={isLoading}
        onClick={onTrySampleClick}
      />
      <p className="mt-6 max-w-xl text-center text-sm text-zinc-600">
        Or connect your email and calendar now. Synced messages and events are stored on this
        device, not in a Knapsack server-side mailbox or calendar. Your privacy mode determines
        allowed inference; cloud AI can receive selected context.
      </p>
      <button
        type="button"
        disabled={isLoading}
        className="mt-4 w-80 min-h-[48px] rounded-full border border-zinc-300 bg-white px-5 py-2 text-sm font-semibold text-zinc-800 hover:bg-zinc-100 disabled:opacity-50"
        onClick={() => onGrantClick(index)}
      >
        Connect with Google
      </button>
      {error && <OnboardingError>{error}</OnboardingError>}
      {isLoading && <LoadingIcon className="w-6 h-6 mt-4 ml-6" />}
      <button
        type="button"
        disabled={isLoading}
        className="mt-3 w-80 min-h-[48px] rounded-full border border-zinc-300 bg-white px-5 py-2 text-sm font-semibold text-zinc-800 hover:bg-zinc-100 disabled:opacity-50"
        onClick={() => onMicrosoftGrantClick(index)}
      >
        Connect with Microsoft
      </button>
      {onSkipClick && (
        <button
          type="button"
          disabled={isLoading}
          className="mt-6 text-zinc-500 text-sm font-medium font-InterTight underline leading-tight cursor-pointer hover:text-zinc-700"
          onClick={() => onSkipClick(index)}
        >
          Skip for now
        </button>
      )}
    </OnboardingScreenContainer>
  )
}

// type NotificationPermissionScreenProps = {
//   onGrantClick: (index: number) => void
//   // onSkipClick: (index: number) => void
// } & OnboardingScreenProps

// const NotificationPermissionsScreen = ({
//   onGrantClick,
//   // onSkipClick,
//   currentSlideInScreen,
//   currentSlideOutScreen,
//   index,
// }: NotificationPermissionScreenProps) => {
//   return (
//     <OnboardingScreenContainer
//       currentSlideInScreen={currentSlideInScreen}
//       currentSlideOutScreen={currentSlideOutScreen}
//       index={index}
//       className="flex flex-col justify-center flex-1 items-center"
//     >
//       <img src={NotificationDefault} alt="Notification" />
//       <div className=" mt-14 text-center text-zinc-700 text-[10px] font-bold font-InterTight uppercase leading-[10px] tracking-wide">
//         Step 2 of 2
//       </div>
//       <div className="mt-2 text-center text-black text-4xl font-semibold font-Lora leading-10">
//         This app works best <br /> with notifications
//       </div>
//       <OnboardingPrimaryButton
//         label="Turn on notifications"
//         className="mt-14"
//         onClick={() => onGrantClick(index)}
//       />
//     </OnboardingScreenContainer>
//   )
// }

// type AudioPermissionScreenProps = {
//   onGrantClick: (index: number) => void
// } & OnboardingScreenProps
//
// const AudioPermissionsScreen = ({
//   onGrantClick,
//   currentSlideInScreen,
//   currentSlideOutScreen,
//   index,
// }: AudioPermissionScreenProps) => {
//   return (
//     <OnboardingScreenContainer
//       currentSlideInScreen={currentSlideInScreen}
//       currentSlideOutScreen={currentSlideOutScreen}
//       index={index}
//       className="flex flex-col justify-center flex-1 items-center"
//     >
//       <div className="mr-12">
//         <img src={Permission} alt="Permission" />
//       </div>
//       <div className=" mt-14 text-center text-zinc-700 text-[10px] font-bold font-InterTight uppercase leading-[10px] tracking-wide">
//         Step 3 of 3
//       </div>
//       <div className="mt-2 text-center text-black text-4xl font-semibold font-Lora leading-10">
//         Last step
//       </div>
//       <div className="mt-2 text-center">
//         <span className="text-black text-xl font-normal font-font-Inter leading-7">
//           Knapsack will need audio permissions to transcribe <br /> your meetings -{' '}
//         </span>
//
//         <span className="text-black text-xl font-semibold font-font-Inter leading-7">
//           this will restart the app
//         </span>
//         <span className="text-black text-xl font-normal font-Inter leading-7">.</span>
//       </div>
//       <OnboardingPrimaryButton
//         label="Turn on audio permissions"
//         className="mt-14"
//         onClick={() => onGrantClick(index)}
//       />
//     </OnboardingScreenContainer>
//   )
// }

type PrivacyMessageScreenProps = {
  onNextClick: (index: number) => void
  onHowClick: () => void
} & OnboardingScreenProps

const PrivacyMessageScreen = ({
  onNextClick,
  onHowClick,
  currentSlideInScreen,
  currentSlideOutScreen,
  index,
}: PrivacyMessageScreenProps) => {
  return (
    <OnboardingScreenContainer
      currentSlideInScreen={currentSlideInScreen}
      currentSlideOutScreen={currentSlideOutScreen}
      index={index}
      className="flex flex-col !justify-start items-center flex-1"
    >
      <PrivacySetup onNext={() => onNextClick(index)} onLearnMore={onHowClick} />
    </OnboardingScreenContainer>
  )
}

const KNAPSACK_EXTENSION_WEB_STORE_URL =
  'https://chrome.google.com/webstore/detail/ndolhgjognokndkmkcjgookcogfbgdpg'

type ChromeExtensionScreenProps = {
  onInstallClick: (index: number) => void
  onSkipClick: (index: number) => void
} & OnboardingScreenProps

const ChromeExtensionScreen = ({
  onInstallClick,
  onSkipClick,
  currentSlideInScreen,
  currentSlideOutScreen,
  index,
}: ChromeExtensionScreenProps) => {
  return (
    <OnboardingScreenContainer
      currentSlideInScreen={currentSlideInScreen}
      currentSlideOutScreen={currentSlideOutScreen}
      index={index}
      className="flex flex-col justify-center items-center flex-1"
    >
      <div className="text-center text-black text-4xl font-semibold font-Lora leading-10">
        Automate your browser
      </div>
      <div className="mt-4 max-w-md text-center text-zinc-600 text-base font-normal font-InterTight leading-relaxed">
        Install the Knapsack Chrome extension to record and schedule browser workflows.
        Knapsack can replay your recorded actions on a regular basis.
      </div>
      <OnboardingPrimaryButton
        label="Install Chrome Extension"
        className="mt-14"
        onClick={() => {
          open(KNAPSACK_EXTENSION_WEB_STORE_URL)
          onInstallClick(index)
        }}
      />
      <button
        className="mt-6 text-zinc-500 text-sm font-medium font-InterTight underline leading-tight cursor-pointer hover:text-zinc-700"
        onClick={() => onSkipClick(index)}
      >
        Skip for now
      </button>
    </OnboardingScreenContainer>
  )
}

type OnboardingTemplateProps = {
  currentSlideInScreen?: number
  currentSlideOutScreen?: number
  onWelcomeScreenContinueClick: (index: number) => void
  onLocalFilesGrantClick: (index: number) => void
  onLocalSkipClick: (index: number) => void
  onGoogleGrantClick: (index: number) => void
  onGoogleSkipClick?: (index: number) => void
  onTrySampleClick: () => void
  // onNotificationSkipClick: (index: number) => void
  onMessageScreenContinueClick: (index: number) => void
  onMessageScreenHowClick: () => void
  googlePermissions: Record<string, boolean>
  onChangeGooglePermissions: (key: string) => (e: ChangeEvent<HTMLInputElement>) => void
  acceptedTerms: boolean
  setAcceptedTerms: (value: boolean) => void
  onMicrosoftGrantClick: (index: number) => void
  isLoading: boolean
  error: string
  onInferenceContinue: () => void
  onInferenceBack: () => void
  onChromeExtensionInstallClick: (index: number) => void
  onChromeExtensionSkipClick: (index: number) => void
  connectedProvider: 'google' | 'microsoft' | null
  onAgentPickerActivate: (selections: AgentSelection[]) => void
  onAgentPickerSkip: (index: number) => void
  activatedAgents: AgentTelegramEntry[]
  userSlug: string
  accountEmail?: string | null
  onTelegramAccountsComplete: (index: number) => void
  onTelegramAccountsSkip: (index: number) => void
  // onAudioGrantClick: (index: number) => void
}

export const OnboardingTemplate = ({
  currentSlideInScreen,
  currentSlideOutScreen,
  onWelcomeScreenContinueClick,
  onGoogleGrantClick,
  onGoogleSkipClick,
  onTrySampleClick,
  googlePermissions,
  onChangeGooglePermissions,
  acceptedTerms,
  setAcceptedTerms,
  onMessageScreenContinueClick,
  onMessageScreenHowClick,
  onMicrosoftGrantClick,
  isLoading,
  error,
  onInferenceContinue,
  onInferenceBack,
  onChromeExtensionInstallClick,
  onChromeExtensionSkipClick,
  connectedProvider,
  onAgentPickerActivate,
  onAgentPickerSkip,
  activatedAgents,
  userSlug,
  accountEmail,
  onTelegramAccountsComplete,
  onTelegramAccountsSkip,
  // onAudioGrantClick,
}: OnboardingTemplateProps) => {
  return (
    <div
      className="flex flex-col h-[100vh] w-full overflow-hidden bg-ks-neutral-50 rounded-[10px]"
      data-tauri-drag-region
    >
      <div
        className="flex flex-1 p-[40px] flex-col justify-center w-full overflow-hidden relative"
        data-tauri-drag-region
      >
        <WelcomeScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={0}
          onContinueClick={onWelcomeScreenContinueClick}
          setAcceptedTerms={setAcceptedTerms}
          acceptedTerms={acceptedTerms}
        />
        <PrivacyMessageScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={1}
          onNextClick={onMessageScreenContinueClick}
          onHowClick={onMessageScreenHowClick}
        />
        <DataSourcePermissionsScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={2}
          googlePermissions={googlePermissions}
          onChangeGooglePermissions={onChangeGooglePermissions}
          onGrantClick={onGoogleGrantClick}
          onSkipClick={onGoogleSkipClick}
          onTrySampleClick={onTrySampleClick}
          onMicrosoftGrantClick={onMicrosoftGrantClick}
          isLoading={isLoading}
          error={error}
        />
        {currentSlideInScreen === 3 && <InferenceSetup onContinue={onInferenceContinue} onBack={onInferenceBack} />}
        <ChromeExtensionScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={4}
          onInstallClick={onChromeExtensionInstallClick}
          onSkipClick={onChromeExtensionSkipClick}
        />
        <AgentPickerScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={5}
          connectedProvider={connectedProvider}
          onActivate={onAgentPickerActivate}
          onSkip={onAgentPickerSkip}
        />
        <TelegramAccountsScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={6}
          agents={activatedAgents}
          userSlug={userSlug}
          accountEmail={accountEmail}
          onComplete={onTelegramAccountsComplete}
          onSkip={onTelegramAccountsSkip}
        />
        {/*<AudioPermissionsScreen
          currentSlideInScreen={currentSlideInScreen}
          currentSlideOutScreen={currentSlideOutScreen}
          index={5}
          onGrantClick={onAudioGrantClick}
        />*/}
      </div>
    </div>
  )
}
