# Fluent desktop board implementation

Goal: Deliver the requested .NET 8 WPF board and Inno Setup package without changing Core.

Architecture: WPF windows bind to UI models. `IBoardServices` is the single integration boundary for Core polling, connection tests, and GitHub updates. The shipped `PendingCoreServices` reports unavailable operations because Core currently contains only Class1. Replace it in App.OnStartup with an adapter to the completed Core services. Do not add provider network logic to window code.

## Implementation plan

- [x] Configure WinExe, WPF, WinForms and 1.0.0 metadata.
- [x] Add dynamic semantic theme dictionaries and System registry tracking.
- [x] Add UI models, protected credential persistence and explicit Core adapter contract.
- [x] Build responsive provider board, empty state, live countdowns and saved placement.
- [x] Build connections and general settings including async test/update flows.
- [x] Add tray lifecycle, single instance and update handoff.
- [x] Add versioned Inno Setup script with optional shortcuts/startup.
- [ ] Build on Windows with .NET 8 SDK and run the manual checks below.

## Visual tokens

Segoe UI Variable for Windows-native reading; 12px secondary, 14px body, 18px title. Rounded board 14px, cards 10px, controls 6px. Dark base #181A20, card #22252D, text #F5F7FA, muted #B3BCCB. Semantic colors: green #22C55E, amber #F59E0B, red #EF4444, violet #8B5CF6, cyan #06B6D4. Content is left aligned; usage values align right. Compact mode reduces card detail but preserves every quota and error status.

## Core integration

Implement `IBoardServices` using ProviderId, ProviderUsageSnapshot, QuotaMetric, AppSettings, SettingsService, DpapiSecretStore, UsagePollingService and GitHubUpdaterService. Map snapshots to `ProviderCard` / `QuotaRow`, returning only configured providers. Settings and credential persistence are isolated in `BoardStateStore`; replace that implementation with Core SettingsService / DpapiSecretStore when available. Current local persistence uses Windows DPAPI CurrentUser with UI forbidden, never plaintext credentials.

RefreshAsync must return actual provider results and preserve unavailable/error status; TestAsync must validate the selected provider. Update checking returns a verified release descriptor. InstallUpdateAsync prepares and verifies the installer first, then calls the provided handoff callback on the WPF dispatcher immediately before launching it. If launching fails, App reacquires the mutex and restarts polling. Downloads must report progress 0–100. No updater URL or fake update is configured in the UI.

## Verification

Run `dotnet build src/LlmUsageBoard.App/LlmUsageBoard.App.csproj -c Release` then `dotnet publish src/LlmUsageBoard.App/LlmUsageBoard.App.csproj -c Release -r win-x64 --self-contained true -o installer/publish` and `ISCC.exe installer/LlmUsageBoard.iss`.

Manual checks: launch twice; second instance exits without console. Close/minimize hides to tray; Quit removes icon. Change all themes without restart including Windows app theme. Enable/disable each provider; only enabled configured providers render. Blank credentials never erase saved keys; explicit Remove key does. Test runs once and recovers after service errors. Quota boundaries 74/75/94/95 receive correct semantic colors; expired reset reads 'Reset due'. Move/resize board and restart, including disconnected displays. Exercise keyboard focus, long provider/metric names, 150–200% DPI, compact mode and scroll overflow. Test updater failure before and after mutex handoff; tray and polling must recover. Check installer startup option and uninstall shortcuts.
