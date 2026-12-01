# LLM Usage Board

LLM Usage Board is a Windows 11 desktop dashboard and widget for tracking LLM usage. It brings local CLI and cloud API usage into one view so you can see your current limits and review usage over time.

## Features

- View usage and available quota or reset information for configured providers.
- Follow local CLI usage from tools such as Codex and Antigravity, and configure supported cloud API providers in the dashboard.
- Review usage history stored in a local SQLite database and receive threshold notifications.
- Open the dashboard and compact widget from the system tray.
- Check for updates from GitHub Releases and verify downloaded installers with SHA-256.

## Build and run locally

On Windows, install Rust with the MSVC toolchain and the Visual Studio Build Tools with the **Desktop development with C++** workload. Run these commands from the repository root.

```powershell
cargo build --release
cargo run --release
```

The release executable is `target\release\llm-usage-board.exe`.

## Local data

The app stores usage history (`usage.db`), provider settings (`providers.json`), Windows DPAPI-encrypted API keys (`secrets\`), and staged update downloads (`updates\`) under `%LOCALAPPDATA%\LlmUsageBoard`. The uninstaller offers to keep this directory and keeps it by default, including during silent uninstall.

## License

Copyright (c) 2026 Caspi7. LLM Usage Board is licensed under the [Elastic License 2.0 (ELv2)](LICENSE). See [third-party license notices](THIRD_PARTY_LICENSES.md) for dependencies.
