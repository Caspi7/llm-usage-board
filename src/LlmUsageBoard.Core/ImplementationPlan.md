# Core library implementation plan

Goal: Implement the user-specified .NET 8 core and tests without editing the App project.

Architecture: Provider models are shared by local and HTTP adapters. HTTP, paths, credentials and polling settings are injectable. Polling publishes only the newest request; updates verify downloaded bytes before installation.

1. Models/ProviderModels.cs, Security/DpapiSecretStore.cs, Services/SettingsService.cs: define contracts, encrypted atomic persistence and JSON settings. Verify encrypted round-trip and settings recovery.
2. Providers/: implement Codex event selection, balance parsing and authenticated catalog checks. Verify malformed/truncated JSONL, multiple sessions, status codes and header parsing with deterministic fixtures.
3. Services/UsagePollingService.cs: dynamically filter enabled and configured providers, cancel background polling and suppress superseded results. Verify enable/disable and concurrent requests.
4. Services/GitHubUpdaterService.cs: implement SemVer precedence, release asset selection, streaming SHA-256 verification, and silent installer launch. Verify prerelease ordering and hash mismatch rejection.
5. tests/LlmUsageBoard.Tests/: run the exact requested dotnet test command and resolve all build warnings and failures.

Review focus: partial JSONL writes; missing headers; stale polling responses; cancellation during downloads; malicious or mismatched update assets.
