use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use semver::Version;

use crate::config::UpdateChannel;
use crate::update_progress::{self, Step};

pub const DEFAULT_REPOSITORY: &str = "extoci/nanoctl";

pub fn resolve_update_channel(
    configured: Option<UpdateChannel>,
    current: &Version,
) -> UpdateChannel {
    configured.unwrap_or_else(|| {
        if current.pre.is_empty() {
            UpdateChannel::Stable
        } else {
            UpdateChannel::Alpha
        }
    })
}

pub fn effective_update_channel_for_current(configured: Option<UpdateChannel>) -> UpdateChannel {
    match Version::parse(env!("CARGO_PKG_VERSION")) {
        Ok(current) => resolve_update_channel(configured, &current),
        Err(_) => configured.unwrap_or(UpdateChannel::Stable),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAvailability {
    UpToDate {
        current: String,
        latest: String,
    },
    Available {
        current: String,
        latest: String,
        tag: String,
    },
}

pub fn repository_from_env() -> String {
    std::env::var("NANOCTL_REPOSITORY")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_REPOSITORY.to_owned())
}

pub async fn check_for_update(
    client: &reqwest::Client,
    repository: &str,
    current_version: &str,
    requested_version: Option<&str>,
    channel_override: Option<UpdateChannel>,
) -> Result<UpdateAvailability> {
    validate_repository(repository)?;
    let current = Version::parse(current_version).context("current nanoctl version is invalid")?;
    let (tag, latest) = if let Some(requested) = requested_version {
        let selected = parse_release_tag(requested)?;
        ensure_release_exists(client, repository, &selected.0).await?;
        selected
    } else {
        let channel = resolve_update_channel(channel_override, &current);
        fetch_latest_release(client, repository, channel, &current).await?
    };

    // An install that was cut off can leave the window behind the host. Offer the release again.
    if requested_version.is_none()
        && (latest < current || (latest == current && crate::windows_install::app_is_current()))
    {
        return Ok(UpdateAvailability::UpToDate {
            current: current_version.to_owned(),
            latest: latest.to_string(),
        });
    }
    Ok(UpdateAvailability::Available {
        current: current_version.to_owned(),
        latest: latest.to_string(),
        tag,
    })
}

fn update_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(3))
        // A download may take long, but not without receiving anything.
        .read_timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("nanoctl/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("cannot initialize update client")
}

/// The version the app can offer to install, if any.
pub async fn newer_release(channel: Option<UpdateChannel>) -> Result<Option<String>> {
    let client = update_client()?;
    let current = env!("CARGO_PKG_VERSION");
    Ok(
        match check_for_update(&client, DEFAULT_REPOSITORY, current, None, channel).await? {
            UpdateAvailability::Available { latest, .. } => Some(latest),
            UpdateAvailability::UpToDate { .. } => None,
        },
    )
}

/// The user pressed Update. On Windows this returns once the installer runs by itself, because
/// it replaces this program too.
pub async fn update_from_app(channel: Option<UpdateChannel>) -> Result<()> {
    #[cfg(windows)]
    {
        let result = async {
            if !crate::windows_install::is_elevated() {
                return crate::windows_install::run_elevated(&["helper", "update"]);
            }
            // Asking again is a reason to retry a release that failed before.
            let _ = fs::remove_file(background_update_marker_path()?);
            run_background_update(channel).await
        }
        .await;
        if let Err(error) = &result {
            update_progress::fail(&format!("{error:#}"));
        }
        result
    }
    #[cfg(not(windows))]
    {
        let client = update_client()?;
        let current = env!("CARGO_PKG_VERSION");
        if let UpdateAvailability::Available { tag, .. } =
            check_for_update(&client, DEFAULT_REPOSITORY, current, None, channel).await?
        {
            let result = install_release(&client, DEFAULT_REPOSITORY, &tag, true).await;
            if let Err(error) = &result {
                update_progress::fail(&format!("{error:#}"));
            }
            return result;
        }
        update_progress::write(&Step::Done);
        Ok(())
    }
}

pub async fn run_background_update(configured_channel: Option<UpdateChannel>) -> Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    #[cfg(windows)]
    if windows_install_in_progress() {
        tracing::info!(
            "Skipping nanoctl background auto-update because another installer is running"
        );
        return Ok(());
    }
    // This runs with administrator rights. Do not let the user's environment
    // choose where the new program comes from.
    let repository = DEFAULT_REPOSITORY.to_owned();
    let client = update_client()?;
    let update = check_for_update(
        &client,
        &repository,
        env!("CARGO_PKG_VERSION"),
        None,
        configured_channel,
    )
    .await?;
    let UpdateAvailability::Available { latest, tag, .. } = update else {
        tracing::info!("nanoctl background auto-update found no newer release");
        update_progress::write(&Step::Done);
        return Ok(());
    };

    #[cfg(windows)]
    {
        if !crate::windows_install::is_elevated() {
            tracing::warn!(%tag, "nanoctl needs administrator rights to update. Run `nanoctl update` once");
            return Ok(());
        }
        let marker = background_update_marker_path()?;
        if background_update_recently_failed(&marker, &tag) {
            tracing::warn!(%tag, "Skipping repeated nanoctl background auto-update attempt; use `nanoctl update` to retry it manually");
            return Ok(());
        }
        let binary = download_windows_release_binary(&client, &repository, &tag).await?;
        tracing::info!(%latest, %tag, "Starting nanoctl background auto-update");
        let result = spawn_windows_background_installer(&binary, &tag);
        if result.is_err()
            && let Some(directory) = binary.parent()
        {
            let _ = fs::remove_dir_all(directory);
        }
        result
    }

    #[cfg(not(windows))]
    {
        let _ = (latest, tag);
        Ok(())
    }
}

#[cfg(windows)]
fn background_update_marker_path() -> Result<PathBuf> {
    Ok(crate::windows_install::data_root()?.join("background-update-attempt"))
}

#[cfg(windows)]
fn windows_install_in_progress() -> bool {
    let Ok(root) = crate::windows_install::install_root() else {
        return false;
    };
    let lock = root.join("install.lock");
    match fs::OpenOptions::new().read(true).write(true).open(lock) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

#[cfg(any(windows, test))]
fn background_update_recently_failed(marker: &Path, tag: &str) -> bool {
    let Ok(attempted) = fs::read_to_string(marker) else {
        return false;
    };
    if attempted.trim() != tag {
        return false;
    }
    let Ok(modified) = marker.metadata().and_then(|metadata| metadata.modified()) else {
        return true;
    };
    match modified.elapsed() {
        Ok(age) => age < std::time::Duration::from_secs(24 * 60 * 60),
        Err(_) => true,
    }
}

pub async fn run_update(
    check_only: bool,
    requested_version: Option<String>,
    alpha: bool,
    track: Option<UpdateChannel>,
    config_path: &Path,
) -> Result<()> {
    if let Some(new_track) = track {
        crate::service_manager::set_update_channel(config_path, new_track)?;
        println!("Update track set to {new_track}.");
    }
    let config = crate::config::AgentConfig::load_or_default(config_path)?;
    let channel_override = if alpha {
        Some(UpdateChannel::Alpha)
    } else {
        track.or(config.service.update_channel)
    };
    let effective_channel = effective_update_channel_for_current(channel_override);

    let repository = repository_from_env();
    let explicit_version = requested_version.is_some();
    let client = update_client()?;
    let update = check_for_update(
        &client,
        &repository,
        env!("CARGO_PKG_VERSION"),
        requested_version.as_deref(),
        channel_override,
    )
    .await?;

    match update {
        UpdateAvailability::UpToDate { current, latest } => {
            println!(
                "nanoctl is up to date ({current}; latest {effective_channel} release is {latest})."
            );
        }
        UpdateAvailability::Available {
            current,
            latest,
            tag,
        } => {
            if check_only {
                if explicit_version {
                    println!(
                        "nanoctl {latest} is selected (installed {current}). Run `nanoctl update --version {latest}` to install it."
                    );
                } else if alpha {
                    println!(
                        "nanoctl {latest} is available on the alpha track (installed {current}). Run `nanoctl update --alpha` to install it."
                    );
                } else {
                    println!(
                        "nanoctl {latest} is available on the {effective_channel} track (installed {current}). Run `nanoctl update` to install it."
                    );
                }
                return Ok(());
            }
            #[cfg(windows)]
            if !crate::windows_install::is_elevated() {
                crate::windows_install::relaunch_elevated(
                    &["update".as_ref(), "--version".as_ref(), tag.as_ref()],
                    false,
                )?;
                println!("Updating to nanoctl {latest} in the administrator window.");
                return Ok(());
            }
            install_release(&client, &repository, &tag, false).await?;
        }
    }
    Ok(())
}

/// `from_app` reports each step to the window instead of a terminal.
async fn install_release(
    client: &reqwest::Client,
    repository: &str,
    tag: &str,
    from_app: bool,
) -> Result<()> {
    println!(
        "Installing nanoctl {} with the verified release binary...",
        tag.trim_start_matches('v')
    );

    #[cfg(windows)]
    {
        let _ = from_app;
        let binary = download_windows_release_binary(client, repository, tag).await?;
        match spawn_windows_installer(&binary, tag) {
            Err(error) => {
                if let Some(directory) = binary.parent() {
                    let _ = fs::remove_dir_all(directory);
                }
                Err(error)
            }
            Ok(()) => Ok(()),
        }
    }

    #[cfg(not(windows))]
    {
        let _ = client;
        let installer = write_installer(tag)?;
        let installer_directory = installer.parent().map(Path::to_path_buf);
        let command = release_command(&installer, tag, repository);
        let result = run_installer(command, from_app).await;
        if let Some(directory) = installer_directory {
            let _ = fs::remove_dir_all(directory);
        }
        result
    }
}

async fn ensure_release_exists(
    client: &reqwest::Client,
    repository: &str,
    tag: &str,
) -> Result<()> {
    let url = format!("https://github.com/{repository}/releases/tag/{tag}");
    let response = client
        .head(url)
        .send()
        .await
        .with_context(|| format!("could not check whether nanoctl release {tag} exists"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("nanoctl release {tag} does not exist");
    }
    response
        .error_for_status()
        .context("GitHub rejected the nanoctl release check")?;
    Ok(())
}

async fn fetch_latest_release(
    client: &reqwest::Client,
    repository: &str,
    channel: UpdateChannel,
    current: &Version,
) -> Result<(String, Version)> {
    // The Atom feed includes bare tags while CI is still building the release.
    // Ask for published releases and check that this computer can install one.
    let url = format!("https://api.github.com/repos/{repository}/releases");
    let endpoint = match channel {
        UpdateChannel::Stable => format!("{url}/latest"),
        UpdateChannel::Alpha => format!("{url}?per_page=20"),
    };
    let response = client
        .get(endpoint)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .context("could not check for nanoctl updates")?
        .error_for_status()
        .context("GitHub rejected the nanoctl update check")?;
    let releases: Vec<PublishedRelease> = match channel {
        UpdateChannel::Stable => vec![response.json().await?],
        UpdateChannel::Alpha => response.json().await?,
    };
    #[cfg(windows)]
    let asset = windows_release_asset_name()?;
    #[cfg(target_os = "macos")]
    let asset = "nanoctl-macos-arm64.zip";
    #[cfg(not(any(windows, target_os = "macos")))]
    let asset = match std::env::consts::ARCH {
        "aarch64" => "nanoctl-linux-arm64",
        _ => "nanoctl-linux-x64",
    };
    select_published_release(releases, channel, asset, current)
}

#[derive(serde::Deserialize)]
struct PublishedRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

#[derive(serde::Deserialize)]
struct ReleaseAsset {
    name: String,
    state: String,
    size: u64,
}

fn select_published_release(
    releases: Vec<PublishedRelease>,
    channel: UpdateChannel,
    asset: &str,
    current: &Version,
) -> Result<(String, Version)> {
    let checksum = format!("{asset}.sha256");
    releases
        .into_iter()
        .filter_map(|release| {
            let (tag, version) = parse_release_tag(&release.tag_name).ok()?;
            if release.draft
                || (channel == UpdateChannel::Stable
                    && (release.prerelease || !version.pre.is_empty()))
            {
                return None;
            }
            // Older versions can establish that we are current, even if they
            // predate the unified packages.
            if version > *current {
                let uploaded = |name: &str| {
                    release
                        .assets
                        .iter()
                        .any(|a| a.name == name && a.state == "uploaded" && a.size > 0)
                };
                if !uploaded(asset) || !uploaded(&checksum) {
                    return None;
                }
                // The old Windows host has the same file name but no window.
                if asset == "nanoctl-windows-x64.exe"
                    && release
                        .assets
                        .iter()
                        .any(|a| a.name == "nanoctl-desktop-windows-x64.exe")
                {
                    return None;
                }
            }
            Some((tag, version))
        })
        .max_by(|(_, left), (_, right)| left.cmp(right))
        .context("GitHub has no compatible nanoctl release")
}

fn parse_release_tag(input: &str) -> Result<(String, Version)> {
    let version_text = input
        .trim()
        .strip_prefix('v')
        .unwrap_or_else(|| input.trim());
    if version_text.contains('+') {
        bail!("nanoctl release versions cannot contain build metadata");
    }
    let version = Version::parse(version_text)
        .with_context(|| format!("release version '{input}' is not a valid semantic version"))?;
    if version.to_string() != version_text {
        bail!("release version '{input}' is not a canonical nanoctl semantic version");
    }
    Ok((format!("v{version_text}"), version))
}

fn validate_repository(repository: &str) -> Result<()> {
    let mut parts = repository.split('/');
    let valid = matches!(parts.next(), Some(owner) if valid_repository_part(owner))
        && matches!(parts.next(), Some(name) if valid_repository_part(name))
        && parts.next().is_none();
    if !valid {
        bail!("update repository must use the form owner/name");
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

fn validate_tag(tag: &str) -> Result<()> {
    parse_release_tag(tag).map(|_| ())
}

struct TempDirectory {
    path: PathBuf,
    cleanup_on_drop: bool,
}

impl TempDirectory {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleanup_on_drop: true,
        }
    }

    fn keep(mut self) {
        self.cleanup_on_drop = false;
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(windows)]
fn windows_release_asset_name() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("nanoctl-windows-x64.exe"),
        "aarch64" => Ok("nanoctl-windows-arm64.exe"),
        arch => bail!("unsupported Windows architecture: {arch}"),
    }
}

#[cfg(any(windows, test))]
fn parse_sha256_checksum(contents: &str) -> Result<String> {
    let token = contents
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("the release checksum is empty"))?;
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("the release checksum is invalid");
    }
    Ok(token.to_ascii_lowercase())
}

#[cfg(any(windows, test))]
fn verify_sha256_bytes(bytes: &[u8], checksum_contents: &str) -> Result<()> {
    use sha2::Digest;

    let expected = parse_sha256_checksum(checksum_contents)?;
    let actual: String = sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if actual != expected {
        bail!("the release checksum did not match");
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn matches_release_version_output(output: &str, display_version: &str) -> bool {
    output.lines().any(|line| {
        let mut parts = line.split_whitespace();
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some("nanoctl"), Some(version), None) if version == display_version
        )
    })
}

#[cfg(windows)]
async fn download_windows_release_binary(
    client: &reqwest::Client,
    repository: &str,
    tag: &str,
) -> Result<PathBuf> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    validate_tag(tag)?;
    let display_version = tag.trim_start_matches('v');
    let asset = windows_release_asset_name()?;
    let base_url = format!("https://github.com/{repository}/releases/download/{tag}");

    update_progress::write(&Step::Downloading { percent: 0 });
    let mut response = client
        .get(format!("{base_url}/{asset}"))
        .send()
        .await
        .context("could not download the nanoctl release binary")?
        .error_for_status()
        .context("the selected release does not include this Windows binary")?;
    let total = response.content_length().unwrap_or(0);
    let mut binary_bytes = Vec::with_capacity(total as usize);
    let mut shown = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .context("the download stopped before it was complete")?
    {
        binary_bytes.extend_from_slice(&chunk);
        let percent = (binary_bytes.len() as u64 * 100)
            .checked_div(total)
            .map_or(0, |percent| percent.min(100) as u8);
        if percent > shown {
            shown = percent;
            update_progress::write(&Step::Downloading { percent });
        }
    }
    update_progress::write(&Step::Checking);
    let checksum_text = client
        .get(format!("{base_url}/{asset}.sha256"))
        .send()
        .await
        .context("could not download the nanoctl release checksum")?
        .error_for_status()
        .context("the selected release does not include a SHA-256 checksum")?
        .text()
        .await
        .context("could not read the nanoctl release checksum")?;
    verify_sha256_bytes(&binary_bytes, &checksum_text)?;

    // Nothing without administrator rights can swap the file between this check and the install.
    let directory = crate::windows_install::update_staging_root()?
        .join(uuid::Uuid::new_v4().simple().to_string());
    fs::create_dir_all(&directory)
        .with_context(|| format!("cannot create {}", directory.display()))?;
    let cleanup = TempDirectory::new(directory.clone());
    let path = directory.join("nanoctl.exe");
    fs::write(&path, &binary_bytes).with_context(|| format!("cannot write {}", path.display()))?;

    let output = std::process::Command::new(&path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("the downloaded nanoctl executable did not start")?;
    if !output.status.success() {
        bail!("the downloaded nanoctl executable did not start");
    }
    let version_output = String::from_utf8_lossy(&output.stdout);
    if !matches_release_version_output(&version_output, display_version) {
        bail!(
            "the downloaded nanoctl version '{}' does not match the requested release {display_version}",
            version_output.trim()
        );
    }

    cleanup.keep();
    Ok(path)
}

/// Installs a release on macOS and Linux. It travels inside the program, so a release needs no
/// script of its own.
#[cfg(unix)]
const INSTALLER: &str = include_str!("../../../install.sh");

#[cfg(unix)]
fn write_installer(tag: &str) -> Result<PathBuf> {
    validate_tag(tag)?;
    let directory =
        std::env::temp_dir().join(format!("nanoctl-update-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&directory)
        .with_context(|| format!("cannot create {}", directory.display()))?;
    let cleanup = TempDirectory::new(directory.clone());
    secure_directory(&directory)?;
    let path = directory.join("install.sh");
    fs::write(&path, INSTALLER).with_context(|| format!("cannot write {}", path.display()))?;
    secure_file(&path)?;
    cleanup.keep();
    Ok(path)
}

#[cfg(unix)]
fn release_command(script: &Path, tag: &str, repository: &str) -> tokio::process::Command {
    let mut command = installer_command(script);
    command
        .env("NANOCTL_VERSION", tag)
        .env("NANOCTL_REPOSITORY", repository);
    // Replace the app where the user put it, not where a new one would go.
    #[cfg(target_os = "macos")]
    if let Some(folder) =
        crate::macos_app::bundle().and_then(|app| app.parent().map(Path::to_owned))
    {
        command.env("NANOCTL_APP_DIR", folder);
    }
    command
}

/// The app was opened from its disk image or the downloads folder. Put it where updates can reach
/// it, in place of an older one.
#[cfg(target_os = "macos")]
pub async fn install_app() -> Result<PathBuf> {
    let app = crate::macos_app::bundle().context("this program is not part of the app")?;
    let tag = concat!("v", env!("CARGO_PKG_VERSION"));
    update_progress::clear();
    let installer = write_installer(tag)?;
    let mut command = installer_command(&installer);
    command
        .env("NANOCTL_VERSION", tag)
        .env("NANOCTL_BINARY", app);
    if let Some(old) = crate::service_manager::installed_app()
        && let Some(folder) = old.parent()
    {
        command.env("NANOCTL_APP_DIR", folder);
    }
    let result = run_installer(command, true).await;
    if let Some(directory) = installer.parent() {
        let _ = fs::remove_dir_all(directory);
    }
    if let Err(error) = &result {
        update_progress::fail(&format!("{error:#}"));
    }
    result?;
    crate::service_manager::installed_app().context("the installed app is missing")
}

#[cfg(unix)]
async fn run_installer(mut command: tokio::process::Command, from_app: bool) -> Result<()> {
    command
        .env("NANOCTL_UPDATE", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = if from_app {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start the nanoctl release installer")?;
        if let Some(output) = child.stderr.take() {
            follow_installer(output).await?;
        }
        child.wait().await?
    } else {
        command
            .status()
            .await
            .context("could not start the nanoctl release installer")?
    };
    if !status.success() {
        bail!("nanoctl release installer failed with {status}");
    }
    if !from_app {
        println!("nanoctl update completed.");
    }
    Ok(())
}

#[cfg(unix)]
async fn follow_installer(mut output: impl tokio::io::AsyncRead + Unpin) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let (mut buffer, mut line, mut last) = ([0; 1024], Vec::new(), None);
    loop {
        let read = output.read(&mut buffer).await?;
        for &byte in &buffer[..read] {
            // curl redraws its progress line with a carriage return.
            if !matches!(byte, b'\r' | b'\n') {
                line.push(byte);
                continue;
            }
            let step = installer_step(&String::from_utf8_lossy(&line));
            line.clear();
            if step.is_some() && step != last {
                if let Some(step) = &step {
                    update_progress::write(step);
                }
                last = step;
            }
        }
        if read == 0 {
            return Ok(());
        }
    }
}

/// Read one line that `install.sh` or its download wrote to stderr.
#[cfg(unix)]
fn installer_step(line: &str) -> Option<Step> {
    if let Some(message) = line.strip_prefix("nanoctl installer: ") {
        return match message {
            "checking" => Some(Step::Checking),
            "installing" => Some(Step::Installing),
            "starting" => Some(Step::Starting),
            // The reason came first. This only says what happened after it.
            _ if message.starts_with("roll") => None,
            error => Some(Step::Failed {
                error: error.into(),
            }),
        };
    }
    if let Some(error) = line.strip_prefix("curl: ") {
        return Some(Step::Failed {
            error: format!("The download failed: {error}"),
        });
    }
    // Total %, total size, received %, received size, ... as curl prints them.
    let fields: Vec<&str> = line.split_whitespace().collect();
    let percent = fields.first()?.parse().ok().filter(|p| *p <= 100)?;
    (fields.len() >= 11).then_some(Step::Downloading { percent })
}

#[cfg(unix)]
fn installer_command(script: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("sh");
    command.arg(script);
    command
}

#[cfg(windows)]
pub(crate) use crate::windows_install::windows_powershell;

#[cfg(any(windows, test))]
fn powershell_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(any(windows, test))]
fn powershell_literal(path: &Path) -> String {
    powershell_string_literal(&path.display().to_string())
}

#[cfg(any(windows, test))]
fn render_windows_update_wrapper(binary: &Path, wrapper: &Path, parent_pid: u32) -> String {
    let directory = binary.parent().unwrap_or_else(|| Path::new(""));
    format!(
        r#"$exitCode = 1
try {{
  for ($attempt = 0; $attempt -lt 1000; $attempt++) {{
    if (-not (Get-Process -Id {parent_pid} -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 100
  }}
  & {binary} install --yes
  if ($LASTEXITCODE -ne 0) {{ throw "nanoctl install failed with exit code $LASTEXITCODE" }}
  $exitCode = 0
}} catch {{
  Write-Error $_
}} finally {{
  Remove-Item -LiteralPath {binary} -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath {wrapper} -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath {directory} -Recurse -Force -ErrorAction SilentlyContinue
}}
exit $exitCode
"#,
        parent_pid = parent_pid,
        binary = powershell_literal(binary),
        wrapper = powershell_literal(wrapper),
        directory = powershell_literal(directory),
    )
}

#[cfg(windows)]
fn write_windows_powershell_script(path: &Path, content: &str) -> Result<()> {
    // Windows PowerShell 5.1 decodes BOM-less scripts as ANSI. Write a UTF-8 BOM so embedded
    // installer/log paths remain correct for non-ASCII Windows user profiles.
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(content.as_bytes());
    fs::write(path, bytes).with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(windows)]
fn spawn_windows_installer(binary: &Path, tag: &str) -> Result<()> {
    validate_tag(tag)?;
    let directory = binary
        .parent()
        .context("downloaded binary has no parent directory")?;
    let wrapper = directory.join("update-nanoctl.ps1");
    let content = render_windows_update_wrapper(binary, &wrapper, std::process::id());
    write_windows_powershell_script(&wrapper, &content)?;
    let child = std::process::Command::new(windows_powershell())
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-File")
        .arg(&wrapper)
        .env("NANOCTL_UPDATE", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("could not start the nanoctl updater")?;
    println!(
        "Started the nanoctl updater (pid {}). The agent will restart automatically when the update completes.",
        child.id()
    );
    Ok(())
}

#[cfg(any(windows, test))]
fn render_windows_background_update_wrapper(
    binary: &Path,
    wrapper: &Path,
    log_file: &Path,
    progress_file: &Path,
    marker_file: &Path,
    task_name: &str,
    tag: &str,
) -> String {
    let directory = binary.parent().unwrap_or_else(|| Path::new(""));
    format!(
        r#"$exitCode = 1
$env:NANOCTL_UPDATE = '1'
try {{
  # A log of its own. The pipeline keeps the file open until the new host has started,
  # so the host must not need it.
  & {binary} install --yes *>&1 | Out-File -LiteralPath {log_file} -Encoding utf8 -Width 500
  if ($LASTEXITCODE -ne 0) {{ throw "nanoctl install failed with exit code $LASTEXITCODE" }}
  $exitCode = 0
}} catch {{
  $_ | Out-File -LiteralPath {log_file} -Encoding utf8 -Width 500 -Append
  # The installer says why it failed. This is for one that could not even do that.
  if ((Get-Content -LiteralPath {progress_file} -Raw -ErrorAction SilentlyContinue) -notmatch '"failed"') {{
    Set-Content -LiteralPath {progress_file} -Encoding ascii -ErrorAction SilentlyContinue -Value '{{"step":"failed","error":"The installer stopped unexpectedly."}}'
  }}
}} finally {{
  if ($exitCode -eq 0) {{
    Remove-Item -LiteralPath {marker_file} -Force -ErrorAction SilentlyContinue
  }} else {{
    Set-Content -LiteralPath {marker_file} -Value {tag} -Encoding ascii -ErrorAction SilentlyContinue
  }}
  Unregister-ScheduledTask -TaskName {task_name} -Confirm:$false -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath {binary} -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath {wrapper} -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath {directory} -Recurse -Force -ErrorAction SilentlyContinue
}}
exit $exitCode
"#,
        binary = powershell_literal(binary),
        wrapper = powershell_literal(wrapper),
        directory = powershell_literal(directory),
        log_file = powershell_literal(log_file),
        progress_file = powershell_literal(progress_file),
        marker_file = powershell_literal(marker_file),
        task_name = powershell_string_literal(task_name),
        tag = powershell_string_literal(tag),
    )
}

#[cfg(any(windows, test))]
fn render_windows_background_update_registration(
    wrapper: &Path,
    powershell: &Path,
    task_name: &str,
) -> String {
    let action_arguments = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File \"{}\"",
        wrapper.display()
    );
    format!(
        r#"$ErrorActionPreference = 'Stop'
$user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute {powershell} -Argument {action_arguments}
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -Hidden -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
Register-ScheduledTask -TaskName {task_name} -Action $action -Principal $principal -Settings $settings -Description 'nanoctl verified background updater.' | Out-Null
Start-ScheduledTask -TaskName {task_name} -ErrorAction Stop
"#,
        powershell = powershell_literal(powershell),
        action_arguments = powershell_string_literal(&action_arguments),
        task_name = powershell_string_literal(task_name),
    )
}

#[cfg(windows)]
fn spawn_windows_background_installer(binary: &Path, tag: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    validate_tag(tag)?;
    let directory = binary
        .parent()
        .context("downloaded binary has no parent directory")?;
    let wrapper = directory.join("update-nanoctl-background.ps1");
    let data_root = crate::windows_install::data_root()?;
    let task_name = format!("nanoctl Update {}", uuid::Uuid::new_v4().simple());
    let content = render_windows_background_update_wrapper(
        binary,
        &wrapper,
        &data_root.join("update.log"),
        &data_root.join("update.json"),
        &background_update_marker_path()?,
        &task_name,
        tag,
    );
    write_windows_powershell_script(&wrapper, &content)?;

    let powershell = windows_powershell();
    let registration =
        render_windows_background_update_registration(&wrapper, &powershell, &task_name);
    let output = std::process::Command::new(&powershell)
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-Command")
        .arg(registration)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("could not register the nanoctl background updater")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        bail!("could not start the nanoctl background updater task: {detail}");
    }
    tracing::info!(task = %task_name, "Started nanoctl background updater");
    Ok(())
}

#[cfg(unix)]
fn secure_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot secure {}", path.display()))
}

#[cfg(unix)]
fn secure_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot secure {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_release_versions() {
        let (tag, version) = parse_release_tag("v3.0.0-alpha.44").unwrap();
        assert_eq!(tag, "v3.0.0-alpha.44");
        assert_eq!(version.to_string(), "3.0.0-alpha.44");
        assert!(parse_release_tag("3.0.0").is_ok());
    }

    #[test]
    fn rejects_noncanonical_or_unsafe_release_versions() {
        for input in ["v1", "v1.02.3", "v1.2.3+build", "", "v../x"] {
            assert!(parse_release_tag(input).is_err(), "{input}");
        }
    }

    #[test]
    fn validates_github_repository_names() {
        assert!(validate_repository("extoci/nanoctl").is_ok());
        assert!(validate_repository("owner/name-with.dots_underscores").is_ok());
        for repository in ["nanoctl", "owner/../x", "owner/name/extra", "https://x/y"] {
            assert!(validate_repository(repository).is_err(), "{repository}");
        }
    }

    fn release(tag: &str) -> PublishedRelease {
        PublishedRelease {
            tag_name: tag.into(),
            prerelease: false,
            draft: false,
            assets: ["app.zip", "app.zip.sha256"]
                .map(|name| ReleaseAsset {
                    name: name.into(),
                    state: "uploaded".into(),
                    size: 100,
                })
                .into(),
        }
    }

    fn select_latest_release(tags: &[String], channel: UpdateChannel) -> Result<(String, Version)> {
        let releases = tags.iter().map(|tag| release(tag)).collect();
        select_published_release(releases, channel, "app.zip", &Version::new(0, 0, 0))
    }

    #[test]
    fn unified_windows_install_skips_a_newer_host_only_release() {
        let releases = serde_json::from_str(
            r#"[
            {"tag_name":"v3.0.1","draft":false,"prerelease":false,"assets":[
                {"name":"nanoctl-windows-x64.exe","state":"uploaded","size":100},
                {"name":"nanoctl-windows-x64.exe.sha256","state":"uploaded","size":80},
                {"name":"nanoctl-desktop-windows-x64.exe","state":"uploaded","size":100}
            ]},
            {"tag_name":"v3.0.1-alpha.7","draft":false,"prerelease":true,"assets":[]}
        ]"#,
        )
        .unwrap();
        let current = Version::parse("3.0.1-alpha.7").unwrap();
        let (_, selected) = select_published_release(
            releases,
            UpdateChannel::Alpha,
            "nanoctl-windows-x64.exe",
            &current,
        )
        .unwrap();
        assert_eq!(selected, current);
    }

    #[test]
    fn prerelease_installations_track_prereleases_and_stable_releases() {
        let releases = vec![
            "v3.0.0-alpha.44".to_owned(),
            "v3.0.0-alpha.43".to_owned(),
            "v2.9.0".to_owned(),
        ];
        let current = Version::parse("3.0.0-alpha.43").unwrap();
        let channel = resolve_update_channel(None, &current);
        assert_eq!(channel, UpdateChannel::Alpha);
        let (_, selected) = select_latest_release(&releases, channel).unwrap();
        assert_eq!(selected.to_string(), "3.0.0-alpha.44");
    }

    #[test]
    fn stable_installations_do_not_track_prereleases_by_default() {
        let releases = vec!["v3.0.0-alpha.44".to_owned(), "v2.9.0".to_owned()];
        let current = Version::parse("2.8.0").unwrap();
        let channel = resolve_update_channel(None, &current);
        assert_eq!(channel, UpdateChannel::Stable);
        let (_, selected) = select_latest_release(&releases, channel).unwrap();
        assert_eq!(selected.to_string(), "2.9.0");
    }

    #[test]
    fn explicit_alpha_track_persists_across_stable_releases() {
        let releases = vec![
            "v3.0.1-alpha.1".to_owned(),
            "v3.0.0".to_owned(),
            "v3.0.0-alpha.50".to_owned(),
        ];
        let current = Version::parse("3.0.0").unwrap();
        let channel = resolve_update_channel(Some(UpdateChannel::Alpha), &current);
        assert_eq!(channel, UpdateChannel::Alpha);
        let (_, selected) = select_latest_release(&releases, channel).unwrap();
        assert_eq!(selected.to_string(), "3.0.1-alpha.1");
    }

    #[test]
    fn explicit_stable_track_ignores_newer_prereleases() {
        let releases = vec![
            "v3.0.1-alpha.1".to_owned(),
            "v3.0.0".to_owned(),
            "v3.0.0-alpha.50".to_owned(),
        ];
        let current = Version::parse("3.0.0-alpha.50").unwrap();
        let channel = resolve_update_channel(Some(UpdateChannel::Stable), &current);
        assert_eq!(channel, UpdateChannel::Stable);
        let (_, selected) = select_latest_release(&releases, channel).unwrap();
        assert_eq!(selected.to_string(), "3.0.0");
    }

    #[test]
    fn background_update_failure_marker_scopes_retry_to_recent_same_tag() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("background-update-attempt");
        assert!(!background_update_recently_failed(
            &marker,
            "v3.0.0-alpha.44"
        ));
        fs::write(&marker, "v3.0.0-alpha.44\n").unwrap();
        assert!(background_update_recently_failed(
            &marker,
            "v3.0.0-alpha.44"
        ));
        assert!(!background_update_recently_failed(
            &marker,
            "v3.0.0-alpha.45"
        ));
    }

    #[test]
    fn verifies_windows_release_checksum_and_version_output() {
        use sha2::Digest;

        let bytes = b"nanoctl-release-binary";
        let digest: String = sha2::Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let checksum_file = format!("{digest}  nanoctl-windows-x64.exe\n");
        assert!(verify_sha256_bytes(bytes, &checksum_file).is_ok());
        assert!(verify_sha256_bytes(b"tampered", &checksum_file).is_err());
        assert!(verify_sha256_bytes(bytes, "not-a-sha256").is_err());

        assert!(matches_release_version_output(
            "nanoctl 3.0.0-alpha.47\n",
            "3.0.0-alpha.47"
        ));
        assert!(!matches_release_version_output(
            "nanoctl 3.0.0-alpha.46\n",
            "3.0.0-alpha.47"
        ));
    }

    #[test]
    fn windows_background_wrapper_uses_hidden_one_off_task_and_logs() {
        let binary = Path::new("/tmp/nanoctl-update/nanoctl.exe");
        let wrapper = Path::new("/tmp/nanoctl-update/update-nanoctl-background.ps1");
        let log = Path::new("/tmp/nanoctl/update.log");
        let progress = Path::new("/tmp/nanoctl/update.json");
        let marker = Path::new("/tmp/nanoctl/background-update-attempt");
        let rendered = render_windows_background_update_wrapper(
            binary,
            wrapper,
            log,
            progress,
            marker,
            "nanoctl Update test",
            "v3.0.0-alpha.44",
        );
        assert!(!rendered.contains("Get-Process -Id"));
        assert!(
            rendered.contains("Set-Content -LiteralPath '/tmp/nanoctl/background-update-attempt'")
        );
        assert!(
            rendered.contains("Remove-Item -LiteralPath '/tmp/nanoctl/background-update-attempt'")
        );
        assert!(rendered.contains("& '/tmp/nanoctl-update/nanoctl.exe' install --yes"));
        assert!(rendered.contains("Out-File -LiteralPath '/tmp/nanoctl/update.log'"));
        assert!(rendered.contains("$env:NANOCTL_UPDATE = '1'"));
        assert!(rendered.contains("Unregister-ScheduledTask"));
        let registration = render_windows_background_update_registration(
            wrapper,
            Path::new("C:/Windows/System32/WindowsPowerShell/v1.0/powershell.exe"),
            "nanoctl Update test",
        );
        assert!(registration.contains("-WindowStyle Hidden"));
        assert!(registration.contains("Register-ScheduledTask"));
        assert!(registration.contains("Start-ScheduledTask"));
        assert!(!registration.contains("New-ScheduledTaskTrigger"));
        assert!(registration.contains("-RunLevel Highest"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_background_wrapper_parses_as_powershell() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("nanoctl.exe");
        let wrapper = directory.path().join("update-nanoctl-background.ps1");
        let log = directory.path().join("update.log");
        let progress = directory.path().join("update.json");
        let marker = directory.path().join("background-update-attempt");
        let rendered = render_windows_background_update_wrapper(
            &binary,
            &wrapper,
            &log,
            &progress,
            &marker,
            "nanoctl Update test",
            "v3.0.0-alpha.44",
        );
        write_windows_powershell_script(&wrapper, &rendered).unwrap();
        assert!(fs::read(&wrapper).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]));
        let script_literal = powershell_string_literal(&wrapper.display().to_string());
        let check = format!(
            "$errors=$null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors); if ($errors.Count) {{ exit 1 }}",
            script_literal
        );
        let status = std::process::Command::new(windows_powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn windows_wrapper_waits_for_parent_and_cleans_temp_files() {
        let binary = Path::new("/tmp/nano'ctl-update/nanoctl.exe");
        let wrapper = Path::new("/tmp/nano'ctl-update/update-nanoctl.ps1");
        let content = render_windows_update_wrapper(binary, wrapper, 4242);
        assert!(content.contains("Get-Process -Id 4242"));
        assert!(content.contains("& '/tmp/nano''ctl-update/nanoctl.exe' install --yes"));
        assert!(content.contains("Remove-Item -LiteralPath '/tmp/nano''ctl-update'"));
        assert!(content.contains("exit $exitCode"));
    }

    #[cfg(unix)]
    #[test]
    fn installer_output_becomes_progress() {
        assert_eq!(
            installer_step(
                " 65 78.8M   65 51.2M    0     0  11.3M      0  0:00:06  0:00:04  0:00:02 11.3M"
            ),
            Some(Step::Downloading { percent: 65 })
        );
        assert_eq!(
            installer_step(
                "  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current"
            ),
            None
        );
        assert_eq!(
            installer_step("nanoctl installer: starting"),
            Some(Step::Starting)
        );
        assert_eq!(
            installer_step("nanoctl installer: release checksum did not match"),
            Some(Step::Failed {
                error: "release checksum did not match".into()
            })
        );
        assert_eq!(
            installer_step("nanoctl installer: rolled back the failed installation"),
            None
        );
    }

    #[test]
    fn only_complete_downloads_are_offered_for_this_platform() {
        let mut missing = release("v3.0.2");
        missing.assets.pop();
        let mut uploading = release("v3.0.3");
        uploading.assets[0].state = "starter".into();
        let mut empty = release("v3.0.4");
        empty.assets[0].size = 0;
        let mut draft = release("v3.0.5");
        draft.draft = true;
        let mut preview = release("v3.0.6");
        preview.prerelease = true;
        let releases = vec![release("v3.0.1"), missing, uploading, empty, draft, preview];
        let (tag, _) = select_published_release(
            releases,
            UpdateChannel::Stable,
            "app.zip",
            &Version::new(3, 0, 0),
        )
        .unwrap();
        assert_eq!(tag, "v3.0.1");
    }
}
