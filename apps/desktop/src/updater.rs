use std::{
    fs, io,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_REPOSITORY: &str = "extoci/nanoctl";
pub const CHECK_INTERVAL: Duration = Duration::from_secs(8 * 60 * 60);
pub const DISMISSAL_SUPPRESSION: Duration = Duration::from_secs(24 * 60 * 60);
const GITHUB_API_BASE: &str = "https://api.github.com";
const GITHUB_DOWNLOAD_BASE: &str = "https://github.com";
const MAX_RELEASES_BYTES: usize = 2 * 1024 * 1024;
const RELEASES_PER_PAGE: usize = 100;
const MAX_RELEASE_PAGES: usize = 5;
const MAX_CHECKSUM_BYTES: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateAsset {
    pub name: String,
    pub url: String,
    pub checksum_url: String,
    pub sha256: String,
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub tag: String,
    pub release_url: String,
    pub asset: UpdateAsset,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseCheckOutcome {
    UpToDate { latest: String },
    Available(UpdateInfo),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckErrorKind {
    Offline,
    RateLimited,
    Tls,
    Http,
    MalformedResponse,
    NoCompatibleRelease,
    MissingAsset,
    InvalidChecksum,
}

impl CheckErrorKind {
    pub fn user_message(self) -> &'static str {
        match self {
            Self::Offline => {
                "You appear to be offline. Check your network connection and try again."
            }
            Self::RateLimited => "GitHub is rate-limiting update checks. Try again later.",
            Self::Tls => "A secure connection to GitHub could not be established.",
            Self::Http => "GitHub could not complete the update check.",
            Self::MalformedResponse => "GitHub returned an unexpected update response.",
            Self::NoCompatibleRelease => "No compatible nanoctl release is available yet.",
            Self::MissingAsset => {
                "The latest release does not include a verified desktop build for this device."
            }
            Self::InvalidChecksum => "The update checksum could not be verified.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckError {
    pub kind: CheckErrorKind,
    detail: String,
}

impl CheckError {
    fn new(kind: CheckErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    pub fn user_message(&self) -> &'static str {
        self.kind.user_message()
    }
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for CheckError {}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct UpdatePreferences {
    #[serde(default)]
    pub skipped_version: Option<String>,
    #[serde(default)]
    pub dismissed_version: Option<String>,
    #[serde(default)]
    pub dismissed_at_unix: Option<u64>,
    #[serde(default)]
    pub last_checked_unix: Option<u64>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub update: Option<UpdateInfo>,
}

#[derive(Clone, Debug)]
pub struct UpdateStore {
    path: PathBuf,
}

impl UpdateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_path() -> PathBuf {
        directories::ProjectDirs::from("dev", "nanoctl", "nanoctl")
            .map(|dirs| dirs.config_dir().join("desktop-updater.json"))
            .unwrap_or_else(|| PathBuf::from("desktop-updater.json"))
    }

    pub fn for_app() -> Self {
        Self::new(Self::default_path())
    }

    pub fn load(&self) -> UpdatePreferences {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, preferences: &UpdatePreferences) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = self
            .path
            .with_extension(format!("json.tmp-{}", std::process::id()));
        let bytes = serde_json::to_vec_pretty(preferences).map_err(io::Error::other)?;
        fs::write(&temporary, bytes)?;

        #[cfg(windows)]
        {
            let _ = fs::remove_file(&self.path);
        }
        if let Err(error) = fs::rename(&temporary, &self.path) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(())
    }

    #[cfg(test)]
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateSnapshot {
    pub current_version: String,
    pub checking: bool,
    pub last_checked_unix: Option<u64>,
    pub latest_version: Option<String>,
    pub update: Option<UpdateInfo>,
    pub error_kind: Option<CheckErrorKind>,
    pub error: Option<String>,
    pub skipped_version: Option<String>,
    pub dismissed_version: Option<String>,
    pub dismissed_at_unix: Option<u64>,
}

impl UpdateSnapshot {
    pub fn initial() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            checking: false,
            last_checked_unix: None,
            latest_version: None,
            update: None,
            error_kind: None,
            error: None,
            skipped_version: None,
            dismissed_version: None,
            dismissed_at_unix: None,
        }
    }

    pub fn visible_update_at(&self, now_unix: u64) -> Option<&UpdateInfo> {
        let update = self.update.as_ref()?;
        if self.skipped_version.as_deref() == Some(update.version.as_str()) {
            return None;
        }
        if self.dismissed_version.as_deref() == Some(update.version.as_str()) {
            let dismissed_at = self.dismissed_at_unix.unwrap_or(0);
            if now_unix.saturating_sub(dismissed_at) < DISMISSAL_SUPPRESSION.as_secs() {
                return None;
            }
        }
        Some(update)
    }

    pub fn update_is_skipped(&self) -> bool {
        match (&self.update, &self.skipped_version) {
            (Some(update), Some(skipped)) => update.version == *skipped,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum UpdateCommand {
    CheckNow,
    SkipVersion(String),
    DismissVersion(String),
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

pub fn update_client() -> Result<reqwest::Client, CheckError> {
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(3))
        .timeout(Duration::from_secs(12))
        .user_agent(concat!("nanoctl-desktop/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| map_reqwest_error(error, "initialize the update client"))
}

pub async fn check_for_update(
    client: &reqwest::Client,
    repository: &str,
    current_version: &str,
) -> Result<ReleaseCheckOutcome, CheckError> {
    check_for_update_with_api_base(client, repository, current_version, GITHUB_API_BASE).await
}

async fn check_for_update_with_api_base(
    client: &reqwest::Client,
    repository: &str,
    current_version: &str,
    api_base: &str,
) -> Result<ReleaseCheckOutcome, CheckError> {
    check_for_update_with_bases(
        client,
        repository,
        current_version,
        api_base,
        GITHUB_DOWNLOAD_BASE,
    )
    .await
}

async fn check_for_update_with_bases(
    client: &reqwest::Client,
    repository: &str,
    current_version: &str,
    api_base: &str,
    download_base: &str,
) -> Result<ReleaseCheckOutcome, CheckError> {
    validate_repository(repository)?;
    let current = parse_installed_version(current_version)?;
    let (release, latest) = fetch_release(client, repository, &current, api_base).await?;
    if latest <= current {
        return Ok(ReleaseCheckOutcome::UpToDate {
            latest: latest.to_string(),
        });
    }

    let tag = release.tag_name.clone();
    let (asset, checksum_asset) = select_desktop_asset(
        &release.assets,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )?;
    let asset_url = validate_asset_url_with_base(download_base, repository, &tag, asset)?;
    let checksum_url =
        validate_asset_url_with_base(download_base, repository, &tag, checksum_asset)?;
    let checksum_bytes = fetch_bytes(client, &checksum_url, MAX_CHECKSUM_BYTES).await?;
    let checksum_text = String::from_utf8(checksum_bytes).map_err(|_| {
        CheckError::new(
            CheckErrorKind::InvalidChecksum,
            "update checksum is not valid UTF-8",
        )
    })?;
    let sha256 = parse_sha256_sidecar(&checksum_text, &asset.name)?;

    Ok(ReleaseCheckOutcome::Available(UpdateInfo {
        version: latest.to_string(),
        release_url: release_page_url(repository, &tag),
        tag,
        asset: UpdateAsset {
            name: asset.name.clone(),
            url: asset_url,
            checksum_url,
            sha256,
            size: asset.size,
        },
    }))
}

async fn fetch_release(
    client: &reqwest::Client,
    repository: &str,
    current: &Version,
    api_base: &str,
) -> Result<(GitHubRelease, Version), CheckError> {
    // Stable installations may need to pass several pages of prereleases.
    for page in 1..=MAX_RELEASE_PAGES {
        let url = format!(
            "{api_base}/repos/{repository}/releases?per_page={RELEASES_PER_PAGE}&page={page}"
        );
        let bytes = fetch_bytes(client, &url, MAX_RELEASES_BYTES).await?;
        let releases = parse_releases_json(&bytes)?;
        if let Ok(candidate) = select_release(&releases, current) {
            return Ok(candidate);
        }
        if releases.len() < RELEASES_PER_PAGE {
            break;
        }
    }
    Err(CheckError::new(
        CheckErrorKind::NoCompatibleRelease,
        "GitHub has no compatible nanoctl release within the release search limit",
    ))
}

async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, CheckError> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| map_reqwest_error(error, "contact GitHub"))?;
    let status = response.status();
    if !status.is_success() {
        let remaining = response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        return Err(response_error(status, remaining));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            "GitHub update response exceeds the size limit",
        ));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| map_reqwest_error(error, "read the GitHub update response"))?;
    if bytes.len() > max_bytes {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            "GitHub update response exceeds the size limit",
        ));
    }
    Ok(bytes.to_vec())
}

fn response_error(status: reqwest::StatusCode, rate_limit_remaining: Option<u64>) -> CheckError {
    let kind = if is_rate_limited(status, rate_limit_remaining) {
        CheckErrorKind::RateLimited
    } else {
        CheckErrorKind::Http
    };
    CheckError::new(kind, format!("GitHub update request failed with {status}"))
}

fn is_rate_limited(status: reqwest::StatusCode, rate_limit_remaining: Option<u64>) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN && rate_limit_remaining == Some(0))
}

fn map_reqwest_error(error: reqwest::Error, action: &str) -> CheckError {
    let detail = error.to_string();
    let lowercase = detail.to_ascii_lowercase();
    let kind = if lowercase.contains("tls")
        || lowercase.contains("certificate")
        || lowercase.contains("ssl")
    {
        CheckErrorKind::Tls
    } else if error.is_timeout() || error.is_connect() || lowercase.contains("dns") {
        CheckErrorKind::Offline
    } else {
        CheckErrorKind::Http
    };
    CheckError::new(kind, format!("could not {action}: {detail}"))
}

fn parse_releases_json(bytes: &[u8]) -> Result<Vec<GitHubRelease>, CheckError> {
    serde_json::from_slice(bytes).map_err(|error| {
        CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("GitHub release JSON is malformed: {error}"),
        )
    })
}

fn select_release(
    releases: &[GitHubRelease],
    current: &Version,
) -> Result<(GitHubRelease, Version), CheckError> {
    let include_prereleases = !current.pre.is_empty();
    releases
        .iter()
        .filter_map(|release| {
            let (tag, version) = parse_release_tag(&release.tag_name).ok()?;
            (include_prereleases || (version.pre.is_empty() && !release.prerelease)).then(|| {
                (
                    GitHubRelease {
                        tag_name: tag,
                        prerelease: release.prerelease,
                        assets: release.assets.clone(),
                    },
                    version,
                )
            })
        })
        .max_by(|(_, left), (_, right)| left.cmp(right))
        .ok_or_else(|| {
            CheckError::new(
                CheckErrorKind::NoCompatibleRelease,
                "GitHub has no compatible nanoctl release",
            )
        })
}

fn parse_installed_version(input: &str) -> Result<Version, CheckError> {
    Version::parse(input).map_err(|error| {
        CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("installed nanoctl version is invalid: {error}"),
        )
    })
}

fn parse_release_tag(input: &str) -> Result<(String, Version), CheckError> {
    let version_text = input
        .trim()
        .strip_prefix('v')
        .unwrap_or_else(|| input.trim());
    if version_text.contains('+') {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("release version '{input}' cannot contain build metadata"),
        ));
    }
    let version = Version::parse(version_text).map_err(|error| {
        CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("release version '{input}' is not a valid semantic version: {error}"),
        )
    })?;
    if version.to_string() != version_text {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("release version '{input}' is not canonical"),
        ));
    }
    Ok((format!("v{version_text}"), version))
}

pub fn desktop_asset_names(os: &str, arch: &str) -> &'static [&'static str] {
    if os == "macos" && matches!(arch, "aarch64" | "arm64") {
        &[
            "nanoctl-desktop-macos-arm64.dmg",
            "nanoctl-desktop-macos-arm64.zip",
        ]
    } else if os == "windows" && matches!(arch, "x86_64" | "x64") {
        &["nanoctl-desktop-windows-x64.exe"]
    } else {
        &[]
    }
}

fn select_desktop_asset<'a>(
    assets: &'a [GitHubAsset],
    os: &str,
    arch: &str,
) -> Result<(&'a GitHubAsset, &'a GitHubAsset), CheckError> {
    let names = desktop_asset_names(os, arch);
    if names.is_empty() {
        return Err(CheckError::new(
            CheckErrorKind::MissingAsset,
            format!("nanoctl desktop updates are not available for {os}/{arch}"),
        ));
    }
    let mut found_without_checksum = false;
    for name in names {
        let Some(asset) = assets.iter().find(|asset| asset.name == *name) else {
            continue;
        };
        let checksum_name = format!("{name}.sha256");
        if let Some(checksum) = assets.iter().find(|item| item.name == checksum_name) {
            return Ok((asset, checksum));
        }
        found_without_checksum = true;
    }
    if found_without_checksum {
        Err(CheckError::new(
            CheckErrorKind::InvalidChecksum,
            "the matching desktop release asset has no SHA-256 sidecar",
        ))
    } else {
        Err(CheckError::new(
            CheckErrorKind::MissingAsset,
            format!("release has no desktop asset for {os}/{arch}"),
        ))
    }
}

fn validate_repository(repository: &str) -> Result<(), CheckError> {
    let mut parts = repository.split('/');
    let valid = matches!(parts.next(), Some(owner) if valid_repository_part(owner))
        && matches!(parts.next(), Some(name) if valid_repository_part(name))
        && parts.next().is_none();
    if !valid {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            "update repository must use the form owner/name",
        ));
    }
    Ok(())
}

fn valid_repository_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn release_page_url(repository: &str, tag: &str) -> String {
    format!("https://github.com/{repository}/releases/tag/{tag}")
}

fn expected_asset_url(repository: &str, tag: &str, asset_name: &str) -> String {
    expected_asset_url_with_base(GITHUB_DOWNLOAD_BASE, repository, tag, asset_name)
}

fn expected_asset_url_with_base(
    download_base: &str,
    repository: &str,
    tag: &str,
    asset_name: &str,
) -> String {
    format!("{download_base}/{repository}/releases/download/{tag}/{asset_name}")
}

#[cfg(test)]
fn validate_asset_url(
    repository: &str,
    tag: &str,
    asset: &GitHubAsset,
) -> Result<String, CheckError> {
    validate_asset_url_with_base(GITHUB_DOWNLOAD_BASE, repository, tag, asset)
}

fn validate_asset_url_with_base(
    download_base: &str,
    repository: &str,
    tag: &str,
    asset: &GitHubAsset,
) -> Result<String, CheckError> {
    let expected = expected_asset_url_with_base(download_base, repository, tag, &asset.name);
    if asset.browser_download_url != expected {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!(
                "release asset '{}' has an unexpected download URL",
                asset.name
            ),
        ));
    }
    let parsed = url::Url::parse(&asset.browser_download_url).map_err(|error| {
        CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("release asset URL is invalid: {error}"),
        )
    })?;
    let expected_base = url::Url::parse(download_base).map_err(|error| {
        CheckError::new(
            CheckErrorKind::MalformedResponse,
            format!("release download base is invalid: {error}"),
        )
    })?;
    if parsed.scheme() != expected_base.scheme()
        || parsed.host_str() != expected_base.host_str()
        || parsed.port_or_known_default() != expected_base.port_or_known_default()
        || parsed.username() != ""
        || parsed.password().is_some()
    {
        return Err(CheckError::new(
            CheckErrorKind::MalformedResponse,
            "release asset URL must be credential-free and use the verified GitHub download origin",
        ));
    }
    Ok(asset.browser_download_url.clone())
}

pub fn parse_sha256_sidecar(text: &str, expected_file_name: &str) -> Result<String, CheckError> {
    let lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    if lines.len() != 1 {
        return Err(CheckError::new(
            CheckErrorKind::InvalidChecksum,
            "SHA-256 sidecar must contain exactly one checksum line",
        ));
    }
    let fields = lines[0].split_whitespace().collect::<Vec<_>>();
    if fields.len() != 2 {
        return Err(CheckError::new(
            CheckErrorKind::InvalidChecksum,
            "SHA-256 sidecar must contain a digest and file name",
        ));
    }
    let digest = fields[0].to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CheckError::new(
            CheckErrorKind::InvalidChecksum,
            "SHA-256 digest is invalid",
        ));
    }
    let file_name = fields[1].strip_prefix('*').unwrap_or(fields[1]);
    if file_name != expected_file_name || file_name.contains('/') || file_name.contains('\\') {
        return Err(CheckError::new(
            CheckErrorKind::InvalidChecksum,
            "SHA-256 sidecar does not match the selected desktop asset",
        ));
    }
    Ok(digest)
}

#[allow(dead_code)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[allow(dead_code)]
pub fn checksum_matches(bytes: &[u8], expected_sha256: &str) -> bool {
    expected_sha256.len() == 64
        && expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        && sha256_hex(bytes).eq_ignore_ascii_case(expected_sha256)
}

pub fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes >= 10 * 1024 * 1024 {
        format!("{:.0} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn format_last_checked(last_checked_unix: Option<u64>, now_unix: u64) -> String {
    let Some(last_checked) = last_checked_unix else {
        return "never".to_string();
    };
    let elapsed = now_unix.saturating_sub(last_checked);
    if elapsed < 60 {
        "just now".to_string()
    } else if elapsed < 60 * 60 {
        let minutes = (elapsed / 60).max(1);
        format!("{minutes} min ago")
    } else if elapsed < 24 * 60 * 60 {
        format!("{} hr ago", elapsed / 3600)
    } else {
        format!("{} days ago", elapsed / (24 * 3600))
    }
}

fn automatic_check_due(preferences: &UpdatePreferences, now_unix: u64) -> bool {
    preferences.last_checked_unix.is_none_or(|last_checked| {
        now_unix.saturating_sub(last_checked) >= CHECK_INTERVAL.as_secs()
    })
}

fn duration_until_next_check(last_checked_unix: Option<u64>, now_unix: u64) -> Duration {
    let Some(last_checked) = last_checked_unix else {
        return Duration::ZERO;
    };
    let elapsed = now_unix.saturating_sub(last_checked);
    Duration::from_secs(CHECK_INTERVAL.as_secs().saturating_sub(elapsed))
}

fn valid_cached_update(update: &UpdateInfo, repository: &str, current_version: &str) -> bool {
    valid_cached_update_for_platform(
        update,
        repository,
        current_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn valid_cached_update_for_platform(
    update: &UpdateInfo,
    repository: &str,
    current_version: &str,
    os: &str,
    arch: &str,
) -> bool {
    let Ok(current) = parse_installed_version(current_version) else {
        return false;
    };
    let Ok((tag, version)) = parse_release_tag(&update.tag) else {
        return false;
    };
    version > current
        && (!current.pre.is_empty() || version.pre.is_empty())
        && update.version == version.to_string()
        && update.tag == tag
        && update.release_url == release_page_url(repository, &tag)
        && desktop_asset_names(os, arch).contains(&update.asset.name.as_str())
        && update.asset.url == expected_asset_url(repository, &tag, &update.asset.name)
        && update.asset.checksum_url
            == expected_asset_url(repository, &tag, &format!("{}.sha256", update.asset.name))
        && update.asset.sha256.len() == 64
        && update
            .asset
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
}

fn sanitize_preferences(
    preferences: &mut UpdatePreferences,
    repository: &str,
    current_version: &str,
) {
    if preferences
        .skipped_version
        .as_deref()
        .is_some_and(|version| Version::parse(version).is_err())
    {
        preferences.skipped_version = None;
    }
    if preferences
        .dismissed_version
        .as_deref()
        .is_some_and(|version| Version::parse(version).is_err())
    {
        preferences.dismissed_version = None;
        preferences.dismissed_at_unix = None;
    }
    if preferences
        .latest_version
        .as_deref()
        .is_some_and(|version| Version::parse(version).is_err())
    {
        preferences.latest_version = None;
    }
    if preferences
        .update
        .as_ref()
        .is_some_and(|update| !valid_cached_update(update, repository, current_version))
    {
        preferences.update = None;
    }
}

fn snapshot_from_preferences(preferences: &UpdatePreferences, checking: bool) -> UpdateSnapshot {
    UpdateSnapshot {
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        checking,
        last_checked_unix: preferences.last_checked_unix,
        latest_version: preferences.latest_version.clone(),
        update: preferences.update.clone(),
        error_kind: None,
        error: None,
        skipped_version: preferences.skipped_version.clone(),
        dismissed_version: preferences.dismissed_version.clone(),
        dismissed_at_unix: preferences.dismissed_at_unix,
    }
}

fn emit_snapshot(
    snapshots: &async_channel::Sender<UpdateSnapshot>,
    mut snapshot: UpdateSnapshot,
    error: Option<&CheckError>,
) {
    if let Some(error) = error {
        snapshot.error_kind = Some(error.kind);
        snapshot.error = Some(error.user_message().to_string());
    }
    let _ = snapshots.try_send(snapshot);
}

fn finish_worker_check(
    result: Result<ReleaseCheckOutcome, CheckError>,
    store: &UpdateStore,
    preferences: &mut UpdatePreferences,
    snapshots: &async_channel::Sender<UpdateSnapshot>,
) {
    preferences.last_checked_unix = Some(unix_now());
    let mut error = None;
    match result {
        Ok(ReleaseCheckOutcome::UpToDate { latest }) => {
            preferences.latest_version = Some(latest);
            preferences.update = None;
        }
        Ok(ReleaseCheckOutcome::Available(update)) => {
            preferences.latest_version = Some(update.version.clone());
            preferences.update = Some(update);
        }
        Err(check_error) => {
            error = Some(check_error);
        }
    }
    // Apply the result to the current preferences so choices made during the
    // request remain saved and continue to suppress the returned update.
    let _ = store.save(preferences);
    emit_snapshot(
        snapshots,
        snapshot_from_preferences(preferences, false),
        error.as_ref(),
    );
}

pub async fn run(
    commands: async_channel::Receiver<UpdateCommand>,
    snapshots: async_channel::Sender<UpdateSnapshot>,
) {
    run_with_store(
        commands,
        snapshots,
        UpdateStore::for_app(),
        DEFAULT_REPOSITORY.to_string(),
    )
    .await
}

async fn run_with_store(
    commands: async_channel::Receiver<UpdateCommand>,
    snapshots: async_channel::Sender<UpdateSnapshot>,
    store: UpdateStore,
    repository: String,
) {
    let client = match update_client() {
        Ok(client) => client,
        Err(error) => {
            let preferences = UpdatePreferences::default();
            emit_snapshot(
                &snapshots,
                snapshot_from_preferences(&preferences, false),
                Some(&error),
            );
            return;
        }
    };
    run_worker(commands, snapshots, store, &repository, || {
        check_for_update(&client, &repository, env!("CARGO_PKG_VERSION"))
    })
    .await;
}

async fn run_worker<Check, CheckFuture>(
    commands: async_channel::Receiver<UpdateCommand>,
    snapshots: async_channel::Sender<UpdateSnapshot>,
    store: UpdateStore,
    repository: &str,
    mut check_for_update: Check,
) where
    Check: FnMut() -> CheckFuture,
    CheckFuture: std::future::Future<Output = Result<ReleaseCheckOutcome, CheckError>>,
{
    let mut preferences = store.load();
    sanitize_preferences(&mut preferences, repository, env!("CARGO_PKG_VERSION"));
    emit_snapshot(
        &snapshots,
        snapshot_from_preferences(&preferences, false),
        None,
    );

    let mut check = None;
    loop {
        let wait = duration_until_next_check(preferences.last_checked_unix, unix_now());
        let start_check = tokio::select! {
            command = commands.recv() => {
                let Ok(command) = command else {
                    break;
                };
                match command {
                    UpdateCommand::CheckNow => check.is_none(),
                    UpdateCommand::SkipVersion(version) => {
                        if Version::parse(&version).is_ok() {
                            preferences.skipped_version = Some(version);
                            let _ = store.save(&preferences);
                            emit_snapshot(
                                &snapshots,
                                snapshot_from_preferences(&preferences, check.is_some()),
                                None,
                            );
                        }
                        false
                    }
                    UpdateCommand::DismissVersion(version) => {
                        if Version::parse(&version).is_ok() {
                            preferences.dismissed_version = Some(version);
                            preferences.dismissed_at_unix = Some(unix_now());
                            let _ = store.save(&preferences);
                            emit_snapshot(
                                &snapshots,
                                snapshot_from_preferences(&preferences, check.is_some()),
                                None,
                            );
                        }
                        false
                    }
                }
            }
            result = async { check.as_mut().unwrap().await }, if check.is_some() => {
                check = None;
                finish_worker_check(result, &store, &mut preferences, &snapshots);
                false
            }
            _ = tokio::time::sleep(wait), if check.is_none() => {
                automatic_check_due(&preferences, unix_now())
            }
        };
        if start_check {
            check = Some(Box::pin(check_for_update()));
            emit_snapshot(
                &snapshots,
                snapshot_from_preferences(&preferences, true),
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn release(tag: &str, prerelease: bool) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_string(),
            prerelease,
            assets: vec![],
        }
    }

    fn asset(name: &str, tag: &str) -> GitHubAsset {
        GitHubAsset {
            name: name.to_string(),
            browser_download_url: expected_asset_url(DEFAULT_REPOSITORY, tag, name),
            size: Some(1024),
        }
    }

    fn cached_update(version: &str) -> UpdateInfo {
        let tag = format!("v{version}");
        let name = "nanoctl-desktop-macos-arm64.zip";
        UpdateInfo {
            version: version.into(),
            release_url: release_page_url(DEFAULT_REPOSITORY, &tag),
            asset: UpdateAsset {
                name: name.into(),
                url: expected_asset_url(DEFAULT_REPOSITORY, &tag, name),
                checksum_url: expected_asset_url(
                    DEFAULT_REPOSITORY,
                    &tag,
                    &format!("{name}.sha256"),
                ),
                sha256: "a".repeat(64),
                size: Some(1024),
            },
            tag,
        }
    }

    #[test]
    fn stable_installation_rejects_cached_prerelease_update() {
        let update = cached_update("3.0.0-alpha.44");
        assert!(valid_cached_update_for_platform(
            &update,
            DEFAULT_REPOSITORY,
            "3.0.0-alpha.43",
            "macos",
            "aarch64",
        ));
        assert!(!valid_cached_update_for_platform(
            &update,
            DEFAULT_REPOSITORY,
            "2.9.0",
            "macos",
            "aarch64",
        ));
        assert!(valid_cached_update_for_platform(
            &cached_update("2.9.1"),
            DEFAULT_REPOSITORY,
            "2.9.0",
            "macos",
            "aarch64",
        ));
    }

    #[test]
    fn prerelease_versions_order_numerically_and_before_stable() {
        let current = Version::parse("3.0.0-alpha.43").unwrap();
        let releases = vec![
            release("v3.0.0-alpha.9", true),
            release("v3.0.0", false),
            release("v3.0.0-alpha.44", true),
            release("v3.0.0-alpha.10", true),
        ];
        let (_, selected) = select_release(&releases, &current).unwrap();
        assert_eq!(selected, Version::parse("3.0.0").unwrap());
        assert!(
            Version::parse("3.0.0-alpha.43").unwrap() < Version::parse("3.0.0-alpha.44").unwrap()
        );
        assert!(Version::parse("3.0.0-alpha.44").unwrap() < Version::parse("3.0.0").unwrap());
    }

    #[test]
    fn prerelease_channel_includes_prereleases_and_stable_releases() {
        let current = Version::parse("3.0.0-alpha.43").unwrap();
        let releases = vec![release("v3.0.0-alpha.44", true), release("v2.9.0", false)];
        let (tag, selected) = select_release(&releases, &current).unwrap();
        assert_eq!(tag.tag_name, "v3.0.0-alpha.44");
        assert_eq!(selected.to_string(), "3.0.0-alpha.44");
    }

    #[test]
    fn stable_channel_excludes_prerelease_versions_and_prerelease_flags() {
        let current = Version::parse("2.9.0").unwrap();
        let releases = vec![
            release("v3.0.0-alpha.44", true),
            release("v3.0.0", true),
            release("v2.9.1", false),
        ];
        let (_, selected) = select_release(&releases, &current).unwrap();
        assert_eq!(selected.to_string(), "2.9.1");
    }

    #[test]
    fn release_tags_must_be_canonical_semver_without_build_metadata() {
        assert_eq!(
            parse_release_tag("v3.0.0-alpha.44").unwrap().0,
            "v3.0.0-alpha.44"
        );
        assert!(parse_release_tag("v3.0.0-alpha.44+build").is_err());
        assert!(parse_release_tag("v03.0.0").is_err());
        assert!(parse_release_tag("not-a-version").is_err());
    }

    #[test]
    fn asset_names_match_supported_desktop_targets_exactly() {
        assert_eq!(
            desktop_asset_names("macos", "aarch64"),
            &[
                "nanoctl-desktop-macos-arm64.dmg",
                "nanoctl-desktop-macos-arm64.zip"
            ]
        );
        assert_eq!(
            desktop_asset_names("windows", "x86_64"),
            &["nanoctl-desktop-windows-x64.exe"]
        );
        assert!(desktop_asset_names("linux", "x86_64").is_empty());
    }

    #[test]
    fn selects_verified_macos_and_windows_assets_with_checksum_sidecars() {
        let tag = "v3.0.0-alpha.44";
        let mac_zip = asset("nanoctl-desktop-macos-arm64.zip", tag);
        let mac_sum = asset("nanoctl-desktop-macos-arm64.zip.sha256", tag);
        let mac_assets = [mac_zip.clone(), mac_sum.clone()];
        let (selected, checksum) = select_desktop_asset(&mac_assets, "macos", "arm64").unwrap();
        assert_eq!(selected.name, mac_zip.name);
        assert_eq!(checksum.name, mac_sum.name);

        let win = asset("nanoctl-desktop-windows-x64.exe", tag);
        let win_sum = asset("nanoctl-desktop-windows-x64.exe.sha256", tag);
        let win_assets = [win.clone(), win_sum.clone()];
        let (selected, checksum) = select_desktop_asset(&win_assets, "windows", "x64").unwrap();
        assert_eq!(selected.name, win.name);
        assert_eq!(checksum.name, win_sum.name);
    }

    #[test]
    fn prefers_dmg_but_falls_back_to_zip_when_dmg_is_absent() {
        let tag = "v3.0.0-alpha.44";
        let dmg = asset("nanoctl-desktop-macos-arm64.dmg", tag);
        let dmg_sum = asset("nanoctl-desktop-macos-arm64.dmg.sha256", tag);
        let zip = asset("nanoctl-desktop-macos-arm64.zip", tag);
        let zip_sum = asset("nanoctl-desktop-macos-arm64.zip.sha256", tag);
        let all_assets = [zip.clone(), zip_sum.clone(), dmg.clone(), dmg_sum.clone()];
        let (selected, _) = select_desktop_asset(&all_assets, "macos", "aarch64").unwrap();
        assert_eq!(selected.name, dmg.name);
        let zip_assets = [zip.clone(), zip_sum.clone()];
        let (selected, _) = select_desktop_asset(&zip_assets, "macos", "aarch64").unwrap();
        assert_eq!(selected.name, zip.name);
    }

    #[test]
    fn checksum_sidecar_validation_is_strict() {
        let name = "nanoctl-desktop-windows-x64.exe";
        let digest = "a".repeat(64);
        assert_eq!(
            parse_sha256_sidecar(&format!("{digest}  {name}\n"), name).unwrap(),
            digest
        );
        assert!(
            parse_sha256_sidecar(&format!("{} *{name}\n", digest.to_uppercase()), name).is_ok()
        );
        assert!(parse_sha256_sidecar("not-a-digest  file", name).is_err());
        assert!(parse_sha256_sidecar(&format!("{digest}  other.exe"), name).is_err());
        assert!(parse_sha256_sidecar(&format!("{digest}  ../{name}"), name).is_err());
        assert!(
            parse_sha256_sidecar(&format!("{digest}  {name}\n{digest}  {name}"), name).is_err()
        );
    }

    #[test]
    fn checksum_helpers_compute_and_compare_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(checksum_matches(
            b"abc",
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        ));
        assert!(!checksum_matches(b"abc", &"0".repeat(64)));
        assert!(!checksum_matches(b"abc", "not-a-sha256"));
    }

    #[test]
    fn byte_formatting_is_compact() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(4096), "4 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(format_bytes(20 * 1024 * 1024), "20 MB");
    }

    #[test]
    fn preferences_round_trip_and_malformed_json_is_resilient() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desktop-updater.json");
        let store = UpdateStore::new(path.clone());
        fs::write(&path, "{ malformed json").unwrap();
        assert_eq!(store.load(), UpdatePreferences::default());

        let preferences = UpdatePreferences {
            skipped_version: Some("3.0.0-alpha.44".to_string()),
            dismissed_version: Some("3.0.0-alpha.44".to_string()),
            dismissed_at_unix: Some(42),
            last_checked_unix: Some(43),
            latest_version: Some("3.0.0-alpha.44".to_string()),
            update: None,
        };
        store.save(&preferences).unwrap();
        assert_eq!(store.load(), preferences);
        assert_eq!(store.path(), path.as_path());
    }

    #[test]
    fn skip_and_dismiss_visibility_are_version_scoped() {
        let update = UpdateInfo {
            version: "3.0.0-alpha.44".into(),
            tag: "v3.0.0-alpha.44".into(),
            release_url: release_page_url(DEFAULT_REPOSITORY, "v3.0.0-alpha.44"),
            asset: UpdateAsset {
                name: "nanoctl-desktop-macos-arm64.zip".into(),
                url: expected_asset_url(
                    DEFAULT_REPOSITORY,
                    "v3.0.0-alpha.44",
                    "nanoctl-desktop-macos-arm64.zip",
                ),
                checksum_url: expected_asset_url(
                    DEFAULT_REPOSITORY,
                    "v3.0.0-alpha.44",
                    "nanoctl-desktop-macos-arm64.zip.sha256",
                ),
                sha256: "a".repeat(64),
                size: Some(1024),
            },
        };
        let mut snapshot = UpdateSnapshot {
            current_version: "3.0.0-alpha.43".into(),
            checking: false,
            last_checked_unix: Some(100),
            latest_version: Some(update.version.clone()),
            update: Some(update.clone()),
            error_kind: None,
            error: None,
            skipped_version: None,
            dismissed_version: None,
            dismissed_at_unix: None,
        };
        assert_eq!(snapshot.visible_update_at(200), Some(&update));
        snapshot.dismissed_version = Some(update.version.clone());
        snapshot.dismissed_at_unix = Some(199);
        assert!(snapshot.visible_update_at(200).is_none());
        assert_eq!(
            snapshot.visible_update_at(199 + DISMISSAL_SUPPRESSION.as_secs()),
            Some(&update)
        );
        snapshot.skipped_version = Some(update.version.clone());
        assert!(snapshot.visible_update_at(u64::MAX - 1).is_none());
        assert!(snapshot.update_is_skipped());
    }

    #[test]
    fn automatic_checks_are_throttled_to_the_background_interval() {
        let mut preferences = UpdatePreferences::default();
        assert!(automatic_check_due(&preferences, 1000));
        preferences.last_checked_unix = Some(1000);
        assert!(!automatic_check_due(
            &preferences,
            1000 + CHECK_INTERVAL.as_secs() - 1
        ));
        assert!(automatic_check_due(
            &preferences,
            1000 + CHECK_INTERVAL.as_secs()
        ));
        assert_eq!(
            duration_until_next_check(Some(1000), 1100),
            CHECK_INTERVAL - Duration::from_secs(100)
        );
    }

    #[test]
    fn relative_last_checked_formatting_is_stable() {
        assert_eq!(format_last_checked(None, 100), "never");
        assert_eq!(format_last_checked(Some(100), 100), "just now");
        assert_eq!(format_last_checked(Some(100), 400), "5 min ago");
        assert_eq!(format_last_checked(Some(100), 7300), "2 hr ago");
        assert_eq!(format_last_checked(Some(100), 172900), "2 days ago");
        assert_eq!(format_last_checked(Some(400), 100), "just now");
    }

    #[test]
    fn rate_limit_detection_requires_github_rate_limit_evidence() {
        assert!(is_rate_limited(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            None
        ));
        assert!(is_rate_limited(reqwest::StatusCode::FORBIDDEN, Some(0)));
        assert!(!is_rate_limited(reqwest::StatusCode::FORBIDDEN, Some(12)));
        assert!(!is_rate_limited(reqwest::StatusCode::NOT_FOUND, None));
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap()
    }

    fn serve_once(status: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = status.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0; 2048];
                let _ = stream.read(&mut request);
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn serve_release_pages(pages: Vec<String>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (index, body) in pages.into_iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = String::new();
                BufReader::new(&stream).read_line(&mut request).unwrap();
                assert!(request.starts_with(&format!(
                    "GET /repos/{DEFAULT_REPOSITORY}/releases?per_page={RELEASES_PER_PAGE}&page={} ",
                    index + 1,
                )));
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len(),
                )
                .unwrap();
            }
        });
        (base, server)
    }

    fn prerelease_page(count: usize) -> String {
        serde_json::Value::Array(
            (0..count)
                .map(|index| {
                    serde_json::json!({
                        "tag_name": format!("v3.0.0-alpha.{index}"),
                        "prerelease": true,
                    })
                })
                .collect(),
        )
        .to_string()
    }

    #[tokio::test]
    async fn stable_release_is_found_beyond_first_page() {
        let (base, server) = serve_release_pages(vec![
            prerelease_page(RELEASES_PER_PAGE),
            r#"[{"tag_name":"v2.9.1","prerelease":false}]"#.into(),
        ]);
        let (release, version) = fetch_release(
            &test_client(),
            DEFAULT_REPOSITORY,
            &Version::parse("2.9.0").unwrap(),
            &base,
        )
        .await
        .unwrap();
        assert_eq!(release.tag_name, "v2.9.1");
        assert_eq!(version.to_string(), "2.9.1");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn release_pagination_stops_at_short_page_and_page_limit() {
        for pages in [
            vec![prerelease_page(1)],
            vec![prerelease_page(RELEASES_PER_PAGE); MAX_RELEASE_PAGES],
        ] {
            let (base, server) = serve_release_pages(pages);
            let error = fetch_release(
                &test_client(),
                DEFAULT_REPOSITORY,
                &Version::parse("2.9.0").unwrap(),
                &base,
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind, CheckErrorKind::NoCompatibleRelease);
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn worker_persists_skip_and_dismiss_during_stalled_check() {
        let directory = tempfile::tempdir().unwrap();
        let store = UpdateStore::new(directory.path().join("updater.json"));
        let (commands, command_rx) = async_channel::unbounded();
        let (snapshots, snapshot_rx) = async_channel::unbounded();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert!(request.starts_with("GET /repos/"));
            started_tx.send(()).unwrap();
            // No HTTP response is sent until both choices have been saved.
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let body = r#"[{"tag_name":"v3.0.0-alpha.44","prerelease":true}]"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            )
            .unwrap();
        });
        let worker_store = store.clone();
        let worker = tokio::spawn(async move {
            let client = test_client();
            run_worker(
                command_rx,
                snapshots,
                worker_store,
                DEFAULT_REPOSITORY,
                || {
                    let client = &client;
                    let base = &base;
                    async move {
                        let (_, version) = fetch_release(
                            client,
                            DEFAULT_REPOSITORY,
                            &Version::parse("3.0.0-alpha.43").unwrap(),
                            base,
                        )
                        .await?;
                        Ok(ReleaseCheckOutcome::Available(cached_update(
                            &version.to_string(),
                        )))
                    }
                },
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot_rx.recv().await.unwrap().checking);
        assert!(snapshot_rx.recv().await.unwrap().checking);
        // A second check must not replace the request that is still in flight.
        commands.send(UpdateCommand::CheckNow).await.unwrap();
        for command in [
            UpdateCommand::SkipVersion("3.0.0-alpha.44".into()),
            UpdateCommand::DismissVersion("3.0.0-alpha.44".into()),
        ] {
            commands.send(command).await.unwrap();
            let snapshot = tokio::time::timeout(Duration::from_secs(1), snapshot_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(snapshot.checking);
            assert_eq!(snapshot.skipped_version.as_deref(), Some("3.0.0-alpha.44"));
        }
        let saved = store.load();
        assert_eq!(saved.skipped_version.as_deref(), Some("3.0.0-alpha.44"));
        assert_eq!(saved.dismissed_version.as_deref(), Some("3.0.0-alpha.44"));
        assert!(saved.dismissed_at_unix.is_some());
        release_tx.send(()).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(1), snapshot_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!completed.checking);
        assert_eq!(completed.update.as_ref().unwrap().version, "3.0.0-alpha.44");
        assert_eq!(completed.skipped_version, saved.skipped_version);
        assert_eq!(completed.dismissed_version, saved.dismissed_version);
        assert_eq!(completed.dismissed_at_unix, saved.dismissed_at_unix);
        assert!(completed.visible_update_at(unix_now()).is_none());
        let persisted = store.load();
        assert_eq!(persisted.skipped_version, saved.skipped_version);
        assert_eq!(persisted.dismissed_version, saved.dismissed_version);
        assert_eq!(persisted.dismissed_at_unix, saved.dismissed_at_unix);
        drop(commands);
        worker.await.unwrap();
        server.join().unwrap();
    }

    fn serve_update_api() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let download_base = format!("http://127.0.0.1:{port}");
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut request = [0; 4096];
                let Ok(count) = stream.read(&mut request) else {
                    return;
                };
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default();
                let (status, body) = if path.ends_with(".sha256") {
                    let file_name = path.rsplit('/').next().unwrap_or_default();
                    let artifact = file_name.strip_suffix(".sha256").unwrap_or(file_name);
                    ("200 OK", format!("{}  {artifact}\n", "a".repeat(64)))
                } else {
                    let tag = "v3.0.0-alpha.44";
                    let asset_json = |name: &str| {
                        serde_json::json!({
                            "name": name,
                            "browser_download_url": expected_asset_url_with_base(&download_base, DEFAULT_REPOSITORY, tag, name),
                            "size": 12 * 1024 * 1024,
                        })
                    };
                    let assets = [
                        "nanoctl-desktop-macos-arm64.dmg",
                        "nanoctl-desktop-macos-arm64.dmg.sha256",
                        "nanoctl-desktop-macos-arm64.zip",
                        "nanoctl-desktop-macos-arm64.zip.sha256",
                        "nanoctl-desktop-windows-x64.exe",
                        "nanoctl-desktop-windows-x64.exe.sha256",
                    ]
                    .into_iter()
                    .map(asset_json)
                    .collect::<Vec<_>>();
                    (
                        "200 OK",
                        serde_json::json!([{
                            "tag_name": tag,
                            "prerelease": true,
                            "assets": assets,
                        }])
                        .to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn checker_selects_update_asset_and_valid_checksum_end_to_end() {
        let base = serve_update_api();
        let outcome = check_for_update_with_bases(
            &test_client(),
            DEFAULT_REPOSITORY,
            "3.0.0-alpha.43",
            &base,
            &base,
        )
        .await
        .unwrap();
        let ReleaseCheckOutcome::Available(update) = outcome else {
            panic!("expected an available update");
        };
        assert_eq!(update.version, "3.0.0-alpha.44");
        assert_eq!(update.tag, "v3.0.0-alpha.44");
        assert!(update.asset.url.starts_with(&format!(
            "{base}/extoci/nanoctl/releases/download/v3.0.0-alpha.44/nanoctl-desktop-"
        )));
        assert!(update.asset.checksum_url.ends_with(".sha256"));
        assert_eq!(update.asset.sha256, "a".repeat(64));
        assert_eq!(update.asset.size, Some(12 * 1024 * 1024));
    }

    #[test]
    fn release_asset_urls_must_match_the_verified_github_download_shape() {
        let tag = "v3.0.0-alpha.44";
        let mut asset = asset("nanoctl-desktop-macos-arm64.zip", tag);
        assert!(validate_asset_url(DEFAULT_REPOSITORY, tag, &asset).is_ok());
        asset.browser_download_url = "https://evil.example/releases/download/file.zip".into();
        assert!(validate_asset_url(DEFAULT_REPOSITORY, tag, &asset).is_err());
        asset.browser_download_url =
            "https://user@github.com/extoci/nanoctl/releases/download/v3.0.0-alpha.44/nanoctl-desktop-macos-arm64.zip".into();
        assert!(validate_asset_url(DEFAULT_REPOSITORY, tag, &asset).is_err());
        asset.browser_download_url = expected_asset_url(
            DEFAULT_REPOSITORY,
            "v3.0.0-alpha.45",
            "nanoctl-desktop-macos-arm64.zip",
        );
        assert!(validate_asset_url(DEFAULT_REPOSITORY, tag, &asset).is_err());
    }

    #[test]
    fn missing_assets_and_checksums_are_distinct_failures() {
        let tag = "v3.0.0-alpha.44";
        let zip = asset("nanoctl-desktop-macos-arm64.zip", tag);
        let missing = select_desktop_asset(&[], "macos", "aarch64").unwrap_err();
        assert_eq!(missing.kind, CheckErrorKind::MissingAsset);
        let checksum = select_desktop_asset(&[zip], "macos", "aarch64").unwrap_err();
        assert_eq!(checksum.kind, CheckErrorKind::InvalidChecksum);
    }

    #[tokio::test]
    async fn malformed_release_json_is_classified_without_panicking() {
        let base = serve_once("200 OK", "not json");
        let error = check_for_update_with_api_base(
            &test_client(),
            DEFAULT_REPOSITORY,
            "3.0.0-alpha.43",
            &base,
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, CheckErrorKind::MalformedResponse);
    }

    #[tokio::test]
    async fn github_rate_limit_is_classified() {
        let base = serve_once("429 Too Many Requests", "{\"message\":\"rate limited\"}");
        let error = check_for_update_with_api_base(
            &test_client(),
            DEFAULT_REPOSITORY,
            "3.0.0-alpha.43",
            &base,
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, CheckErrorKind::RateLimited);
        assert_eq!(
            error.user_message(),
            "GitHub is rate-limiting update checks. Try again later."
        );
    }

    #[tokio::test]
    async fn connection_refused_is_classified_as_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let error = check_for_update_with_api_base(
            &test_client(),
            DEFAULT_REPOSITORY,
            "3.0.0-alpha.43",
            &format!("http://127.0.0.1:{port}"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, CheckErrorKind::Offline);
    }
}
