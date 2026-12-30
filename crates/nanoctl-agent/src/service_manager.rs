use std::fs;
use std::io::{IsTerminal, Write};
use std::path::Path;
#[cfg(windows)]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub(crate) async fn wait_for_service_running(timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if crate::service_control::service_is_running_default()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "nanoctl service did not start within {} seconds; check the agent log or run `nanoctl doctor`",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}
#[cfg(not(target_os = "macos"))]
use serde::Deserialize;

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowsTaskStatus {
    pub state: i32,
    pub task_enabled: bool,
    pub sign_in_enabled: bool,
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn task_status() -> Result<Option<WindowsTaskStatus>> {
    task_status_platform()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn set_sign_in_enabled(enabled: bool) -> Result<()> {
    set_sign_in_enabled_platform(enabled)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn start_task() -> Result<()> {
    start_task_platform()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn running() -> Result<bool> {
    crate::service_control::service_is_running_default()
}

#[cfg(windows)]
fn windows_powershell(script: &str) -> Result<std::process::Output> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(crate::self_update::windows_powershell())
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("cannot start Windows Task Scheduler control")
}

#[cfg(windows)]
fn scheduler_failure(output: &std::process::Output) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit status {}", output.status)
    };
    if crate::windows_install::is_windows_access_denied(&detail) {
        return anyhow::anyhow!(
            "Windows requires Administrator permissions to update the nanoctl background service. Please re-run from an elevated terminal (right-click PowerShell or Command Prompt -> \"Run as administrator\")."
        );
    }
    anyhow::anyhow!("Windows Task Scheduler control failed: {detail}")
}

#[cfg(windows)]
fn task_status_platform() -> Result<Option<WindowsTaskStatus>> {
    const QUERY: &str = "$ErrorActionPreference='Stop'; $task=Get-ScheduledTask -ErrorAction Stop | Where-Object { $_.TaskName -eq 'nanoctl Agent' -and $_.TaskPath -eq '\\' } | Select-Object -First 1; if ($null -eq $task) { exit 3 }; $signIn=$false; foreach ($trigger in @($task.Triggers)) { if ($trigger.CimClass.CimClassName -eq 'MSFT_TaskLogonTrigger' -and $trigger.Enabled) { $signIn=$true } }; [pscustomobject]@{ state=[int]$task.State; taskEnabled=[bool]$task.Settings.Enabled; signInEnabled=$signIn } | ConvertTo-Json -Compress";
    let output = windows_powershell(QUERY)?;
    if output.status.code() == Some(3) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(scheduler_failure(&output));
    }
    let status = serde_json::from_slice(&output.stdout)
        .context("Windows Task Scheduler returned invalid nanoctl task status")?;
    Ok(Some(status))
}

#[cfg(windows)]
fn set_sign_in_enabled_platform(enabled: bool) -> Result<()> {
    let value = if enabled { "$true" } else { "$false" };
    let script = format!(
        "$ErrorActionPreference='Stop'; $task=Get-ScheduledTask -ErrorAction Stop | Where-Object {{ $_.TaskName -eq 'nanoctl Agent' -and $_.TaskPath -eq '\\' }} | Select-Object -First 1; if ($null -eq $task) {{ exit 3 }}; $task.Settings.Enabled=$true; foreach ($trigger in @($task.Triggers)) {{ if ($trigger.CimClass.CimClassName -eq 'MSFT_TaskLogonTrigger') {{ $trigger.Enabled={value} }} }}; $task | Set-ScheduledTask | Out-Null"
    );
    let output = windows_powershell(&script)?;
    if output.status.code() == Some(3) {
        bail!("the nanoctl sign-in task is not installed; reinstall nanoctl");
    }
    if !output.status.success() {
        return Err(scheduler_failure(&output));
    }
    Ok(())
}

#[cfg(windows)]
fn start_task_platform() -> Result<()> {
    const START: &str = "$ErrorActionPreference='Stop'; $task=Get-ScheduledTask -ErrorAction Stop | Where-Object { $_.TaskName -eq 'nanoctl Agent' -and $_.TaskPath -eq '\\' } | Select-Object -First 1; if ($null -eq $task) { exit 3 }; $task.Settings.Enabled=$true; $task | Set-ScheduledTask | Out-Null; Start-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\\' -ErrorAction Stop";
    let output = windows_powershell(START)?;
    if output.status.code() == Some(3) {
        bail!("the nanoctl sign-in task is not installed; reinstall nanoctl");
    }
    if !output.status.success() {
        return Err(scheduler_failure(&output));
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn task_status_platform() -> Result<Option<WindowsTaskStatus>> {
    Ok(None)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn set_sign_in_enabled_platform(_enabled: bool) -> Result<()> {
    bail!("nanoctl service sign-in control is currently supported on Windows only")
}

#[cfg(not(any(windows, target_os = "macos")))]
fn start_task_platform() -> Result<()> {
    bail!("nanoctl service control is currently supported on Windows only")
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn env_preference(name: &str) -> Result<Option<bool>> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    let value = value.to_string_lossy().trim().to_ascii_lowercase();
    match value.as_str() {
        "1" | "true" | "yes" | "y" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "n" | "off" => Ok(Some(false)),
        "" => Ok(None),
        _ => bail!("{name} must be on or off"),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "on"
        )
    })
}

pub(crate) fn interactive_terminal() -> bool {
    // Users can still answer a prompt when installer output is redirected or logged, so terminal
    // input is the reliable noninteractive-script signal here.
    std::io::stdin().is_terminal()
}

pub(crate) fn prompt_yes_no(question: &str, default: bool) -> Result<bool> {
    let suffix = if default { "Y/n" } else { "y/N" };
    loop {
        print!("{question} [{suffix}] ");
        std::io::stdout().flush().context("cannot write prompt")?;
        let mut answer = String::new();
        let read = std::io::stdin()
            .read_line(&mut answer)
            .context("cannot read prompt answer")?;
        if read == 0 {
            return Ok(default);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => eprintln!("Answer y or n."),
        }
    }
}

fn edit_service_config(
    config_path: &Path,
    update: impl FnOnce(&mut toml_edit::Item),
) -> Result<()> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("cannot create configuration directory {}", parent.display())
        })?;
    }
    let existing = match fs::read_to_string(config_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("cannot read configuration at {}", config_path.display())
            });
        }
    };
    let mut document = if existing.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        existing
            .parse::<toml_edit::DocumentMut>()
            .context("configuration is invalid")?
    };
    if !document.contains_key("service") {
        document["service"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    update(&mut document["service"]);
    let mut rendered = document.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    replace_config(config_path, &rendered)
}

pub(crate) fn replace_config(config_path: &Path, rendered: &str) -> Result<()> {
    let temporary_path = config_path.with_file_name(format!(
        ".{}.{}.tmp",
        config_path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("config.toml"))
            .to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&temporary_path, rendered).with_context(|| {
        format!(
            "cannot write temporary configuration at {}",
            temporary_path.display()
        )
    })?;
    fs::rename(&temporary_path, config_path)
        .inspect_err(|_| {
            let _ = fs::remove_file(&temporary_path);
        })
        .with_context(|| format!("cannot replace configuration at {}", config_path.display()))
}

#[cfg(any(not(target_os = "macos"), test))]
pub(crate) fn set_auto_update(config_path: &Path, enabled: bool) -> Result<()> {
    edit_service_config(config_path, |service| {
        service["auto_update"] = toml_edit::value(enabled);
    })
}

pub(crate) fn set_update_channel(
    config_path: &Path,
    channel: crate::config::UpdateChannel,
) -> Result<()> {
    edit_service_config(config_path, |service| {
        service["update_channel"] = toml_edit::value(channel.as_str());
    })
}

pub(crate) fn starts_at_sign_in() -> Result<bool> {
    #[cfg(target_os = "macos")]
    return Ok(macos_service::plist_path()?.is_file());
    #[cfg(not(target_os = "macos"))]
    Ok(task_status()?.is_some_and(|task| task.task_enabled && task.sign_in_enabled))
}

/// Start the sign-in task without touching its settings, which works without administrator rights.
#[cfg(windows)]
pub(crate) fn start_unchanged_task() -> Result<()> {
    let output = windows_powershell(
        "$ErrorActionPreference='Stop'; Start-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\\'",
    )?;
    if !output.status.success() {
        return Err(scheduler_failure(&output));
    }
    Ok(())
}

/// Sharing as the app offers it. Leaves a host that is already running alone.
pub(crate) async fn share(mode: crate::helper::Share, config_path: &Path) -> Result<()> {
    use crate::helper::Share;
    if mode == Share::Off {
        return run_service_action(ServiceAction::Off, None, config_path).await;
    }
    let at_sign_in = mode == Share::Always;
    #[cfg(target_os = "macos")]
    {
        macos_service::share(at_sign_in).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        if task_status()?.is_none() {
            let options = crate::windows_install::InstallOptions {
                no_service: !at_sign_in,
                yes: true,
                ..Default::default()
            };
            return crate::windows_install::run_install(options, None, config_path).await;
        }
        set_sign_in_enabled(at_sign_in)?;
        if !running()? {
            start_task()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ServiceAction {
    Status,
    On { auto_update: Option<bool> },
    Off,
    Onboard { fresh_install: bool },
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_launchd_plist(binary_path: &Path) -> String {
    let raw = binary_path.to_string_lossy();
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.nanoctl.agent</string>
  <key>ProgramArguments</key>
  <array><string>{escaped}</string><string>run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>ThrottleInterval</key><integer>5</integer>
</dict>
</plist>
"#
    )
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_launchctl_pid(output: &str) -> Option<u32> {
    for line in output.lines() {
        let mut tokens = line.split_whitespace();
        if let (Some("pid"), Some("="), Some(raw_pid)) =
            (tokens.next(), tokens.next(), tokens.next())
            && let Ok(pid) = raw_pid.parse::<u32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

/// The app that a program belongs to, when it is one of nanoctl's.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn app_bundle(program: &Path) -> Option<std::path::PathBuf> {
    let app = program.parent()?.parent()?.parent()?;
    let ours = app.file_name()?.eq_ignore_ascii_case("nanoctl.app");
    (ours && program.starts_with(app.join("Contents/MacOS"))).then(|| app.to_owned())
}

#[cfg(target_os = "macos")]
mod macos_service {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;

    const LABEL: &str = "dev.nanoctl.agent";

    fn home_dir() -> Result<PathBuf> {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
    }

    pub(super) fn plist_path() -> Result<PathBuf> {
        Ok(home_dir()?
            .join("Library")
            .join("LaunchAgents")
            .join("dev.nanoctl.agent.plist"))
    }

    pub(super) fn installed_binary_paths() -> Result<Vec<PathBuf>> {
        let home = home_dir()?;
        Ok(vec![
            home.join(".local").join("bin").join("nanoctl"),
            home.join("Library")
                .join("Application Support")
                .join("nanoctl")
                .join("bin")
                .join("nanoctl"),
        ])
    }

    fn resolved_service_binary() -> Result<PathBuf> {
        for candidate in installed_binary_paths()? {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        std::env::current_exe().context("cannot determine nanoctl executable path")
    }

    fn gui_domain() -> Result<String> {
        let output = Command::new("id")
            .arg("-u")
            .output()
            .context("cannot determine current user ID")?;
        if !output.status.success() {
            bail!("`id -u` failed with status {}", output.status);
        }
        let uid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
            bail!("unexpected user ID from `id -u`: {uid}");
        }
        Ok(format!("gui/{uid}"))
    }

    fn launchctl_print(target: &str) -> Result<Option<String>> {
        let output = Command::new("launchctl")
            .args(["print", target])
            .output()
            .context("cannot run launchctl")?;
        if output.status.success() {
            Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
        } else {
            Ok(None)
        }
    }

    fn launchctl_run(args: &[&str]) -> Result<()> {
        let output = Command::new("launchctl")
            .args(args)
            .output()
            .with_context(|| format!("cannot run `launchctl {}`", args.join(" ")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            };
            bail!("`launchctl {}` failed: {detail}", args.join(" "));
        }
        Ok(())
    }

    pub(super) fn bootout_if_loaded() -> Result<bool> {
        let domain = gui_domain()?;
        let target = format!("{domain}/{LABEL}");
        if launchctl_print(&target)?.is_none() {
            return Ok(false);
        }
        let _ = Command::new("launchctl")
            .args(["bootout", &target])
            .output();
        Ok(true)
    }

    pub(super) async fn print_status(config_path: &Path) -> Result<()> {
        let domain = gui_domain()?;
        let target = format!("{domain}/{LABEL}");
        let plist = plist_path()?;
        let job_output = launchctl_print(&target)?;
        let launchd_running = job_output
            .as_deref()
            .and_then(parse_launchctl_pid)
            .is_some();
        let running = launchd_running || crate::service_control::service_is_running_default()?;
        let config = crate::config::AgentConfig::load_or_default(config_path)?;
        let track =
            crate::self_update::effective_update_channel_for_current(config.service.update_channel);

        println!("service: {}", if running { "running" } else { "stopped" });
        if plist.is_file() {
            println!("start when you sign in: on ({})", plist.display());
        } else {
            println!("start when you sign in: off");
        }
        println!("update track: {track}");
        if !running {
            println!(
                "Turn it on with `nanoctl service on`; turn it off with `nanoctl service off`."
            );
        }
        Ok(())
    }

    pub(super) async fn share(at_sign_in: bool) -> Result<()> {
        if !crate::service_control::service_is_running_default()? {
            service_on().await?;
        }
        let plist = plist_path()?;
        if !at_sign_in {
            // launchd keeps the loaded job until sign-out and only reads the file at sign-in.
            if plist.is_file() {
                fs::remove_file(&plist)?;
            }
        } else if !plist.is_file() {
            write_plist(&plist)?;
        }
        Ok(())
    }

    fn write_plist(plist: &Path) -> Result<()> {
        if let Some(parent) = plist.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(plist, render_launchd_plist(&resolved_service_binary()?))
            .with_context(|| format!("cannot write {}", plist.display()))?;
        fs::set_permissions(plist, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot set permissions on {}", plist.display()))
    }

    pub(super) async fn service_on() -> Result<()> {
        let domain = gui_domain()?;
        let target = format!("{domain}/{LABEL}");
        let plist = plist_path()?;
        if !plist.is_file() {
            write_plist(&plist)?;
        }
        if launchctl_print(&target)?.is_none() {
            let plist_str = plist.to_string_lossy().into_owned();
            launchctl_run(&["bootstrap", &domain, &plist_str])?;
        }
        launchctl_run(&["kickstart", "-k", &target])?;
        wait_for_service_running(Duration::from_secs(15)).await?;
        println!("nanoctl service is on. It will start when you sign in to macOS.");
        Ok(())
    }

    /// Dragging a new app over the old one leaves the old host running.
    pub(crate) fn restart_replaced_host() -> Result<()> {
        let target = format!("{}/{LABEL}", gui_domain()?);
        let ours = fs::canonicalize(resolved_service_binary()?)?
            == fs::canonicalize(std::env::current_exe()?)?;
        if ours
            && crate::service_control::service_is_running_default()?
            && !crate::service_control::running_version_is_current()?
            && launchctl_print(&target)?.is_some()
        {
            launchctl_run(&["kickstart", "-k", &target])?;
        }
        Ok(())
    }

    /// Where `install.sh` put the app before, if it did.
    pub(crate) fn installed_app() -> Option<PathBuf> {
        installed_binary_paths()
            .ok()?
            .into_iter()
            .find_map(|path| app_bundle(&fs::canonicalize(path).ok()?))
    }

    pub(super) async fn service_off() -> Result<()> {
        let booted_out = bootout_if_loaded()?;
        let plist = plist_path()?;
        if plist.is_file() {
            fs::remove_file(&plist)
                .with_context(|| format!("cannot remove {}", plist.display()))?;
        }
        let stopped = matches!(
            crate::service_control::request_stop().await?,
            crate::service_control::StopOutcome::Stopped
        );
        if booted_out || stopped {
            println!("nanoctl service is off and the running agent was stopped.");
        } else {
            println!("nanoctl service is off; the agent was already stopped.");
        }
        println!("It will not start when you sign in to macOS.");
        Ok(())
    }

    pub(super) async fn run_uninstall(
        options: crate::windows_install::UninstallOptions,
        config_path: &Path,
    ) -> Result<()> {
        if !options.yes && interactive_terminal() {
            let prompt = if options.purge {
                "Uninstall nanoctl, remove its LaunchAgent, and delete configuration and logs?"
            } else {
                "Uninstall nanoctl and remove its LaunchAgent?"
            };
            if !prompt_yes_no(prompt, false)? {
                println!("Uninstallation cancelled.");
                return Ok(());
            }
        }
        let _ = bootout_if_loaded();
        let _ = crate::service_control::request_stop().await;

        let plist = plist_path()?;
        if plist.exists() {
            fs::remove_file(&plist)
                .with_context(|| format!("cannot remove {}", plist.display()))?;
        }
        // The command is a link into the app, so find the app before removing the link.
        let mut apps: Vec<_> = installed_binary_paths()?
            .into_iter()
            .chain(std::env::current_exe().ok())
            .filter_map(|path| app_bundle(&fs::canonicalize(path).ok()?))
            .collect();
        apps.dedup();
        for app in apps {
            if app.exists() {
                fs::remove_dir_all(&app)
                    .with_context(|| format!("cannot remove {}", app.display()))?;
            }
        }
        for binary in installed_binary_paths()? {
            if binary.symlink_metadata().is_ok() {
                fs::remove_file(&binary)
                    .with_context(|| format!("cannot remove {}", binary.display()))?;
            }
        }
        if options.purge {
            if let Some(config_dir) = config_path.parent()
                && config_dir.exists()
            {
                let _ = fs::remove_dir_all(config_dir);
            }
            if let Ok(home) = home_dir() {
                let app_support = home
                    .join("Library")
                    .join("Application Support")
                    .join("nanoctl");
                if app_support.exists() {
                    let _ = fs::remove_dir_all(&app_support);
                }
            }
            println!("nanoctl, its LaunchAgent, configuration, and logs were removed.");
        } else {
            println!("nanoctl and its LaunchAgent were removed; configuration was preserved.");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos_service::{installed_app, restart_replaced_host};

#[cfg(target_os = "macos")]
pub(crate) async fn run_macos_uninstall(
    options: crate::windows_install::UninstallOptions,
    config_path: &Path,
) -> Result<()> {
    macos_service::run_uninstall(options, config_path).await
}

pub(crate) async fn run_service_action(
    action: ServiceAction,
    explicit_config: Option<&Path>,
    config_path: &Path,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let _ = explicit_config;
        match action {
            ServiceAction::Status => macos_service::print_status(config_path).await,
            ServiceAction::On { auto_update } => {
                if auto_update.is_some() {
                    eprintln!(
                        "Note: background auto-update toggling is currently Windows-only; run `nanoctl update` on macOS."
                    );
                }
                macos_service::service_on().await
            }
            ServiceAction::Off => macos_service::service_off().await,
            ServiceAction::Onboard { fresh_install } => {
                let _ = fresh_install;
                Ok(())
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if !cfg!(windows) {
            if matches!(action, ServiceAction::Status) {
                println!("background service control is not implemented on this platform yet.");
                return Ok(());
            }
            bail!("background service control is not implemented on this platform yet");
        }
        match action {
            ServiceAction::Status => print_status(config_path).await,
            ServiceAction::On { auto_update } => {
                service_on(explicit_config, config_path, auto_update).await
            }
            ServiceAction::Off => service_off().await,
            ServiceAction::Onboard { fresh_install } => onboard(config_path, fresh_install),
        }
    }
}

#[cfg(not(target_os = "macos"))]
async fn print_status(config_path: &Path) -> Result<()> {
    if let Some(exe) = crate::windows_install::uninstalled_current_exe() {
        println!(
            "Notice: you are running an uninstalled nanoctl binary ({}).",
            exe.display()
        );
        println!(
            "Install it first by running: {}",
            crate::windows_install::format_install_command(&exe)
        );
    }
    let config = crate::config::AgentConfig::load_or_default(config_path)?;
    let running = running()?;
    let task = task_status()?;
    println!("service: {}", if running { "running" } else { "stopped" });
    match task {
        Some(task) if task.sign_in_enabled && task.task_enabled => {
            println!("start when you sign in: on")
        }
        Some(_) => println!("start when you sign in: off"),
        None => println!("start when you sign in: unavailable (sign-in task is not installed)"),
    }
    println!(
        "auto-update in the background service: {}",
        if config.service.auto_update == Some(true) {
            "on"
        } else {
            "off"
        }
    );
    let track =
        crate::self_update::effective_update_channel_for_current(config.service.update_channel);
    println!("update track: {track}");
    if !running {
        println!("Turn it on with `nanoctl service on`; turn it off with `nanoctl service off`.");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
async fn service_on(
    explicit_config: Option<&Path>,
    config_path: &Path,
    flag_auto_update: Option<bool>,
) -> Result<()> {
    let uninstalled_exe = crate::windows_install::uninstalled_current_exe();
    let task_missing = task_status()?.is_none();
    if uninstalled_exe.is_some() || task_missing {
        let install_command = uninstalled_exe
            .as_deref()
            .map(crate::windows_install::format_install_command)
            .unwrap_or_else(|| "nanoctl install".to_owned());
        if interactive_terminal() {
            if let Some(exe) = &uninstalled_exe {
                println!(
                    "You are running an uninstalled nanoctl binary ({}).",
                    exe.display()
                );
            } else {
                println!("The nanoctl background service is not installed yet.");
            }
            if prompt_yes_no("Install nanoctl as a background service now?", true)? {
                return crate::windows_install::run_install(
                    crate::windows_install::InstallOptions {
                        no_service: false,
                        no_start: false,
                        auto_update: flag_auto_update,
                        cleanup_source: false,
                        yes: false,
                    },
                    explicit_config,
                    config_path,
                )
                .await;
            }
            bail!("run {install_command} to install and start the nanoctl background service");
        }
        if let Some(exe) = &uninstalled_exe {
            bail!(
                "you are running an uninstalled nanoctl binary ({}); run {install_command} to install and start the background service",
                exe.display()
            );
        }
        bail!(
            "the nanoctl background service is not installed; run {install_command} to install and start it"
        );
    }
    let config = crate::config::AgentConfig::load_or_default(config_path)?;
    let env_auto_update = env_preference("NANOCTL_AUTO_UPDATE")?;
    let mut selected_auto_update = flag_auto_update.or(env_auto_update);
    if selected_auto_update.is_none()
        && config.service.auto_update.is_none()
        && interactive_terminal()
    {
        selected_auto_update = Some(prompt_yes_no(
            "Also auto-update nanoctl when the background service starts?",
            true,
        )?);
    }
    if let Some(enabled) = selected_auto_update
        && config.service.auto_update != Some(enabled)
    {
        set_auto_update(config_path, enabled)?;
    }

    set_sign_in_enabled(true)?;
    start_task()?;
    wait_for_service_running(Duration::from_secs(15)).await?;
    println!("nanoctl service is on. It will start when you sign in to Windows.");
    if let Some(enabled) = selected_auto_update {
        println!(
            "background auto-update: {}",
            if enabled { "on" } else { "off" }
        );
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
async fn service_off() -> Result<()> {
    if task_status()?.is_some() {
        set_sign_in_enabled(false)?;
    } else {
        println!("nanoctl sign-in task is not installed; sign-in startup is already off.");
    }
    match crate::service_control::request_stop().await? {
        crate::service_control::StopOutcome::Stopped => {
            println!("nanoctl service is off and the running agent was stopped.")
        }
        crate::service_control::StopOutcome::AlreadyStopped => {
            println!("nanoctl service is off; the agent was already stopped.")
        }
    }
    println!("It will not start when you sign in to Windows.");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn onboard(config_path: &Path, fresh_install: bool) -> Result<()> {
    if config_path.exists() {
        crate::config::AgentConfig::load(config_path)?;
    }
    let service_preference = env_preference("NANOCTL_SERVICE")?;
    let auto_update_preference = env_preference("NANOCTL_AUTO_UPDATE")?;
    let can_prompt = fresh_install && !env_flag("NANOCTL_UPDATE") && interactive_terminal();

    let mut sign_in = service_preference;
    if sign_in.is_none() && can_prompt {
        sign_in = Some(prompt_yes_no(
            "Start the nanoctl service in the background when you sign in to Windows?",
            true,
        )?);
    }
    if let Some(enabled) = sign_in {
        set_sign_in_enabled(enabled)?;
    }

    let mut auto_update = auto_update_preference;
    if auto_update.is_none() && sign_in == Some(true) && can_prompt {
        auto_update = Some(prompt_yes_no(
            "Also auto-update nanoctl at sign-in when updates are available?",
            true,
        )?);
    }
    if let Some(enabled) = auto_update {
        set_auto_update(config_path, enabled)?;
    }

    match sign_in {
        Some(true) => println!("nanoctl will start when you sign in to Windows."),
        Some(false) => println!("nanoctl will not start when you sign in to Windows."),
        None if fresh_install && !can_prompt && service_preference.is_none() => {
            println!("nanoctl will run now, but will not start automatically when you sign in.");
        }
        None => {}
    }
    if auto_update == Some(true) {
        println!("nanoctl will auto-update in the background service.");
    }
    println!("Change this any time with `nanoctl service on` or `nanoctl service off`.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nanoctls_own_app_counts_as_its_bundle() {
        let app = |path: &str| app_bundle(Path::new(path));
        assert_eq!(
            app("/Applications/Nanoctl.app/Contents/MacOS/nanoctl"),
            Some("/Applications/Nanoctl.app".into())
        );
        assert_eq!(
            app("/Applications/nanoctl.app/Contents/MacOS/nanoctl"),
            Some("/Applications/nanoctl.app".into())
        );
        assert_eq!(app("/Users/me/.local/bin/nanoctl"), None);
        assert_eq!(app("/Applications/Other.app/Contents/MacOS/nanoctl"), None);
        assert_eq!(app("/Nanoctl.app/Contents/Resources/nanoctl"), None);
        assert_eq!(app("nanoctl"), None);
    }

    #[test]
    fn auto_update_edit_preserves_existing_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs::write(
            &path,
            "# keep me\n[tailnet]\nport = 7447\n\n[features]\nclipboard = false\n",
        )
        .unwrap();
        set_auto_update(&path, true).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("# keep me"));
        assert!(written.contains("port = 7447"));
        assert!(written.contains("clipboard = false"));
        assert!(written.contains("auto_update = true"));
        let config = crate::config::AgentConfig::load(&path).unwrap();
        assert_eq!(config.service.auto_update, Some(true));
        assert_eq!(config.tailnet.port, 7447);
    }

    #[test]
    fn auto_update_edit_updates_existing_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs::write(&path, "[service]\nauto_update = true\n").unwrap();
        set_auto_update(&path, false).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("auto_update = false"));
        assert!(!written.contains("auto_update = true"));
    }

    #[test]
    fn render_launchd_plist_escapes_xml_and_sets_label() {
        let plist = render_launchd_plist(Path::new("/Users/a&b/<nanoctl>/bin/nanoctl"));
        assert!(plist.contains("<key>Label</key><string>dev.nanoctl.agent</string>"));
        assert!(plist.contains(
            "<array><string>/Users/a&amp;b/&lt;nanoctl&gt;/bin/nanoctl</string><string>run</string></array>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
    }

    #[test]
    fn parse_launchctl_pid_reads_running_pid_only() {
        let running = "gui/501/dev.nanoctl.agent = {\n\tstate = running\n\tpid = 4219\n}\n";
        assert_eq!(parse_launchctl_pid(running), Some(4219));

        let stopped = "gui/501/dev.nanoctl.agent = {\n\tstate = not running\n\tpid = 0\n}\n";
        assert_eq!(parse_launchctl_pid(stopped), None);
        assert_eq!(parse_launchctl_pid(""), None);
    }

    #[test]
    fn update_channel_edit_persists_and_preserves_auto_update() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs::write(&path, "[service]\nauto_update = true\n").unwrap();
        set_update_channel(&path, crate::config::UpdateChannel::Alpha).unwrap();
        let config = crate::config::AgentConfig::load_or_default(&path).unwrap();
        assert_eq!(config.service.auto_update, Some(true));
        assert_eq!(
            config.service.update_channel,
            Some(crate::config::UpdateChannel::Alpha)
        );
        set_update_channel(&path, crate::config::UpdateChannel::Stable).unwrap();
        let config = crate::config::AgentConfig::load_or_default(&path).unwrap();
        assert_eq!(
            config.service.update_channel,
            Some(crate::config::UpdateChannel::Stable)
        );
    }
}
