use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

use crate::core::{ProviderId, RateLimitInfo, UsageSnapshot, UsageStatus};

use super::headers::json_timestamp;
use super::{UsageFuture, UsageProvider};

pub struct LocalCodexProvider {
    locations: Vec<PathBuf>,
}

impl LocalCodexProvider {
    pub fn new() -> Self {
        let mut provider = std::env::home_dir().map_or(
            Self { locations: Vec::new() },
            Self::from_home,
        );
        if let Some(home) = std::env::var_os("CODEX_HOME").filter(|home| !home.is_empty()) {
            provider.locations.insert(0, PathBuf::from(home));
        }
        provider
    }

    pub fn from_home(home: impl AsRef<Path>) -> Self {
        let home = home.as_ref();
        Self {
            locations: vec![home.join(".codex"), home.join(".cache").join("codex-runtimes")],
        }
    }

    async fn probe(&self) -> UsageSnapshot {
        let (mut snapshot, found) = detect(self.id(), &self.locations).await;
        if let Some(path) = found {
            if let Some((observed_at, limits)) = codex_limits(path).await {
                let now = snapshot.observed_at;
                snapshot.observed_at = observed_at;
                snapshot.limits = limits
                    .into_iter()
                    .map(|mut limit| {
                        if limit.reset_at.is_some_and(|reset| reset <= now) {
                            limit.remaining = limit.limit;
                            limit.reset_at = None;
                        }
                        limit
                    })
                    .collect();
            }
            if snapshot.limits.is_empty() {
                snapshot.message = Some("Codex detected; no current local quota data found".into());
            }
            snapshot.apply_limits();
        }
        snapshot
    }
}

impl Default for LocalCodexProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageProvider for LocalCodexProvider {
    fn id(&self) -> ProviderId {
        ProviderId::CodexLocal
    }

    fn fetch_usage(&self) -> UsageFuture<'_> {
        Box::pin(self.probe())
    }
}

pub struct LocalAntigravityProvider {
    path: Option<PathBuf>,
}

impl LocalAntigravityProvider {
    pub fn new() -> Self {
        std::env::home_dir().map_or(Self { path: None }, Self::from_home)
    }

    pub fn from_home(home: impl AsRef<Path>) -> Self {
        Self { path: Some(home.as_ref().join(".gemini").join("antigravity")) }
    }
}

impl Default for LocalAntigravityProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageProvider for LocalAntigravityProvider {
    fn id(&self) -> ProviderId {
        ProviderId::AntigravityLocal
    }

    fn fetch_usage(&self) -> UsageFuture<'_> {
        Box::pin(async {
            let (mut snapshot, found) = detect(self.id(), self.path.as_slice()).await;
            if found.is_some() {
                snapshot.message = Some("Local install detected — no quota API".into());
            }
            snapshot
        })
    }
}

async fn detect(id: ProviderId, paths: &[PathBuf]) -> (UsageSnapshot, Option<&Path>) {
    let mut inaccessible = false;
    for path in paths {
        match fs::metadata(path).await {
            Ok(metadata) if metadata.is_dir() => {
                return (UsageSnapshot::new(id, UsageStatus::Online), Some(path));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => inaccessible = true,
        }
    }
    let (status, message) = if inaccessible {
        (UsageStatus::Error, "Could not check the local installation directory")
    } else {
        (UsageStatus::Unconfigured, "Local installation directory not found")
    };
    let mut snapshot = UsageSnapshot::new(id, status);
    snapshot.message = Some(message.into());
    (snapshot, None)
}

type CodexLimits = (DateTime<Utc>, Vec<RateLimitInfo>);

async fn codex_limits(home: &Path) -> Option<CodexLimits> {
    let mut latest = None;
    for path in recent_rollouts(&home.join("sessions")).await {
        if let Ok(Some(report)) = read_rollout(&path).await
            && latest.as_ref().is_none_or(|(time, _)| report.0 > *time)
        {
            latest = Some(report);
        }
    }
    latest
}

async fn recent_rollouts(sessions: &Path) -> Vec<PathBuf> {
    const MAX_ROLLOUTS: usize = 8;
    let mut rollouts = Vec::new();
    for year in date_dirs(sessions, 4).await {
        for month in date_dirs(&year, 2).await {
            for day in date_dirs(&month, 2).await {
                let Ok(mut entries) = fs::read_dir(day).await else { continue };
                let mut files = Vec::new();
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("rollout-") && name.ends_with(".jsonl")
                        && entry.file_type().await.is_ok_and(|kind| kind.is_file())
                    {
                        files.push(entry.path());
                    }
                }
                files.sort_unstable_by(|a, b| b.cmp(a));
                rollouts.extend(files.into_iter().take(MAX_ROLLOUTS - rollouts.len()));
                if rollouts.len() == MAX_ROLLOUTS {
                    return rollouts;
                }
            }
        }
    }
    rollouts
}

async fn date_dirs(path: &Path, digits: usize) -> Vec<PathBuf> {
    let Ok(mut entries) = fs::read_dir(path).await else { return Vec::new() };
    let mut directories = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == digits && name.bytes().all(|byte| byte.is_ascii_digit())
            && entry.file_type().await.is_ok_and(|kind| kind.is_dir())
        {
            directories.push(entry.path());
        }
    }
    directories.sort_unstable_by(|a, b| b.cmp(a));
    directories
}

async fn read_rollout(path: &Path) -> io::Result<Option<CodexLimits>> {
    const TAIL_BYTES: u64 = 512 * 1024;
    let mut file = File::open(path).await?;
    let metadata = file.metadata().await?;
    let fallback_time = metadata.modified()?.into();
    let start = metadata.len().saturating_sub(TAIL_BYTES);
    let mut tail = Vec::new();
    if start != 0 {
        file.seek(SeekFrom::Start(start - 1)).await?;
    }
    file.take(TAIL_BYTES + 1).read_to_end(&mut tail).await?;
    let complete = if start == 0 {
        tail.as_slice()
    } else {
        tail.iter().position(|byte| *byte == b'\n')
            .map_or(&[][..], |newline| &tail[newline + 1..])
    };
    let report = complete
        .rsplit(|byte| *byte == b'\n')
        .find_map(|line| parse_rollout_line(line, fallback_time));
    Ok(report)
}

fn parse_rollout_line(line: &[u8], fallback_time: DateTime<Utc>) -> Option<CodexLimits> {
    // Most lines contain conversation data. Parse only candidate quota events.
    const TOKEN_COUNT: &[u8] = b"\"token_count\"";
    if !line.windows(TOKEN_COUNT.len()).any(|part| part == TOKEN_COUNT) {
        return None;
    }
    let event: Value = serde_json::from_slice(line).ok()?;
    if event["type"].as_str()? != "event_msg" || event["payload"]["type"].as_str()? != "token_count" {
        return None;
    }
    let windows = &event["payload"]["rate_limits"];
    let limits: Vec<_> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|name| {
            let window = &windows[name];
            let used = window["used_percent"].as_f64()?.clamp(0.0, 100.0);
            let window_secs = window["window_minutes"]
                .as_u64()
                .and_then(|minutes| minutes.checked_mul(60))
                .map(Duration::from_secs);
            let label = match window["window_minutes"].as_u64() {
                Some(m) if m <= 360 => "5h Limit",
                Some(m) if m >= 1440 => "Weekly Limit",
                _ if name == "primary" => "5h Limit",
                _ => "Weekly Limit",
            };
            let mut limit = RateLimitInfo::new(label, "%");
            limit.limit = Some(100.0);
            limit.remaining = Some(100.0 - used);
            limit.reset_at = json_timestamp(&window["resets_at"]);
            limit.window = window_secs;
            Some(limit)
        })
        .collect();
    if limits.is_empty() {
        return None;
    }
    let observed_at = json_timestamp(&event["timestamp"]).unwrap_or(fallback_time);
    Some((observed_at, limits))
}
