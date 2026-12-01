//! Download and verify Windows installers published through GitHub Releases.

use std::cmp::Ordering;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use reqwest::{Client, Url, header::ACCEPT};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

const INSTALLER_ARGS: &[&str] = &["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-"];
const CHECKSUM_MANIFEST_NAME: &str = "SHA256SUMS.txt";
const MAX_CHECKSUM_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_SIDECAR_BYTES: usize = 4096;

#[derive(Debug)]
pub enum UpdateError {
    InvalidRepository,
    InvalidVersion(String),
    MissingInstaller,
    AmbiguousInstaller,
    InvalidAssetUrl(String),
    MissingChecksum,
    InvalidChecksum,
    ChecksumMismatch { expected: String, actual: String },
    DownloadSizeMismatch { expected: u64, actual: u64 },
    Http(reqwest::Error),
    Io(io::Error),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRepository => write!(formatter, "invalid GitHub owner or repository"),
            Self::InvalidVersion(tag) => write!(formatter, "invalid semantic version {tag:?}"),
            Self::MissingInstaller => write!(formatter, "release has no matching Windows installer"),
            Self::AmbiguousInstaller => write!(formatter, "select a Windows installer by asset name"),
            Self::InvalidAssetUrl(url) => write!(formatter, "invalid GitHub release asset URL {url:?}"),
            Self::MissingChecksum => write!(formatter, "installer has no published SHA-256 checksum"),
            Self::InvalidChecksum => write!(formatter, "invalid installer SHA-256 checksum"),
            Self::ChecksumMismatch { expected, actual } => {
                write!(formatter, "SHA-256 mismatch (expected {expected}, got {actual})")
            }
            Self::DownloadSizeMismatch { expected, actual } => {
                write!(formatter, "download size mismatch (expected {expected} bytes, got {actual})")
            }
            Self::Http(error) => error.fmt(formatter),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for UpdateError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error)
    }
}

impl From<io::Error> for UpdateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Deserialize)]
pub struct Release {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

impl Release {
    pub fn tag_name(&self) -> &str {
        &self.tag_name
    }

    fn installer(&self, asset_name: Option<&str>) -> Result<&ReleaseAsset, UpdateError> {
        let mut matches = self.assets.iter().filter(|asset| {
            asset.name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("exe"))
                && asset_name.is_none_or(|name| asset.name.eq_ignore_ascii_case(name))
        });
        let asset = matches.next().ok_or(UpdateError::MissingInstaller)?;
        if matches.next().is_some() {
            return Err(UpdateError::AmbiguousInstaller);
        }
        Ok(asset)
    }
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
    digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Clone)]
pub struct GitHubUpdater {
    client: Client,
    latest_endpoint: String,
    asset_origin: Url,
    fallback_url: String,
}

impl GitHubUpdater {
    pub fn new(owner: &str, repository: &str) -> Result<Self, UpdateError> {
        let valid_segment = |segment: &str| {
            !matches!(segment, "" | "." | "..")
                && segment.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                })
        };
        if !valid_segment(owner) || !valid_segment(repository) {
            return Err(UpdateError::InvalidRepository);
        }
        Ok(Self {
            client: Client::builder()
                .https_only(true)
                .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(30))
                .build()?,
            latest_endpoint: format!("https://api.github.com/repos/{owner}/{repository}/releases/latest"),
            asset_origin: Url::parse("https://github.com").expect("valid GitHub origin"),
            fallback_url: format!("https://github.com/{owner}/{repository}/releases/latest"),
        })
    }

    /// Releases page to open for a manual download if updating fails.
    pub fn fallback_url(&self) -> &str {
        &self.fallback_url
    }

    pub async fn fetch_latest(&self) -> Result<Release, UpdateError> {
        Ok(self.client
            .get(&self.latest_endpoint)
            .header(ACCEPT, "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    pub async fn check_for_update(&self, current_version: &str) -> Result<Option<Release>, UpdateError> {
        let current = Version::parse(current_version)?;
        let release = self.fetch_latest().await?;
        let latest = Version::parse(&release.tag_name)?;
        Ok((latest.compare(current) == Ordering::Greater).then_some(release))
    }

    /// Downloads a verified installer into a unique subdirectory of an existing
    /// staging root. Supply the asset name when the release has several EXEs.
    pub async fn download_installer(
        &self,
        release: &Release,
        asset_name: Option<&str>,
        staging_root: &Path,
        mut progress: impl FnMut(DownloadProgress),
    ) -> Result<VerifiedInstaller, UpdateError> {
        let asset = release.installer(asset_name)?;
        let url = self.asset_url(asset)?;
        let expected = self.expected_checksum(release, asset).await?;
        let mut response = self.client.get(url).send().await?.error_for_status()?;
        let total_bytes = asset.size.or_else(|| response.content_length());
        let installer = VerifiedInstaller::stage(staging_root, expected, self.fallback_url.clone())?;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&installer.path)
            .await?;
        let mut hasher = Sha256::new();
        let mut downloaded_bytes = 0;
        progress(DownloadProgress { downloaded_bytes, total_bytes });
        while let Some(chunk) = response.chunk().await? {
            downloaded_bytes += chunk.len() as u64;
            if let Some(expected) = total_bytes.filter(|&total| downloaded_bytes > total) {
                return Err(UpdateError::DownloadSizeMismatch { expected, actual: downloaded_bytes });
            }
            file.write_all(&chunk).await?;
            hasher.update(&chunk);
            progress(DownloadProgress { downloaded_bytes, total_bytes });
        }
        if let Some(expected) = total_bytes.filter(|&total| downloaded_bytes != total) {
            return Err(UpdateError::DownloadSizeMismatch { expected, actual: downloaded_bytes });
        }
        match_digest(&expected, hasher.finalize().into())?;
        file.flush().await?;
        file.sync_all().await?;
        Ok(installer)
    }

    fn asset_url(&self, asset: &ReleaseAsset) -> Result<Url, UpdateError> {
        Url::parse(&asset.browser_download_url)
            .ok()
            .filter(|url| {
                url.origin() == self.asset_origin.origin()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
            .ok_or_else(|| UpdateError::InvalidAssetUrl(asset.browser_download_url.clone()))
    }

    async fn expected_checksum(&self, release: &Release, asset: &ReleaseAsset) -> Result<[u8; 32], UpdateError> {
        let mut manifests = release.assets.iter().filter(|candidate| candidate.name == CHECKSUM_MANIFEST_NAME);
        if let Some(manifest) = manifests.next() {
            if manifests.next().is_some() {
                return Err(UpdateError::InvalidChecksum);
            }
            let body = self.fetch_checksum_text(manifest, MAX_CHECKSUM_MANIFEST_BYTES).await?;
            if let Some(digest) = checksum_manifest_entry(&body, &asset.name)? {
                return Ok(digest);
            }
        }
        if let Some(digest) = &asset.digest {
            return decode_sha256(digest.strip_prefix("sha256:").ok_or(UpdateError::InvalidChecksum)?);
        }
        let sidecar_name = format!("{}.sha256", asset.name);
        let sidecar = release.assets.iter().find(|candidate| candidate.name == sidecar_name)
            .ok_or(UpdateError::MissingChecksum)?;
        let body = self.fetch_checksum_text(sidecar, MAX_SIDECAR_BYTES).await?;
        let line = body.trim();
        if let Some((digest, name)) = line.split_once(char::is_whitespace) {
            let name = name.trim_start();
            if name.strip_prefix('*').unwrap_or(name) != asset.name {
                return Err(UpdateError::InvalidChecksum);
            }
            decode_sha256(digest)
        } else {
            decode_sha256(line)
        }
    }

    async fn fetch_checksum_text(&self, asset: &ReleaseAsset, max_bytes: usize) -> Result<String, UpdateError> {
        let mut response = self.client.get(self.asset_url(asset)?).send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > max_bytes - body.len() {
                return Err(UpdateError::InvalidChecksum);
            }
            body.extend_from_slice(&chunk);
        }
        String::from_utf8(body).map_err(|_| UpdateError::InvalidChecksum)
    }
}

fn checksum_manifest_entry(body: &str, asset_name: &str) -> Result<Option<[u8; 32]>, UpdateError> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut matching_entries = body.lines().filter_map(|line| {
        let (digest, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim_start();
        (name.strip_prefix('*').unwrap_or(name) == asset_name).then_some(digest)
    });
    let digest = matching_entries.next();
    if matching_entries.next().is_some() {
        return Err(UpdateError::InvalidChecksum);
    }
    digest.map(decode_sha256).transpose()
}

fn decode_sha256(text: &str) -> Result<[u8; 32], UpdateError> {
    let mut digest = [0; 32];
    hex::decode_to_slice(text, &mut digest).map_err(|_| UpdateError::InvalidChecksum)?;
    Ok(digest)
}

fn match_digest(expected: &[u8; 32], actual: [u8; 32]) -> Result<(), UpdateError> {
    if *expected == actual {
        Ok(())
    } else {
        Err(UpdateError::ChecksumMismatch {
            expected: hex::encode(expected),
            actual: hex::encode(actual),
        })
    }
}

#[derive(Debug)]
pub struct HandoffError {
    pub reason: UpdateError,
    pub fallback_url: String,
}

impl fmt::Display for HandoffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "installer handoff failed ({})", self.reason)
    }
}

impl std::error::Error for HandoffError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.reason)
    }
}

#[derive(Debug)]
pub struct VerifiedInstaller {
    path: PathBuf,
    expected: [u8; 32],
    fallback_url: String,
    launched: bool,
}

impl VerifiedInstaller {
    fn stage(root: &Path, expected: [u8; 32], fallback_url: String) -> io::Result<Self> {
        static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);
        let root = std::path::absolute(root)?;
        loop {
            let id = NEXT_STAGE.fetch_add(1, AtomicOrdering::Relaxed);
            let directory = root.join(format!("llm-usage-update-{}-{id}", std::process::id()));
            match std::fs::create_dir(&directory) {
                Ok(()) => return Ok(Self {
                    path: directory.join("installer.exe"),
                    expected,
                    fallback_url,
                    launched: false,
                }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Rechecks the installer, releases the caller's single-instance mutex, and
    /// starts Inno Setup. Run on the mutex-owning thread if the mutex requires it.
    /// The caller can exit after a successful launch. The installer remains in
    /// staging. If launching fails after release, a caller staying open can reacquire
    /// its mutex before offering the manual releases URL.
    pub fn handoff(self, release_mutex: impl FnOnce() -> io::Result<()>) -> Result<(), HandoffError> {
        if cfg!(windows) {
            self.handoff_with(release_mutex, launch_installer)
        } else {
            Err(self.handoff_error(io::Error::new(io::ErrorKind::Unsupported, "Inno Setup requires Windows").into()))
        }
    }

    fn handoff_with<T>(
        mut self,
        release_mutex: impl FnOnce() -> io::Result<()>,
        launch: impl FnOnce(&Path, &[&str]) -> io::Result<T>,
    ) -> Result<T, HandoffError> {
        let result = (|| {
            let mut options = File::options();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_SHARE_READ: u32 = 1;
                // Allow the child to read the executable while excluding writes and deletion.
                options.share_mode(FILE_SHARE_READ);
            }
            let mut file = options.open(&self.path)?;
            let mut hasher = Sha256::new();
            io::copy(&mut file, &mut hasher)?;
            match_digest(&self.expected, hasher.finalize().into())?;
            release_mutex()?;
            let child = launch(&self.path, INSTALLER_ARGS)?;
            self.launched = true;
            Ok(child)
        })();
        result.map_err(|reason| self.handoff_error(reason))
    }

    fn handoff_error(&self, reason: UpdateError) -> HandoffError {
        HandoffError { reason, fallback_url: self.fallback_url.clone() }
    }
}

fn launch_installer(path: &Path, args: &[&str]) -> io::Result<()> {
    let result = std::process::Command::new(path).args(args).spawn();
    #[cfg(windows)]
    if result.as_ref().is_err_and(|error| error.raw_os_error() == Some(740)) {
        return launch_elevated(path, args);
    }
    result.map(|_| ())
}

#[cfg(windows)]
fn launch_elevated(path: &Path, args: &[&str]) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{HINSTANCE, HWND};
    use windows::Win32::UI::WindowsAndMessaging::{SHOW_WINDOW_CMD, SW_HIDE};
    use windows::core::{PCWSTR, w};

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            window: HWND,
            operation: PCWSTR,
            file: PCWSTR,
            parameters: PCWSTR,
            directory: PCWSTR,
            show: SHOW_WINDOW_CMD,
        ) -> HINSTANCE;
    }

    let file: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let parameters: Vec<u16> = args.join(" ").encode_utf16().chain([0]).collect();
    // Both strings are null-terminated and stay alive for the shell call.
    let result = unsafe {
        ShellExecuteW(HWND::default(), w!("runas"), PCWSTR(file.as_ptr()),
            PCWSTR(parameters.as_ptr()), PCWSTR::null(), SW_HIDE)
    }.0 as usize;
    if result > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!("Windows shell declined installer elevation (code {result})")))
    }
}

impl Drop for VerifiedInstaller {
    fn drop(&mut self) {
        if !self.launched {
            let _ = std::fs::remove_file(&self.path);
            if let Some(directory) = self.path.parent() {
                let _ = std::fs::remove_dir(directory);
            }
        }
    }
}

/// Compares SemVer precedence. GitHub tags may have a leading lowercase `v`.
pub fn compare_versions(left: &str, right: &str) -> Result<Ordering, UpdateError> {
    Ok(Version::parse(left)?.compare(Version::parse(right)?))
}

struct Version<'a> {
    core: [&'a str; 3],
    prerelease: Option<&'a str>,
}

impl<'a> Version<'a> {
    fn parse(tag: &'a str) -> Result<Self, UpdateError> {
        let invalid = || UpdateError::InvalidVersion(tag.into());
        let tag = tag.strip_prefix('v').unwrap_or(tag);
        let (version, build) = tag
            .split_once('+')
            .map_or((tag, None), |(version, build)| (version, Some(build)));
        let (core, prerelease) = version
            .split_once('-')
            .map_or((version, None), |(core, pre)| (core, Some(pre)));
        let mut parts = core.split('.');
        let core = [
            parts.next().ok_or_else(invalid)?,
            parts.next().ok_or_else(invalid)?,
            parts.next().ok_or_else(invalid)?,
        ];
        if parts.next().is_some()
            || core.iter().any(|part| !is_numeric(part) || has_leading_zero(part))
            || prerelease.is_some_and(|pre| {
                pre.split('.').any(|part| {
                    !valid_identifier(part) || (is_numeric(part) && has_leading_zero(part))
                })
            })
            || build.is_some_and(|build| !build.split('.').all(valid_identifier))
        {
            return Err(invalid());
        }
        Ok(Self { core, prerelease })
    }

    fn compare(self, other: Self) -> Ordering {
        for (left, right) in self.core.into_iter().zip(other.core) {
            let order = compare_numeric(left, right);
            if order != Ordering::Equal {
                return order;
            }
        }
        match (self.prerelease, other.prerelease) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => compare_prerelease(left, right),
        }
    }
}

fn valid_identifier(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn is_numeric(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
}

fn has_leading_zero(part: &str) -> bool {
    part.len() > 1 && part.starts_with('0')
}

fn compare_numeric(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn compare_prerelease(left: &str, right: &str) -> Ordering {
    for (left, right) in left.split('.').zip(right.split('.')) {
        let order = match (is_numeric(left), is_numeric(right)) {
            (true, true) => compare_numeric(left, right),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left.split('.').count().cmp(&right.split('.').count())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use serde_json::{Value, json};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const INSTALLER: &[u8] = b"fixture with known contents";
    const FALLBACK_URL: &str = "https://github.com/acme/usage/releases/latest";
    const LATEST_PATH: &str = "/repos/acme/usage/releases/latest";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT_SCRATCH.fetch_add(1, AtomicOrdering::Relaxed);
                let directory = std::env::temp_dir().join(format!("llm-usage-updater-test-{}-{id}", std::process::id()));
                match std::fs::create_dir(&directory) {
                    Ok(()) => return Self(directory),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create test directory: {error}"),
                }
            }
        }

        fn assert_empty(&self) {
            assert!(self.0.read_dir().unwrap().next().is_none());
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_updater(server: &MockServer) -> GitHubUpdater {
        GitHubUpdater {
            client: Client::builder().no_proxy().build().unwrap(),
            latest_endpoint: format!("{}{LATEST_PATH}", server.uri()),
            asset_origin: server.uri().parse().unwrap(),
            fallback_url: FALLBACK_URL.into(),
        }
    }

    fn asset(server: &MockServer, name: &str, digest: Option<String>, size: u64) -> Value {
        json!({
            "name": name,
            "browser_download_url": format!("{}/{name}", server.uri()),
            "digest": digest,
            "size": size,
        })
    }

    fn release(assets: Vec<Value>) -> Release {
        serde_json::from_value(json!({"tag_name": "v1.2.3", "assets": assets})).unwrap()
    }

    fn digest(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    async fn serve_installer(server: &MockServer, name: &str) {
        Mock::given(method("GET")).and(path(format!("/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(INSTALLER))
            .expect(1)
            .mount(server)
            .await;
    }

    #[test]
    fn semver_precedence_follows_the_spec_including_v_tags() {
        let ordered = [
            "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta", "1.0.0-beta.2",
            "1.0.0-beta.11", "1.0.0-rc.1", "v1.0.0", "1.0.1", "1.10.0", "2.0.0",
        ];
        for pair in ordered.windows(2) {
            assert_eq!(compare_versions(pair[0], pair[1]).unwrap(), Ordering::Less);
            assert_eq!(compare_versions(pair[1], pair[0]).unwrap(), Ordering::Greater);
        }
        assert_eq!(compare_versions("v1.0.0+build.007", "1.0.0+other").unwrap(), Ordering::Equal);
        assert_eq!(compare_versions("999999999999999999999.0.0", "2.0.0").unwrap(), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0-1", "1.0.0-1a").unwrap(), Ordering::Less);
    }

    #[test]
    fn rejects_invalid_version_and_repository_formats() {
        for version in ["", "vv1.0.0", "0.1", "1.0.0.0", "1.01.0", "1.0.0-", "1.0.0-01", "1.0.0-alpha..1", "1.0.0+", "1.0.0+x+y", "1.0.0-ä"] {
            assert!(matches!(compare_versions(version, "1.0.0"), Err(UpdateError::InvalidVersion(tag)) if tag == version));
        }
        for owner in ["..", "", "a/b", "a?b", "a%2fb"] {
            assert!(matches!(GitHubUpdater::new(owner, "usage"), Err(UpdateError::InvalidRepository)));
        }
        let updater = GitHubUpdater::new("acme", "usage").unwrap();
        assert_eq!(updater.fallback_url(), FALLBACK_URL);
        assert_eq!(updater.latest_endpoint, "https://api.github.com/repos/acme/usage/releases/latest");
    }

    #[tokio::test]
    async fn latest_release_is_checked_and_download_reports_progress() {
        let server = MockServer::start().await;
        let updater = test_updater(&server);
        let scratch = Scratch::new();
        let installer_asset = asset(&server, "Setup.EXE", Some(format!("sha256:{}", digest(INSTALLER))), INSTALLER.len() as u64);
        Mock::given(method("GET")).and(path(LATEST_PATH)).and(header("accept", "application/vnd.github+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tag_name": "v1.2.3",
                "assets": [installer_asset],
            })))
            .expect(2)
            .mount(&server)
            .await;
        serve_installer(&server, "Setup.EXE").await;

        assert!(updater.check_for_update("1.2.3+local").await.unwrap().is_none());
        let release = updater.check_for_update("1.2.3-rc.1").await.unwrap().unwrap();
        assert_eq!(release.tag_name(), "v1.2.3");
        let mut events = Vec::new();
        let installer = updater.download_installer(&release, None, &scratch.0, |event| events.push(event)).await.unwrap();
        assert_eq!(std::fs::read(installer.path()).unwrap(), INSTALLER);
        assert_eq!(events[0].downloaded_bytes, 0);
        assert_eq!(events.last().unwrap().downloaded_bytes, INSTALLER.len() as u64);
        assert!(events.iter().all(|event| event.total_bytes == Some(INSTALLER.len() as u64)));
        assert!(events.windows(2).all(|pair| pair[0].downloaded_bytes < pair[1].downloaded_bytes));
        drop(installer);
        scratch.assert_empty();
    }

    #[tokio::test]
    async fn sidecar_and_named_asset_are_supported() {
        let server = MockServer::start().await;
        let updater = test_updater(&server);
        let scratch = Scratch::new();
        let release = release(vec![
            asset(&server, "setup-x64.exe", None, INSTALLER.len() as u64),
            asset(&server, "setup-arm64.exe", None, 1),
            asset(&server, "setup-x64.exe.sha256", None, 0),
        ]);
        assert!(matches!(release.installer(None), Err(UpdateError::AmbiguousInstaller)));
        assert!(matches!(release.installer(Some("setup.zip")), Err(UpdateError::MissingInstaller)));
        Mock::given(method("GET")).and(path("/setup-x64.exe.sha256"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!("{} *setup-x64.exe\r\n", digest(INSTALLER).to_uppercase())))
            .expect(1)
            .mount(&server)
            .await;
        serve_installer(&server, "setup-x64.exe").await;
        let installer = updater.download_installer(&release, Some("setup-x64.exe"), &scratch.0, |_| {}).await.unwrap();
        assert_eq!(std::fs::read(installer.path()).unwrap(), INSTALLER);
    }

    #[tokio::test]
    async fn release_checksum_manifest_takes_precedence_over_asset_digest() {
        let server = MockServer::start().await;
        let updater = test_updater(&server);
        let scratch = Scratch::new();
        let name = "LlmUsageBoard_Setup_x64_1.3.0.exe";
        let release = release(vec![
            asset(&server, name, Some(format!("sha256:{}", digest(b"wrong"))), INSTALLER.len() as u64),
            asset(&server, CHECKSUM_MANIFEST_NAME, None, 0),
        ]);
        let manifest = format!(
            "\u{feff}{}  other.exe\r\n{} *{name}\r\n",
            digest(b"another asset"),
            digest(INSTALLER).to_uppercase(),
        );
        Mock::given(method("GET")).and(path(format!("/{CHECKSUM_MANIFEST_NAME}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(manifest))
            .expect(1)
            .mount(&server)
            .await;
        serve_installer(&server, name).await;

        let installer = updater.download_installer(&release, None, &scratch.0, |_| {}).await.unwrap();
        assert_eq!(std::fs::read(installer.path()).unwrap(), INSTALLER);
    }

    #[tokio::test]
    async fn incorrect_manifest_checksum_does_not_fall_back_to_asset_digest() {
        let server = MockServer::start().await;
        let updater = test_updater(&server);
        let scratch = Scratch::new();
        let name = "setup.exe";
        let release = release(vec![
            asset(&server, name, Some(format!("sha256:{}", digest(INSTALLER))), INSTALLER.len() as u64),
            asset(&server, CHECKSUM_MANIFEST_NAME, None, 0),
        ]);
        Mock::given(method("GET")).and(path(format!("/{CHECKSUM_MANIFEST_NAME}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!("{}  {name}\n", digest(b"wrong"))))
            .expect(1)
            .mount(&server)
            .await;
        serve_installer(&server, name).await;

        assert!(matches!(
            updater.download_installer(&release, None, &scratch.0, |_| {}).await,
            Err(UpdateError::ChecksumMismatch { .. })
        ));
        scratch.assert_empty();
    }

    #[test]
    fn manifest_requires_one_valid_checksum_for_the_exact_filename() {
        let digest = digest(INSTALLER);
        assert!(checksum_manifest_entry(&format!("{digest}  other-setup.exe"), "setup.exe").unwrap().is_none());
        let duplicate = format!("{digest}  setup.exe\n{digest} *setup.exe");
        for manifest in [
            "bad  setup.exe",
            &duplicate,
        ] {
            assert!(matches!(checksum_manifest_entry(manifest, "setup.exe"), Err(UpdateError::InvalidChecksum)));
        }
    }

    #[tokio::test]
    async fn unavailable_or_untrusted_assets_never_stage_an_installer() {
        let server = MockServer::start().await;
        let updater = test_updater(&server);
        let scratch = Scratch::new();
        let missing = release(vec![asset(&server, "setup.exe", None, 1)]);
        assert!(matches!(updater.download_installer(&missing, None, &scratch.0, |_| {}).await, Err(UpdateError::MissingChecksum)));
        let malformed = release(vec![asset(&server, "setup.exe", Some("sha256:bad".into()), 1)]);
        assert!(matches!(updater.download_installer(&malformed, None, &scratch.0, |_| {}).await, Err(UpdateError::InvalidChecksum)));
        let foreign = release(vec![json!({
            "name": "setup.exe",
            "browser_download_url": "https://example.com/setup.exe",
        })]);
        assert!(matches!(updater.download_installer(&foreign, None, &scratch.0, |_| {}).await, Err(UpdateError::InvalidAssetUrl(_))));
        scratch.assert_empty();
    }

    #[tokio::test]
    async fn corrupt_and_truncated_downloads_are_removed() {
        let server = MockServer::start().await;
        let updater = test_updater(&server);
        let scratch = Scratch::new();
        let corrupt = release(vec![asset(&server, "corrupt.exe", Some(format!("sha256:{}", digest(b"wrong"))), INSTALLER.len() as u64)]);
        let truncated = release(vec![asset(&server, "truncated.exe", Some(format!("sha256:{}", digest(INSTALLER))), INSTALLER.len() as u64 + 1)]);
        serve_installer(&server, "corrupt.exe").await;
        serve_installer(&server, "truncated.exe").await;
        assert!(matches!(updater.download_installer(&corrupt, None, &scratch.0, |_| {}).await, Err(UpdateError::ChecksumMismatch { .. })));
        assert!(matches!(updater.download_installer(&truncated, None, &scratch.0, |_| {}).await, Err(UpdateError::DownloadSizeMismatch { .. })));
        scratch.assert_empty();
    }

    #[test]
    fn handoff_releases_mutex_before_launching_inno_with_silent_arguments() {
        let scratch = Scratch::new();
        let installer = staged_fixture(&scratch);
        let released = Cell::new(false);
        let installer_path = installer.path().to_owned();
        installer.handoff_with(
            || { released.set(true); Ok(()) },
            |path, args| {
                assert!(released.get());
                assert_eq!(path, installer_path);
                assert_eq!(args, ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-"]);
                Ok(())
            },
        ).unwrap();
        assert!(installer_path.is_file());
    }

    #[test]
    fn handoff_rejects_tampering_and_exposes_fallback_on_release_or_launch_failure() {
        let scratch = Scratch::new();
        let installer = staged_fixture(&scratch);
        std::fs::write(installer.path(), b"modified after download").unwrap();
        let error = installer.handoff_with::<()>(|| panic!("must keep mutex"), |_, _| panic!("must not launch")).unwrap_err();
        assert!(matches!(error.reason, UpdateError::ChecksumMismatch { .. }));
        assert_eq!(error.fallback_url, FALLBACK_URL);
        scratch.assert_empty();

        let installer = staged_fixture(&scratch);
        let error = installer.handoff_with::<()>(|| Err(io::Error::other("mutex")), |_, _| panic!("must not launch")).unwrap_err();
        assert!(matches!(error.reason, UpdateError::Io(error) if error.to_string() == "mutex"));
        assert_eq!(error.fallback_url, FALLBACK_URL);
        scratch.assert_empty();

        let installer = staged_fixture(&scratch);
        let error = installer.handoff_with::<()>(|| Ok(()), |_, _| Err(io::Error::other("launch"))).unwrap_err();
        assert!(matches!(error.reason, UpdateError::Io(error) if error.to_string() == "launch"));
        assert_eq!(error.fallback_url, FALLBACK_URL);
        scratch.assert_empty();
    }

    fn staged_fixture(scratch: &Scratch) -> VerifiedInstaller {
        let installer = VerifiedInstaller::stage(
            &scratch.0,
            Sha256::digest(INSTALLER).into(),
            FALLBACK_URL.into(),
        )
        .unwrap();
        std::fs::write(installer.path(), INSTALLER).unwrap();
        installer
    }
}
