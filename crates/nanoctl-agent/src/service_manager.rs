use std::fs;
use std::io::{IsTerminal, Write};
use std::path::Path;
#[cfg(windows)]
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowsTaskStatus {
    pub state: i32,
    pub task_enabled: bool,
    pub sign_in_enabled: bool,
}

pub(crate) fn task_status() -> Result<Option<WindowsTaskStatus>> {
    task_status_platform()
}

pub(crate) fn set_sign_in_enabled(enabled: bool) -> Result<()> {
    set_sign_in_enabled_platform(enabled)
}

pub(crate) fn start_task() -> Result<()> {
    start_task_platform()
}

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

#[cfg(not(windows))]
fn task_status_platform() -> Result<Option<WindowsTaskStatus>> {
    Ok(None)
}

#[cfg(not(windows))]
fn set_sign_in_enabled_platform(_enabled: bool) -> Result<()> {
    bail!("nanoctl service sign-in control is currently supported on Windows only")
}

#[cfg(not(windows))]
fn start_task_platform() -> Result<()> {
    bail!("nanoctl service control is currently supported on Windows only")
}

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

pub(crate) fn set_auto_update(config_path: &Path, enabled: bool) -> Result<()> {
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
    document["service"]["auto_update"] = toml_edit::value(enabled);
    let mut rendered = document.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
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

#[derive(Clone, Copy, Debug)]
pub(crate) enum ServiceAction {
    Status,
    On { auto_update: Option<bool> },
    Off,
    Onboard { fresh_install: bool },
}

pub(crate) async fn run_service_action(
    action: ServiceAction,
    explicit_config: Option<&Path>,
    config_path: &Path,
) -> Result<()> {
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
    if !running {
        println!("Turn it on with `nanoctl service on`; turn it off with `nanoctl service off`.");
    }
    Ok(())
}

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
    println!("nanoctl service is on. It will start when you sign in to Windows.");
    if let Some(enabled) = selected_auto_update {
        println!(
            "background auto-update: {}",
            if enabled { "on" } else { "off" }
        );
    }
    Ok(())
}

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
}
