# Desktop privacy and data retention

**Scope:** Knapsack Desktop source, reviewed December 30, 2026 against [`24cfeeb`](https://github.com/knap-ai/knapsack_desktop/tree/24cfeeb63b2024954cfb7e4b77a2a5cbb192359f). This describes the behavior visible in that source revision, not an independent audit of the installed binary, hosted services, or provider contracts. Older releases may behave differently. Hosted Studio and the mobile companion have separate storage and processing paths; this document does not certify them.

Knapsack is local-first, not an offline network sandbox. In Desktop you choose **where AI inference runs**. Account connections, web browsing, sharing, downloads and updates are separate network activities.

## Choose the AI processing mode

| Desktop setting | AI processing | Product analytics and crash diagnostics |
| --- | --- | --- |
| Privacy Off (normal) | Local models or configured hosted providers; hosted routes receive the prompt/context required to produce the answer. Cloud speech may also be used. | Amplitude and Sentry can be enabled by the build and normal-mode initialization. |
| Privacy On — On-device only | The route policy permits local Ollama over loopback, rejects cloud models and blocks cloud inference fallback. Meeting speech uses local transcription when available; install the local model if needed. | The renderer suppresses analytics and closes Sentry; native Sentry initialization is skipped when the application starts in a private mode. Restart after switching from normal mode to establish that startup boundary. |
| Privacy On — Zero-retention inference (ZDR) | Local Ollama or an eligible cloud inference route; cloud requests transmit the prompt/context for processing. Meeting transcription may also use an eligible cloud speech route in this source revision. | Same private-mode telemetry policy as On-device only. |

The ZDR allowlist is **not a blanket promise about all providers**:

- Production Knapsack inference is permitted based on the service owner's ZDR confirmation recorded in the route implementation.
- TrustedRouter is forced to its dedicated ZDR route.
- Groq requires explicit, credential-bound confirmation of the user's data-controls setting; hosted-tool models are excluded. A usable key is not proof of a ZDR contract.
- Local Ollama is eligible only when running a local model at a loopback endpoint. A local endpoint alone cannot independently prove that an externally configured model runtime never forwards data.

These checks enforce route selection; they cannot demonstrate downstream deletion or no-training. The source does not establish retention periods for every cloud processor, provider usage metadata, or service log. An approved inference route is different from retained chats or uploaded content. Do not interpret ZDR as zero retention for the entire product.

The privacy policy is held outside the agent configuration, managed by native Settings, and defaults to normal mode if no policy exists. An unreadable or invalid existing policy defaults to local-only. See the [route rules](src/src-tauri/src/privacy_routes.rs), [policy](src/src-tauri/src/privacy_mode.rs), [renderer controls](src/src/utils/privacyMode.ts) and [speech implementation](src/src-tauri/src/audio/transcribe.rs).

## What is stored on your computer

- Local SQLite stores synchronized account data, connection records, chats, automation records and indexed document information. Local notes, transcripts, audio and agent working files may also persist on the computer. A privacy-setting change is not a deletion operation.
- Provider API keys and gateway credentials are stored in the agent's local JSON token store. Google and Microsoft connection records also store OAuth access/refresh tokens in SQLite. The agent state file-hardening code uses owner-only Unix permissions; this is not a guarantee of equivalent Windows ACLs or application-level encryption at rest. Use an OS-protected account and disk encryption.
- Local data persists until removed via the applicable local data controls; a universal automatic expiration or secure-erasure schedule has not been established from Desktop source.

Sources: [local database](src/src-tauri/src/db/db.rs), [connection record persistence](src/src-tauri/src/db/models/user_connection.rs), [agent service/token storage](src/src-tauri/src/clawd/service.rs), [meeting transcript storage and sharing](src/src/api/transcripts.tsx).

## What leaves the computer

| Activity | Destination and information | Does a private mode stop it? |
| --- | --- | --- |
| Account authorization and refresh | Google or Microsoft authorization services; the default installed configuration brokers authorization-code exchange and refresh through the configured Knapsack API (`api.knapsack.ai`). OAuth credentials and information necessary to identify/authenticate accounts are processed there. This is distinct from sending email/calendar contents for inference. | No. Connected services work in both private modes. |
| Connected services | Google APIs, Microsoft Graph, Slack and other enabled services receive authenticated requests. Connected content is retrieved and may be indexed locally. Cloud-hosted connector tools may process data through the configured service. | No. |
| AI inference and voice | Configured model provider or Knapsack API receives the applicable request (prompt, selected context, and where relevant audio). In normal mode a configured provider fallback may also be used. | On-device mode limits the inference paths; ZDR allows the approved routes described above. |
| Sharing and cloud features | Depending on sharing permissions, notes and transcripts can be uploaded to the configured Knapsack file service. Cloud web search sends its query to Knapsack. User-directed browsing, sending mail/messages and sharing data with an external service necessarily communicate with that service. | Do not rely on the inference setting to disable these independent activities. |
| Account continuity / backup | The experimental account-continuity feature is disabled in default builds. If enabled in a future qualified deployment, separate explicit account/device consent governs encrypted GBrain and structured work-state backups with service-managed recovery. Signing in is not backup consent. | Separate from inference mode; not a currently generally available service. |
| Updates and downloads | App update metadata and installers from GitHub; requested local models (e.g. Whisper model download from Hugging Face) and other dependency/resource downloads. Remote web assets can make normal network requests. | No blanket network block. |
| Analytics and crash reporting | Amplitude product events and Sentry diagnostics in normal mode, detailed below. | App telemetry is suppressed under private mode as described above; it does not revoke telemetry previously delivered. |

Evidence: [Google authorization and refresh](src/src-tauri/src/connections/google/auth.rs), [Microsoft authorization and refresh](src/src-tauri/src/connections/microsoft/auth.rs), [Studio connected tools](src/src-tauri/src/clawd/studio_mcp.rs), [completion provider dispatch](src/src-tauri/src/llm/use_cases/complete.rs), [note and transcript batch sharing](src/src/utils/batchData.tsx), [application integration and web search](src/src/App.tsx), [update endpoints and webview resources](src/src-tauri/tauri.conf.json), [local speech](src/src-tauri/src/local_speech.rs), [experimental backup design](docs/product/authoritative-state-backup.md).

The [data egress manifest](src/src-tauri/data-egress-manifest.json) is a useful inventory, not a system-wide firewall or proof of live egress. In particular, the local speech entries describe the local path, not all ZDR speech paths.

## Normal-mode analytics and diagnostics

Normal-mode analytics initialization enables Amplitude when a device identifier is available. It is not anonymous: identification includes device/user ID, email and organization domain when available, OS and app version. The source does not demonstrate an independent affirmative analytics opt-in. Event properties can contain user-entered automation text, meeting/workspace labels, identifiers, permission information and error text, in addition to usage counts and state. Do not treat the existing analytics implementation as content-free.

Sentry can receive renderer errors, traces and session replay when configured: the current source uses transaction sampling of 100%, replay sampling of 10% of sessions and 100% on errors. Native crash reporting can attach recent log messages and system memory/CPU state. These configuration percentages are not verified deployed settings or proof of what was retained. The source does not establish comprehensive redaction or retention for either vendor.

To suppress app analytics and new crash reporting, choose either private mode in Settings before using the app and restart if switching from normal mode. This does not delete previously sent events or guarantee cancellation of already in-flight work.

Sources: [Amplitude setup and event forwarding](src/src/utils/KNAnalytics.ts), [renderer Sentry setup](src/src/main.tsx), [native Sentry startup](src/src-tauri/src/main.rs), [native crash context](src/src-tauri/src/crash_reporter.rs). Event names from inspected JavaScript/TypeScript call sites are listed in [the analytics appendix](#appendix-observed-amplitude-events).

## Retention and training

Local storage, service authentication, inference, connected service access, diagnostics, and optional uploads have different retention boundaries. The current Desktop source does not establish the deployed service or vendor retention periods, access-log handling, backup expiration, subprocessor retention, or a verified no-training commitment covering all these paths. BYOK processing is also subject to the actual provider/account/model terms. We therefore make no blanket "nothing leaves your device", universal zero-retention or no-training claim in this document.

For the disabled experimental encrypted backup only, the documented design retains the latest three ciphertext snapshots; disabling future uploads does not delete retained snapshots. The authorized recovery service would be able to decrypt recovered content, so this is not zero-knowledge storage. See the [backup design](docs/product/authoritative-state-backup.md) and [egress manifest](src/src-tauri/data-egress-manifest.json). It is not a production retention guarantee.

## Own OAuth credentials / self-hosting

For a source build, Google OAuth exchange supports using your own Google project and client credentials:

1. In Google Cloud, enable the Gmail, Calendar and Drive APIs you intend to use, configure your OAuth consent screen and obtain the OAuth client credentials appropriate for the application's loopback redirect.
2. Set your build-time `VITE_GOOGLE_CLIENT_ID` and configure the loopback redirect `http://localhost:8897/api/knapsack/google/signin` where applicable to your client type. Set `GOOGLE_CLIENT_SECRET` in the native application runtime environment, not in a public frontend variable or committed source.
3. Build against your intended `VITE_KN_API_SERVER` rather than the default public API if you operate a compatible backend. This setting is compiled into multiple Rust and webview routes; changing a running process's environment alone is not sufficient for all paths.
4. Prefer on-device processing with downloaded local models, leave optional sharing disabled, and disable external tools not needed for the task. Use a test profile, no real records, to verify outbound traffic and failure cases before relying on the configuration.

**Important limitations:** direct Google exchange and refresh are attempted when the secret is configured, but on certain errors the implementation falls back to the configured Knapsack-compatible backend. Microsoft authorization and refresh rely on that backend; direct Microsoft desktop exchange is not implemented. Some cloud features have first-party endpoints in source. Telemetry, dependencies, updates, UI resources and user-directed services are separate paths. Own Google credentials alone do not create a strict fully self-hosted/offline deployment. A fail-closed direct-OAuth configuration, compatible self-hosted service support and runtime egress tests are needed before making that claim. See [source-build environment settings](src/.env.example) and the [Google OAuth implementation](src/src-tauri/src/connections/google/auth.rs).

## Verify the privacy boundary

Review the code paths above and the [privacy route tests](src/src-tauri/src/privacy_routes.rs), [privacy gateway tests](src/scripts/privacy-gateway.test.cjs) and [analytics delivery tests](src/scripts/analytics-delivery.test.cjs). Use a clean, network-observed test profile with synthetic data to exercise local inference success/failure, provider switches, speech, OAuth, telemetry and sharing separately. Confirm that an unavailable local model fails without cloud fallback; do not infer an installed binary's behavior from source tests alone.

## Appendix: observed Amplitude events

These are source-level event names, not a report of events delivered to the live Amplitude project. SDK-generated events and hosted telemetry were not independently enumerated. In addition to platform/app/version, events carry the properties assembled at each caller listed in the code. Names are unchanged here so they can be found directly in source.

`AutomationRun`, `CalendarSynced`, `Email Edited`, `Home Screen - loaded`, `Meeting Ending`, `NewAutomationAddSource`, `NewAutomationPreviewClick`, `NewAutomationRemoveSource`, `NewAutomationSubmitClick`, `NewAutomationToHome`, `Notes Batch Uploaded`, `Notes Individually Uploaded`, `Onboarding - Agents Activated`, `Onboarding - Installed Chrome Extension`, `Onboarding - Skipped Agent Picker`, `Onboarding - Skipped Chrome Extension`, `Onboarding - Skipped Google Sign In`, `Onboarding - Skipped Telegram Accounts`, `Onboarding - Telegram Accounts Completed`, `Onboarding Screen - Loaded`, `OnboardingGrantedFilePermissions`, `Pause recording API`, `PermissionsGranted`, `Start recording`, `Stop recording`, `Stop recording API`, `SubmitFollowUpMessage`, `Synthesize: user notes stats`, `Synthesized notes`, `Synthesizing notes`, `Transcripts Batch Uploaded`, `Transcripts Individually Uploaded`, `api_key_save_failed`, `api_key_saved`, `backgroundNotification`, `category_selected`, `channel_connected`, `channel_disconnected`, `chatMessagesAskBot`, `chat_saved_to_library`, `connect_account`, `desktop_paid_activation`, `email_drawer_expanded`, `email_ignored`, `email_reply_sent`, `email_take_action`, `gateway_startup_failed`, `gateway_status_changed`, `knapsack_provider_activated`, `notificationOpenMeeting`, `notificationPush`, `oauth_completed`, `oauth_started`, `onboarding_paid_fast_path_completed`, `onboarding_screen_viewed`, `onboarding_step_completed`, `postMeetingFollowupGeneration`, `recording_start_failed`, `recording_started`, `recording_stop_failed`, `recording_stopped`, `skipped_email_autopilot`, `update_<status>`, `update_available`, `update_error`, `update_install_initiated`.
