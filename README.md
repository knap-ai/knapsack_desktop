# Knapsack 🎒

Knapsack is the safe, simple and open-source way to run [OpenClaw](https://github.com/moltbot/moltbot) (née Moltbot née Clawdbot) on your Mac or Windows PC.

## Download

You don't need to install developer tools or build from source.

- **[Start in Knapsack Studio (no download)](https://studio.knapsack.ai/)** — use Knapsack in your browser.
- **[Download for macOS (universal)](https://github.com/knap-ai/knapsack_desktop/releases/latest#assets)** — choose `Knapsack_*_universal.dmg` for Apple silicon or Intel Macs.
- **[Download for Windows (x64)](https://github.com/knap-ai/knapsack_desktop/releases/latest#assets)** — choose `Knapsack_*_x64-setup.exe` (or the `Knapsack_*_x64_en-US.msi` installer). Windows SmartScreen may warn about a newly signed build before it has established a reputation. Only install from the official release and verify the publisher if prompted.

The desktop downloads link to the latest published stable release; expand **Assets** to find your installer (the `*` represents the release version). Prebuilt installers are currently available for macOS and Windows x64 only.

OpenClaw is a powerful AI agent platform with browser automation, multi-channel messaging, file access, and code execution -- but running it raw means configuring tokens, locking down network bindings, managing process lifecycles, and getting file permissions right. Miss any of those and you have an agent with broad system access listening on all interfaces.

Knapsack wraps OpenClaw in a Tauri desktop app that handles all of that for you:

- **Localhost-only by default** -- The OpenClaw gateway and browser control server bind to `127.0.0.1`. Nothing is exposed to your network.
- **Hardened secret storage** -- API keys and auth tokens are stored in a single `tokens.json` file with `0600` permissions, managed by the Rust backend. No secrets in config files you have to chmod yourself.
- **Managed process lifecycle** -- OpenClaw runs as a managed background service (LaunchAgent on macOS, Windows Service on Windows) with automatic health checks, restart-on-failure, and cleanup of orphaned browser processes.
- **Sensible defaults** -- Knapsack auto-generates secure configuration on first launch so there is no manual `clawdbot.json` setup.
- **Centralized API key management** -- Add your OpenAI, Anthropic, Gemini, Groq, or Ollama endpoint in one place. They are propagated via environment variables, never through URLs.

On top of that safe OpenClaw foundation, Knapsack adds a productivity layer:

## Features

- **Meeting Recording & Transcription** -- Record meetings and get AI-generated notes and summaries
- **Email Management** -- View, search, summarize, and draft emails with AI assistance (Gmail, Outlook)
- **Calendar Integration** -- Sync and manage events from Google Calendar and Microsoft Outlook
- **Document Search** -- Index and semantically search across Google Drive, OneDrive, and local files
- **AI Chat** -- Ask questions across all your connected data sources with semantic search
- **Automations** -- Build workflows with triggers, data sources, and AI prompts (email summaries, meeting prep, lead scoring, and more)
- **Browser Automation** -- Control a browser through OpenClaw's agent with token-authenticated access
- **Local-First** -- Data is stored in a local SQLite database with Qdrant for vector search
- **Ollama Support** -- Run models fully offline via a local Ollama endpoint; manage and delete models from Settings
- **Background AI** -- Toggle AI processing in the background so the app continues working while minimized
- **Token Cost Visibility** -- Per-model token cost estimates surfaced directly in the model picker
- **In-App Updates** -- Updates download silently; a banner prompts you to restart when a new version is ready

## Tech Stack

| Layer | Technology |
|-------|-----------|
| Desktop Framework | Tauri 1.8 |
| Frontend | React 18, TypeScript 5, Vite 6 |
| Styling | Tailwind CSS 3, MUI 5, Emotion |
| Rich Text | TipTap 2 |
| Backend | Rust (Actix-web, Diesel ORM, Tokio) |
| Database | SQLite (Diesel), Qdrant (vector search) |
| AI/LLM | OpenAI, Anthropic, Gemini, Groq, Ollama, llama.cpp |
| Agent Runtime | OpenClaw (bundled) |
| Auth | Google OAuth2, Microsoft OAuth2 |
| Platforms | macOS (universal: arm64 + x86_64), Windows (x64) |

## Build from source / Contributing

**1. Install prerequisites**

<details open>
<summary>macOS</summary>

```bash
xcode-select --install
curl https://sh.rustup.rs -sSf | sh
source "$HOME/.cargo/env"                    # add cargo to your PATH
brew install node                            # Node.js >= 16
npm install --global @tauri-apps/cli@^1      # Tauri CLI
```
</details>

<details>
<summary>Windows</summary>

1. Install [Rust](https://www.rust-lang.org/tools/install) (the installer adds `cargo` to your PATH automatically)
2. Install [Node.js >= 16](https://nodejs.org/)
3. Install the Microsoft C++ build tools — either Visual Studio 2022 with the "Desktop development with C++" workload, or the standalone [Build Tools for Visual Studio](https://aka.ms/vs/17/release/vs_BuildTools.exe)
4. Install the Tauri CLI:
   ```powershell
   npm install --global @tauri-apps/cli@^1
   ```
</details>

<details>
<summary>Linux prerequisites</summary>

```bash
sudo apt install build-essential libssl-dev libgtk-3-dev libwebkit2gtk-4.0-dev libayatana-appindicator3-dev
curl https://sh.rustup.rs -sSf | sh && source "$HOME/.cargo/env"
```
</details>

> **Note:** If you see a `MaxListenersExceededWarning` during `npm install`, it's harmless — just npm opening many download connections at once.

**2. Clone, install, and run:**

```bash
git clone https://github.com/knap-ai/knapsack_desktop.git
cd knapsack_desktop/src
npm install
cp .env.example .env
npm run tauri -- dev
```

> **Important:** All commands after `cd` must run from the **`src/`** directory. If you see `Missing script: "tauri"`, you're in the wrong directory.

This builds the Rust backend and opens the Knapsack desktop window. The first build takes a few minutes while Cargo downloads and compiles dependencies.

## Scripts

| Command | Description |
|---------|-------------|
| `npm run dev` | Start Vite dev server (frontend only) |
| `npm run build` | Compile TypeScript and build Vite assets |
| `npm run preview` | Preview the production build |
| `npm run tauri -- dev` | Run the full Tauri app in dev mode |
| `npm run tauri -- build` | Build the production desktop app |

All commands should be run from the `src/` directory.

## Environment Variables

See `.env.example` for details and links to where you create each credential. The defaults work for local development — you only need to add keys for the specific integrations you want to work on.

> **What's `VITE_`?** Vite (the frontend bundler) exposes any env var starting with `VITE_` to the React frontend. Variables without the prefix are only available to the Rust backend at compile time.

| Variable | Default | Description |
|----------|---------|-------------|
| `VITE_KN_API_SERVER` | `http://localhost:8897` | Backend API URL. The default just works. |
| `MICROSOFT_CLIENT_ID` | `unused` | Azure AD app ID — only needed for Outlook/OneDrive. |
| `VITE_GOOGLE_CLIENT_ID` | *(empty)* | Google OAuth client ID — only needed for Drive/Calendar. |
| `VITE_GOOGLE_DEVELOPER_KEY` | *(empty)* | Google API key — only needed for Drive file listing. |
| `VITE_SENTRY_DSN` | *(empty)* | Sentry DSN for frontend error tracking. |
| `SENTRY_DSN` | *(empty)* | Sentry DSN for Rust backend error tracking. |
| `SENTRY_AUTH_TOKEN` | *(empty)* | Sentry auth token for source map uploads. |

## Authentication Modes

See [Desktop privacy and data retention](PRIVACY.md) for mode-specific data flows, retention limits and self-hosting caveats.

Knapsack supports two authentication modes:

### Default Mode (knap.ai)

By default, Knapsack uses the Knapsack API to handle OAuth token exchange. This is the simplest setup and is used by the official DMG releases. No additional configuration is required beyond setting `VITE_KN_API_SERVER=https://api.knapsack.ai`.

### Direct Google OAuth (source build)

You can configure Knapsack to attempt direct Google OAuth token exchange with your own credentials. This alone does not make the app fully self-hosted:

1. Create a Google Cloud project at https://console.cloud.google.com
2. Enable the Gmail, Google Drive, and Google Calendar APIs
3. Configure the OAuth consent screen
4. Create OAuth 2.0 credentials (Desktop application type)
5. Add `http://localhost:8897/api/knapsack/google/signin` as an authorized redirect URI
6. Set the following environment variables:
   ```bash
   export VITE_GOOGLE_CLIENT_ID=your-client-id
   export GOOGLE_CLIENT_SECRET=your-client-secret
   ```

When `GOOGLE_CLIENT_SECRET` is set at runtime, Knapsack attempts direct Google code exchange and refresh. On certain errors it falls back to the configured backend. Microsoft OAuth still requires the backend. See [self-hosting limitations](PRIVACY.md#own-oauth-credentials--self-hosting).

## Project Structure

```
knapsack_desktop/
├── src/                          # Frontend + Tauri project
│   ├── src/                      # React application
│   │   ├── api/                  # API client functions
│   │   ├── automations/          # Automation definitions & steps
│   │   ├── components/
│   │   │   ├── atoms/            # Base UI elements
│   │   │   ├── molecules/        # Composite components
│   │   │   ├── organisms/        # Feature-level components
│   │   │   └── templates/        # Page layouts
│   │   ├── hooks/                # Custom React hooks
│   │   ├── pages/                # Route pages
│   │   └── utils/                # Shared utilities
│   │
│   ├── src-tauri/                # Rust backend
│   │   ├── src/
│   │   │   ├── api/              # Tauri command handlers
│   │   │   ├── audio/            # Microphone capture
│   │   │   ├── automations/      # Automation execution engine
│   │   │   ├── connections/      # Google & Microsoft OAuth + sync
│   │   │   ├── db/               # Database models & migrations
│   │   │   ├── llm/              # LLM orchestration
│   │   │   ├── memory/           # Semantic search (Qdrant)
│   │   │   ├── search/           # Search implementations
│   │   │   ├── server/           # Actix-web HTTP server
│   │   │   └── transcribe/       # Audio transcription
│   │   ├── Cargo.toml
│   │   └── tauri.conf.json
│   │
│   ├── package.json
│   ├── vite.config.ts
│   └── tailwind.config.cjs
│
└── LICENSE                       # AGPL-3.0
```

## Building for Production

```bash
cd src
npm run tauri -- build
```

Bundled application output is written to `src/src-tauri/target/release/bundle/`.

## Releasing

Releases are fully automated via GitHub Actions. There is no need to create a release manually.

1. Merge your changes to `main`
2. Go to **Actions** → **Release** workflow → **Run workflow** (select the `main` branch)

The workflow will:
- Bump the version (patch) and create a git tag
- Build a universal macOS binary (arm64 + x86_64), sign it, and notarize with Apple
- Build Windows MSI and NSIS installers, sign with AzureSignTool
- Create a GitHub Release with all artifacts and a `latest.json` for the Tauri auto-updater

Required repository secrets: `TAURI_PRIVATE_KEY`, `TAURI_KEY_PASSWORD`, `MACOS_CERTIFICATE`, `MACOS_CERTIFICATE_PASSWORD`, `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD`, `AZURE_KEY_VAULT_URI`, `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_CERT_NAME`.

## macOS Code Signing & Notarization

To distribute a macOS DMG that passes Gatekeeper, you must code sign and notarize the app. An automated script handles the full process.

### Prerequisites

1. **Apple Developer Account** -- Enroll at https://developer.apple.com ($99/year)
2. **Developer ID Application Certificate** -- Create in Apple Developer portal under Certificates, Identifiers & Profiles
3. **App-Specific Password** -- Generate at https://appleid.apple.com for notarization

### Import Your Certificate

```bash
# Import .p12 certificate to keychain (use single quotes if password has special characters)
security import /path/to/certificate.p12 -k ~/Library/Keychains/login.keychain-db -P 'your-password' -T /usr/bin/codesign

# Verify the certificate is installed
security find-identity -v -p codesigning
```

If the certificate shows as "not trusted", download the Apple Developer ID intermediate certificate:
1. Go to https://www.apple.com/certificateauthority/
2. Download "Developer ID - G2" certificate
3. Double-click to install in Keychain

### Set Up Credentials

Copy the example file and fill in your credentials:

```bash
cd src/
cp .env.signing.example .env.signing
```

Edit `.env.signing` with your values:

```bash
export SIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)"
export APPLE_ID="your@email.com"
export APPLE_TEAM_ID="TEAMID"
export APPLE_APP_PASSWORD="xxxx-xxxx-xxxx-xxxx"
```

This file is git-ignored and only read by the signing script.

### Build, Sign & Notarize

```bash
cd src/

# 1. Build the app
npm run tauri -- build

# 2. Sign only (verify locally before submitting to Apple)
bash scripts/sign-and-notarize.sh

# 3. Sign + notarize + staple (one command does everything)
bash scripts/sign-and-notarize.sh --notarize
```

The script automatically:
- Strips unsigned node-llama-cpp binaries (app falls back to remote providers)
- Signs all `.node` native addons, `.dylib` files, and standalone executables
- Signs the bundled Node.js binary with JIT entitlements (required for V8)
- Signs the main Knapsack binary and `.app` bundle (inside-out order)
- With `--notarize`: zips, submits to Apple, waits, and staples the ticket

### What the Script Signs (and Why Order Matters)

Signing must proceed inside-out. The script handles this automatically:

1. `.node` native addons
2. `.dylib` shared libraries
3. Standalone executables (esbuild, spawn-helper, etc.)
4. **Node.js binary** -- signed with special JIT entitlements (`build/entitlements/node.entitlements.plist`) so V8 can compile JavaScript. Without these, Node crashes with SIGTRAP.
5. Main `Knapsack` binary -- signed with full app entitlements (`src-tauri/tauri.entitlements`)
6. `.app` bundle -- outermost signature

### Verify Everything Works

```bash
APP_PATH="src/src-tauri/target/release/bundle/macos/Knapsack.app"

# Check entitlements on Node binary
codesign -d --entitlements - "$APP_PATH/Contents/Resources/resources/node/node"

# Test Node.js can execute JavaScript
"$APP_PATH/Contents/Resources/resources/node/node" -e "console.log('JIT works')"

# Verify Gatekeeper approval
spctl --assess --verbose=4 "$APP_PATH"
```

### Troubleshooting

| Issue | Solution |
|-------|----------|
| `errSecInternalComponent` when signing | Unlock keychain: `security unlock-keychain ~/Library/Keychains/login.keychain-db` |
| Certificate "not trusted" | Install Apple Developer ID intermediate certificate |
| Notarization fails with unsigned binaries | Ensure you're using `sign-and-notarize.sh` (signs everything in correct order) |
| Node crashes with SIGTRAP | Missing JIT entitlements -- check `build/entitlements/node.entitlements.plist` exists |
| "Developer cannot be verified" | App not notarized, or ticket not stapled |

## Windows Code Signing

Windows builds are signed using [AzureSignTool](https://github.com/vcsjones/AzureSignTool) against a certificate stored in Azure Key Vault. This removes the need to export a `.pfx` file to the CI runner.

### Prerequisites

1. **Azure Key Vault** with a code-signing certificate (EV or OV)
2. **Azure App Registration** with `Key Vault Certificate User` role on the vault
3. **AzureSignTool** installed on the build machine:
   ```powershell
   dotnet tool install --global AzureSignTool
   ```

### Signing a build locally

```powershell
AzureSignTool sign `
  -kvu $env:AZURE_KEY_VAULT_URI `
  -kvi $env:AZURE_CLIENT_ID `
  -kvt $env:AZURE_TENANT_ID `
  -kvs $env:AZURE_CLIENT_SECRET `
  -kvc $env:AZURE_CERT_NAME `
  -tr http://timestamp.digicert.com `
  -td sha256 `
  path\to\Knapsack_x64.msi
```

### SmartScreen

SmartScreen reputation is built over time through download volume. Newly signed builds may still show a SmartScreen prompt until the certificate accumulates sufficient reputation. EV certificates bypass this immediately.

## License

This project is licensed under the [GNU Affero General Public License v3.0](LICENSE).
