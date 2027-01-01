use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

#[cfg(any(windows, test))]
use std::fs;

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InstallOptions {
    pub no_service: bool,
    /// Only put the programs in place. A computer that shares already keeps sharing.
    pub no_start: bool,
    pub auto_update: Option<bool>,
    pub cleanup_source: bool,
    pub yes: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UninstallOptions {
    pub purge: bool,
    pub yes: bool,
}

#[cfg(any(windows, test))]
#[allow(dead_code)]
const TASK_NAME: &str = "nanoctl Agent";
#[cfg(windows)]
const UNINSTALL_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\nanoctl";
#[cfg(windows)]
const ENVIRONMENT_REG_SUBKEY: &str = "Environment";
#[cfg(windows)]
const RUN_AGENT_PS1: &str = include_str!("../../../packaging/windows/run-agent.ps1");

/// Program files. The agent runs with administrator rights, so everything it
/// starts must live where only administrators can change it.
#[cfg(windows)]
pub(crate) fn install_root() -> Result<PathBuf> {
    Ok(windows_impl::known_folder(&windows_impl::PROGRAM_FILES)?.join("nanoctl"))
}

/// The window, built before this program and carried inside it, so one download has everything.
#[cfg(all(windows, app_embedded))]
static APP: Option<&[u8]> = Some(include_bytes!(env!("NANOCTL_APP")));
#[cfg(all(windows, not(app_embedded)))]
static APP: Option<&[u8]> = None;

/// The AV2 Lab's worker, for this PC as host and as viewer. Empty in builds without it.
#[cfg(windows)]
static AV2: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/av2_files.rs"));

#[cfg(windows)]
fn installed_app_path() -> Result<PathBuf> {
    Ok(install_root()?.join("nanoctl-app.exe"))
}

/// Whether the installed window is the one that came with this program.
pub(crate) fn app_is_current() -> bool {
    #[cfg(windows)]
    if let Some(app) = APP {
        return installed_app_path()
            .and_then(|path| Ok(fs::read(path)?))
            .is_ok_and(|installed| installed == app);
    }
    true
}

/// Downloads wait here until they are installed.
#[cfg(windows)]
pub(crate) fn update_staging_root() -> Result<PathBuf> {
    Ok(install_root()?.join("updates"))
}

/// Logs and markers. Versions up to 3.0.1-alpha.3 also kept the program here.
#[cfg(windows)]
pub(crate) fn data_root() -> Result<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(local_app_data).join("nanoctl"))
}

#[cfg(windows)]
pub(crate) fn windows_powershell() -> PathBuf {
    // Do not trust %SystemRoot%. A user's own environment can override it.
    windows_impl::known_folder(&windows_impl::SYSTEM32)
        .unwrap_or_else(|_| PathBuf::from(r"C:\Windows\System32"))
        .join(r"WindowsPowerShell\v1.0\powershell.exe")
}

#[cfg(windows)]
pub(crate) fn is_elevated() -> bool {
    windows_impl::is_elevated()
}

/// Whether this process may start a program that the user can choose. With
/// administrator rights, only programs in Program Files are allowed.
pub(crate) fn may_start_program(path: &Path) -> bool {
    #[cfg(windows)]
    {
        !is_elevated()
            || [
                &windows_impl::PROGRAM_FILES,
                &windows_impl::PROGRAM_FILES_X86,
            ]
            .into_iter()
            .filter_map(|folder| windows_impl::known_folder(folder).ok())
            .any(|root| !is_outside_install_root(path, &root))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

/// Continue this command in a new administrator window.
#[cfg(windows)]
pub(crate) fn relaunch_elevated(args: &[&std::ffi::OsStr], keep_open: bool) -> Result<()> {
    windows_impl::relaunch_elevated(args, keep_open)
}

/// Run this program again with administrator rights, without a window, and wait for it.
#[cfg(windows)]
pub(crate) fn run_elevated(args: &[&str]) -> Result<()> {
    windows_impl::run_elevated(args)
}

/// Start a program without this process's administrator rights.
#[cfg(windows)]
pub(crate) fn open_as_user(program: &Path) -> Result<()> {
    windows_impl::open_as_user(program)
}

/// Whether someone opened this program from Explorer instead of typing its name.
#[cfg(windows)]
pub(crate) fn opened_from_explorer() -> bool {
    windows_impl::opened_from_explorer()
}

#[cfg(windows)]
pub(crate) fn installed_binary_path() -> Result<PathBuf> {
    Ok(install_root()?.join("nanoctl.exe"))
}

#[cfg(any(windows, test))]
pub(crate) fn normalize_windows_path(path: &Path) -> String {
    let resolved = fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy();
    let stripped = text
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| text.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| text.into_owned());
    stripped
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

#[cfg(any(windows, test))]
pub(crate) fn is_outside_install_root(current_exe: &Path, install_root: &Path) -> bool {
    let current = normalize_windows_path(current_exe);
    let root = normalize_windows_path(install_root);
    current != root && !current.starts_with(&format!("{root}\\"))
}

#[cfg(windows)]
pub(crate) fn is_running_outside_install_root() -> bool {
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    let Ok(root) = install_root() else {
        return false;
    };
    is_outside_install_root(&current, &root)
}

#[cfg(not(windows))]
#[allow(dead_code)]
pub(crate) fn is_running_outside_install_root() -> bool {
    false
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn uninstalled_current_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let current = std::env::current_exe().ok()?;
        let installed = installed_binary_path().ok()?;
        if normalize_windows_path(&current) != normalize_windows_path(&installed) {
            Some(current)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn format_install_command(exe: &Path) -> String {
    format!("\"{}\" install", exe.display())
}

/// Someone opened the downloaded program: install it if needed, then show the window.
#[cfg(windows)]
pub(crate) fn open_or_install() -> Result<()> {
    windows_impl::open_or_install()
}

/// Opening an old download must not replace a newer nanoctl.
#[cfg(any(windows, test))]
fn should_install(installed: Option<&semver::Version>, this: &semver::Version) -> bool {
    installed.is_none_or(|installed| installed < this)
}

#[cfg(any(windows, test))]
fn resolve_sign_in_enabled(
    no_service: bool,
    env_service: Option<bool>,
    existing_task_sign_in: Option<bool>,
) -> bool {
    if no_service {
        false
    } else if let Some(env_value) = env_service {
        env_value
    } else {
        existing_task_sign_in.unwrap_or(true)
    }
}

#[cfg(any(windows, test))]
fn resolve_auto_update(
    flag: Option<bool>,
    env_auto_update: Option<bool>,
    existing_config_auto_update: Option<bool>,
    is_fresh_install: bool,
) -> Option<bool> {
    if let Some(flag_value) = flag {
        Some(flag_value)
    } else if let Some(env_value) = env_auto_update {
        Some(env_value)
    } else if existing_config_auto_update.is_some() {
        None
    } else if is_fresh_install {
        Some(true)
    } else {
        None
    }
}

#[cfg(any(windows, test))]
fn normalize_path_entry(entry: &str) -> String {
    entry
        .trim()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

#[cfg(any(windows, test))]
fn prepend_windows_path_entry(current: &str, entry: &str) -> String {
    let target = normalize_path_entry(entry);
    let mut parts = Vec::new();
    parts.push(entry.trim().to_owned());
    for item in current.split(';') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if normalize_path_entry(trimmed) == target {
            continue;
        }
        parts.push(trimmed.to_owned());
    }
    parts.join(";")
}

#[cfg(any(windows, test))]
fn remove_windows_path_entry(current: &str, entry: &str) -> String {
    let target = normalize_path_entry(entry);
    current
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty() && normalize_path_entry(item) != target)
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(any(windows, test))]
#[derive(Debug, Eq, PartialEq)]
struct ReadyMarker {
    pid: u32,
    token: String,
    version: String,
}

#[cfg(any(windows, test))]
fn parse_ready_marker(content: &str) -> Option<ReadyMarker> {
    let mut pid = None;
    let mut token = None;
    let mut version = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if let Some(value) = line.strip_prefix("pid=") {
            pid = value.trim().parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("token=") {
            token = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("version=") {
            version = Some(value.trim().to_owned());
        }
    }
    Some(ReadyMarker {
        pid: pid?,
        token: token?,
        version: version?,
    })
}

#[cfg(any(windows, test))]
fn powershell_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Files that an installer puts next to `nanoctl.exe`.
#[cfg(any(windows, test))]
fn is_program_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "nanoctl.exe"
            | "nanoctl.installing.exe"
            | "nanoctl-app.exe"
            | "nanoctl-app.installing.exe"
            | "run-agent.ps1"
            | "run-agent.vbs"
    ) || ((name.starts_with("nanoctl.") || name.starts_with("nanoctl-app."))
        && (name.ends_with(".previous.exe") || name.ends_with(".failed.exe")))
}

#[cfg(any(windows, test))]
fn render_post_exit_cleanup_script(
    wait_pid: u32,
    files: &[PathBuf],
    remove_empty_dirs: &[PathBuf],
) -> String {
    let mut script = format!(
        "$ErrorActionPreference = 'SilentlyContinue'\n\
for ($attempt = 0; $attempt -lt 600; $attempt++) {{\n\
  if (-not (Get-Process -Id {wait_pid} -ErrorAction SilentlyContinue)) {{ break }}\n\
  Start-Sleep -Milliseconds 100\n\
}}\n"
    );
    for file in files {
        let literal = powershell_single_quoted(&file.display().to_string());
        script.push_str(&format!(
            "for ($retry = 0; $retry -lt 50; $retry++) {{\n\
  if (-not (Test-Path -LiteralPath {literal})) {{ break }}\n\
  Remove-Item -LiteralPath {literal} -Force -ErrorAction SilentlyContinue\n\
  if (-not (Test-Path -LiteralPath {literal})) {{ break }}\n\
  Start-Sleep -Milliseconds 100\n\
}}\n"
        ));
    }
    for dir in remove_empty_dirs {
        let literal = powershell_single_quoted(&dir.display().to_string());
        script.push_str(&format!(
            "if (Test-Path -LiteralPath {literal} -PathType Container) {{\n\
  $remaining = @(Get-ChildItem -LiteralPath {literal} -Force -ErrorAction SilentlyContinue)\n\
  if ($remaining.Count -eq 0) {{\n\
    Remove-Item -LiteralPath {literal} -Force -ErrorAction SilentlyContinue\n\
  }}\n\
}}\n"
        ));
    }
    script
}

pub(crate) async fn run_install(
    options: InstallOptions,
    explicit_config: Option<&Path>,
    default_config: &Path,
) -> Result<()> {
    #[cfg(windows)]
    {
        use crate::update_progress::{self, Step};
        let updating = crate::service_manager::env_flag("NANOCTL_UPDATE");
        if updating {
            update_progress::write(&Step::Installing);
        }
        let result = windows_impl::run_install(options, explicit_config, default_config).await;
        if updating {
            match &result {
                Ok(()) => update_progress::write(&Step::Done),
                Err(error) => update_progress::fail(&format!("{error:#}")),
            }
        }
        result
    }
    #[cfg(not(windows))]
    {
        let _ = (options, explicit_config, default_config);
        bail!("native `nanoctl install` is currently supported on Windows only")
    }
}

pub(crate) async fn run_uninstall(options: UninstallOptions, config_path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        windows_impl::run_uninstall(options, config_path).await
    }
    #[cfg(target_os = "macos")]
    {
        crate::service_manager::run_macos_uninstall(options, config_path).await
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (options, config_path);
        bail!("native `nanoctl uninstall` is supported on Windows and macOS only")
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use anyhow::Context;
    use serde::Deserialize;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_WRITE: u32 = 0x0002_0006;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_FILE_NOT_FOUND: u32 = 2;

    const HWND_BROADCAST: isize = 0xFFFF;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut isize,
        ) -> u32;
        fn RegCreateKeyExW(
            hkey: isize,
            sub_key: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> u32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *const u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> u32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_len: u32,
        ) -> u32;
        fn RegDeleteTreeW(hkey: isize, sub_key: *const u16) -> u32;
        fn RegCloseKey(hkey: isize) -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendMessageTimeoutW(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    #[repr(C)]
    pub(super) struct Guid(u32, u16, u16, [u8; 8]);

    pub(super) const PROGRAM_FILES: Guid = Guid(
        0x905e_63b6,
        0xc1bf,
        0x494e,
        [0xb2, 0x9c, 0x65, 0xb7, 0x32, 0xd3, 0xd2, 0x1a],
    );
    pub(super) const PROGRAM_FILES_X86: Guid = Guid(
        0x7c5a_40ef,
        0xa0fb,
        0x4bfc,
        [0x87, 0x4a, 0xc0, 0xf2, 0xe0, 0xb9, 0xfa, 0x8e],
    );
    pub(super) const SYSTEM32: Guid = Guid(
        0x1ac1_4e77,
        0x02e7,
        0x4e5d,
        [0xb7, 0x44, 0x2e, 0xb1, 0xae, 0x51, 0x98, 0xb7],
    );

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            folder: *const Guid,
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
        fn IsUserAnAdmin() -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(memory: *const c_void);
    }

    pub(super) fn known_folder(folder: &Guid) -> Result<PathBuf> {
        let mut raw = std::ptr::null_mut();
        let status = unsafe { SHGetKnownFolderPath(folder, 0, std::ptr::null_mut(), &mut raw) };
        let path = (status >= 0 && !raw.is_null()).then(|| unsafe {
            let length = (0..).take_while(|&index| *raw.add(index) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(raw, length))
        });
        // Windows asks callers to free this even when the lookup failed.
        unsafe { CoTaskMemFree(raw.cast()) };
        path.map(PathBuf::from)
            .with_context(|| format!("cannot locate a Windows system folder ({status:#010x})"))
    }

    pub(super) fn is_elevated() -> bool {
        unsafe { IsUserAnAdmin() != 0 }
    }

    fn encoded_command(script: &str) -> String {
        use base64::Engine;
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        base64::engine::general_purpose::STANDARD.encode(utf16)
    }

    pub(super) fn relaunch_elevated(args: &[&std::ffi::OsStr], keep_open: bool) -> Result<()> {
        let quoted = |value: &std::ffi::OsStr| powershell_single_quoted(&value.to_string_lossy());
        let exe = std::env::current_exe().context("cannot determine current executable path")?;
        let mut command = String::new();
        // The administrator window does not inherit this terminal's environment.
        if let Some(repository) = std::env::var_os("NANOCTL_REPOSITORY") {
            command = format!("$env:NANOCTL_REPOSITORY = {}; ", quoted(&repository));
        }
        command.push_str(&format!("& {}", quoted(exe.as_os_str())));
        for arg in args {
            command.push(' ');
            command.push_str(&quoted(arg));
        }
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
Start-Process -FilePath {} -Verb RunAs -ArgumentList '-NoLogo -NoProfile {}-EncodedCommand {}'\n",
            quoted(windows_powershell().as_os_str()),
            if keep_open { "-NoExit " } else { "" },
            encoded_command(&command),
        );
        let output = run_powershell(&script)?;
        if !output.status.success() {
            bail!(
                "nanoctl needs administrator rights for this. Allow the Windows prompt, or run the command again from an administrator terminal."
            );
        }
        Ok(())
    }

    pub(super) fn run_elevated(args: &[&str]) -> Result<()> {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{
                Shell::{
                    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
                },
                WindowsAndMessaging::{GetForegroundWindow, SW_HIDE},
            },
        };
        // Callers pass fixed words only.
        anyhow::ensure!(
            args.iter()
                .all(|arg| !arg.is_empty() && !arg.contains([' ', '"'])),
            "unexpected argument"
        );
        let exe = std::env::current_exe().context("cannot determine current executable path")?;
        let file: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        let verb = to_wide("runas");
        let parameters = to_wide(&args.join(" "));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            // The prompt opens in front of the window that asked instead of in the taskbar.
            hwnd: unsafe { GetForegroundWindow() },
            lpVerb: verb.as_ptr(),
            lpFile: file.as_ptr(),
            lpParameters: parameters.as_ptr(),
            nShow: SW_HIDE,
            ..Default::default()
        };
        if unsafe { ShellExecuteExW(&mut info) } == 0 || info.hProcess.is_null() {
            bail!("Windows did not get permission to change nanoctl");
        }
        let mut code = 1;
        unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            GetExitCodeProcess(info.hProcess, &mut code);
            CloseHandle(info.hProcess);
        }
        if code != 0 {
            bail!("nanoctl could not finish that (exit code {code})");
        }
        Ok(())
    }

    pub(super) fn open_as_user(program: &Path) -> Result<()> {
        let mut command = if is_elevated() {
            // Explorer already runs as the user and hands its own rights on.
            let windows = known_folder(&SYSTEM32)?;
            let explorer = windows.parent().unwrap_or(&windows).join("explorer.exe");
            let mut command = Command::new(explorer);
            command.arg(program);
            command
        } else {
            Command::new(program)
        };
        // Without a console, the inherited handles are no longer valid.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("cannot open {}", program.display()))?;
        Ok(())
    }

    pub(super) fn opened_from_explorer() -> bool {
        use windows_sys::Win32::System::Console::{
            GetConsoleProcessList, GetStdHandle, STD_OUTPUT_HANDLE,
        };
        let mut ids = [0; 2];
        match unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) } {
            // Newer Windows gives this program no console of its own (see nanoctl.manifest).
            0 => unsafe { GetStdHandle(STD_OUTPUT_HANDLE).is_null() },
            // Older Windows makes one for it alone.
            count => count == 1,
        }
    }

    /// Swap the window's program. Windows lets a running program be renamed, not overwritten.
    fn replace_app(candidate: &Path, app: &Path, transaction_id: &str) -> Result<()> {
        let folder = app.parent().unwrap_or(Path::new(""));
        for old in fs::read_dir(folder)?.flatten() {
            let name = old.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("nanoctl-app.") && name.ends_with(".previous.exe") {
                let _ = fs::remove_file(old.path());
            }
        }
        let previous = folder.join(format!("nanoctl-app.{transaction_id}.previous.exe"));
        if app.is_file() {
            rename_with_retry(app, &previous)?;
        }
        if let Err(error) = rename_with_retry(candidate, app) {
            let _ = fs::rename(&previous, app);
            return Err(error);
        }
        // Still open when the window is. The next install removes it then.
        let _ = fs::remove_file(&previous);
        Ok(())
    }

    /// Puts the AV2 Lab's worker beside the program. Unchanged files stay as they are, and one that
    /// a stream is using moves aside until the next install.
    fn write_av2(install_root: &Path, transaction_id: &str) -> Result<()> {
        let folder = install_root.join("av2");
        if AV2.is_empty() {
            if folder.is_dir() {
                fs::remove_dir_all(&folder)?;
            }
            return Ok(());
        }
        fs::create_dir_all(&folder)?;
        for old in fs::read_dir(&folder)?.flatten() {
            if !AV2
                .iter()
                .any(|(name, _)| old.file_name().eq_ignore_ascii_case(name))
            {
                let _ = fs::remove_file(old.path());
            }
        }
        for (name, bytes) in AV2 {
            let path = folder.join(name);
            if fs::read(&path).is_ok_and(|installed| installed == *bytes) {
                continue;
            }
            let fresh = folder.join(format!("{name}.{transaction_id}.installing"));
            let previous = folder.join(format!("{name}.{transaction_id}.previous"));
            fs::write(&fresh, bytes)?;
            if path.is_file() {
                rename_with_retry(&path, &previous)?;
            }
            rename_with_retry(&fresh, &path)?;
            let _ = fs::remove_file(&previous);
        }
        Ok(())
    }

    fn create_shortcut(app: &Path) -> Result<()> {
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
$folder = [Environment]::GetFolderPath('CommonPrograms')\n\
$link = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path $folder 'nanoctl.lnk'))\n\
$link.TargetPath = {}\n\
$link.Description = 'Remote desktop over Tailscale'\n\
$link.Save()\n",
            powershell_single_quoted(&app.display().to_string())
        );
        let output = run_powershell(&script)?;
        if !output.status.success() {
            return Err(powershell_error("cannot create the shortcut", &output));
        }
        Ok(())
    }

    fn remove_shortcut() {
        let _ = run_powershell(
            "Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath (Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'nanoctl.lnk')",
        );
    }

    /// The version of the installed program, if there is one that works.
    fn installed_version() -> Option<semver::Version> {
        let output = Command::new(installed_binary_path().ok()?)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("nanoctl "))
            .and_then(|version| version.trim().parse().ok())
    }

    pub(super) fn open_or_install() -> Result<()> {
        use windows_sys::Win32::{
            System::Console::FreeConsole,
            UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
        };
        unsafe { FreeConsole() };
        let result = (|| {
            let app = installed_app_path()?;
            if is_running_outside_install_root()
                && should_install(
                    installed_version().filter(|_| app.is_file()).as_ref(),
                    &env!("CARGO_PKG_VERSION").parse()?,
                )
            {
                let _progress = Progress::show();
                run_elevated(&["install", "--yes", "--no-start"])?;
            }
            open_as_user(&app)
        })();
        if let Err(error) = &result {
            let text = to_wide(&format!(
                "nanoctl could not be installed or opened.\n\n{error:#}.\n\nOpen the file again to retry."
            ));
            let title = to_wide("nanoctl");
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR,
                )
            };
        }
        result
    }

    /// The small progress window that Windows uses for copying files.
    #[cfg(feature = "media")]
    struct Progress(windows::Win32::UI::Shell::IProgressDialog);

    #[cfg(feature = "media")]
    impl Progress {
        fn show() -> Option<Self> {
            use windows::{
                Win32::{
                    System::Com::{
                        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
                        CoInitializeEx,
                    },
                    UI::Shell::{
                        IProgressDialog, PROGDLG_MARQUEEPROGRESS, PROGDLG_NOCANCEL,
                        PROGDLG_NOMINIMIZE, PROGDLG_NOTIME,
                    },
                },
                core::{GUID, w},
            };
            const PROGRESS_DIALOG: GUID = GUID::from_u128(0xf8383852_fcd3_11d1_a6b9_006097df5bd4);
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()?;
                let dialog: IProgressDialog =
                    CoCreateInstance(&PROGRESS_DIALOG, None, CLSCTX_INPROC_SERVER).ok()?;
                dialog.SetTitle(w!("nanoctl")).ok()?;
                dialog
                    .SetLine(1, w!("Installing nanoctl"), false, None)
                    .ok()?;
                let style = PROGDLG_MARQUEEPROGRESS
                    | PROGDLG_NOCANCEL
                    | PROGDLG_NOMINIMIZE
                    | PROGDLG_NOTIME;
                dialog.StartProgressDialog(None, None, style, None).ok()?;
                Some(Self(dialog))
            }
        }
    }

    #[cfg(feature = "media")]
    impl Drop for Progress {
        fn drop(&mut self) {
            let _ = unsafe { self.0.StopProgressDialog() };
        }
    }

    #[cfg(not(feature = "media"))]
    struct Progress;
    #[cfg(not(feature = "media"))]
    impl Progress {
        fn show() -> Option<Self> {
            None
        }
    }

    struct RegKey(isize);

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        std::ffi::OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn reg_set_string(key: &RegKey, name: &str, value: &str, value_type: u32) -> Result<()> {
        let wide_name = to_wide(name);
        let wide_value = to_wide(value);
        let byte_len = (wide_value.len() * std::mem::size_of::<u16>()) as u32;
        let status = unsafe {
            RegSetValueExW(
                key.0,
                wide_name.as_ptr(),
                0,
                value_type,
                wide_value.as_ptr() as *const u8,
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("Windows registry write failed for '{name}' (error {status})");
        }
        Ok(())
    }

    fn reg_set_dword(key: &RegKey, name: &str, value: u32) -> Result<()> {
        let wide_name = to_wide(name);
        let bytes = value.to_le_bytes();
        let status = unsafe {
            RegSetValueExW(
                key.0,
                wide_name.as_ptr(),
                0,
                REG_DWORD,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("Windows registry write failed for '{name}' (error {status})");
        }
        Ok(())
    }

    fn reg_query_string(key: &RegKey, name: &str) -> Result<Option<(String, u32)>> {
        let wide_name = to_wide(name);
        let mut value_type: u32 = 0;
        let mut byte_len: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                wide_name.as_ptr(),
                std::ptr::null(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            bail!("Windows registry query failed for '{name}' (error {status})");
        }
        let mut buffer = vec![0u16; (byte_len as usize).div_ceil(2)];
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                wide_name.as_ptr(),
                std::ptr::null(),
                &mut value_type,
                buffer.as_mut_ptr() as *mut u8,
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("Windows registry read failed for '{name}' (error {status})");
        }
        let len = buffer
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(buffer.len());
        Ok(Some((String::from_utf16_lossy(&buffer[..len]), value_type)))
    }

    fn broadcast_environment_change() {
        let wide_env = to_wide("Environment");
        let mut result: usize = 0;
        unsafe {
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                wide_env.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                5000,
                &mut result,
            );
        }
    }

    fn update_user_path(transform: impl FnOnce(&str) -> String) -> Result<()> {
        let subkey = to_wide(ENVIRONMENT_REG_SUBKEY);
        let mut hkey: isize = 0;
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("cannot open HKCU\\Environment (error {status})");
        }
        let key = RegKey(hkey);
        let (current, value_type) = match reg_query_string(&key, "Path")? {
            Some((value, kind)) if kind == REG_SZ || kind == REG_EXPAND_SZ => (value, kind),
            Some((value, _)) => (value, REG_EXPAND_SZ),
            None => (String::new(), REG_EXPAND_SZ),
        };
        let updated = transform(&current);
        reg_set_string(&key, "Path", &updated, value_type)?;
        broadcast_environment_change();
        Ok(())
    }

    fn register_uninstall_entry(install_root: &Path, binary_path: &Path) -> Result<()> {
        let subkey = to_wide(UNINSTALL_REG_SUBKEY);
        let mut hkey: isize = 0;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("cannot register Windows Installed Apps entry (error {status})");
        }
        let key = RegKey(hkey);
        let binary_text = binary_path.display().to_string();
        let install_location = install_root.display().to_string();
        let uninstall_string = format!("\"{binary_text}\" uninstall");
        let quiet_uninstall_string = format!("\"{binary_text}\" uninstall --yes");
        reg_set_string(&key, "DisplayName", "nanoctl", REG_SZ)?;
        reg_set_string(&key, "DisplayVersion", env!("CARGO_PKG_VERSION"), REG_SZ)?;
        reg_set_string(&key, "Publisher", "nanoctl", REG_SZ)?;
        reg_set_string(&key, "InstallLocation", &install_location, REG_SZ)?;
        reg_set_string(&key, "DisplayIcon", &binary_text, REG_SZ)?;
        reg_set_string(&key, "UninstallString", &uninstall_string, REG_SZ)?;
        reg_set_string(
            &key,
            "QuietUninstallString",
            &quiet_uninstall_string,
            REG_SZ,
        )?;
        reg_set_dword(&key, "NoModify", 1)?;
        reg_set_dword(&key, "NoRepair", 1)?;
        Ok(())
    }

    /// Versions up to 3.0.1-alpha.3 registered under the current user.
    fn delete_uninstall_entry(hive: isize) -> Result<()> {
        let subkey = to_wide(UNINSTALL_REG_SUBKEY);
        let status = unsafe { RegDeleteTreeW(hive, subkey.as_ptr()) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            bail!("cannot remove Windows Installed Apps entry (error {status})");
        }
        Ok(())
    }

    fn process_executable_path(pid: u32) -> Option<PathBuf> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32768];
        let mut size = buffer.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) };
        unsafe {
            let _ = CloseHandle(handle);
        }
        if ok == 0 || size == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(
            &buffer[..size as usize],
        )))
    }

    struct InstallLockGuard {
        file: Option<File>,
        path: PathBuf,
    }

    impl InstallLockGuard {
        fn acquire(install_root: &Path) -> Result<Self> {
            fs::create_dir_all(install_root).with_context(|| {
                format!(
                    "cannot create nanoctl install directory {}",
                    install_root.display()
                )
            })?;
            let path = install_root.join("install.lock");
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&path)
                .with_context(|| {
                    format!(
                        "another nanoctl installation or update is already in progress ({})",
                        path.display()
                    )
                })?;
            Ok(Self {
                file: Some(file),
                path,
            })
        }

        fn release(mut self) {
            self.file.take();
            let _ = fs::remove_file(&self.path);
        }
    }

    impl Drop for InstallLockGuard {
        fn drop(&mut self) {
            self.file.take();
            let _ = fs::remove_file(&self.path);
        }
    }

    fn run_powershell(script: &str) -> Result<std::process::Output> {
        Command::new(windows_powershell())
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
            .context("cannot invoke Windows PowerShell")
    }

    fn powershell_error(action: &str, output: &std::process::Output) -> anyhow::Error {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        if super::is_windows_access_denied(&detail) {
            return anyhow::anyhow!(
                "{action}: Windows requires Administrator permissions to update the nanoctl background service. Please re-run from an elevated terminal (right-click PowerShell or Command Prompt -> \"Run as administrator\")."
            );
        }
        anyhow::anyhow!("{action}: {detail}")
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ExistingTaskInfo {
        exists: bool,
        current_user: String,
        current_user_sid: String,
        sign_in_enabled: bool,
        task_config_path: Option<String>,
        task_binary_path: Option<String>,
        xml: Option<String>,
    }

    fn inspect_existing_task() -> Result<ExistingTaskInfo> {
        let script = r#"
$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$currentUser = $identity.Name
$currentUserSid = $identity.User.Value
$task = Get-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue
if ($null -eq $task) {
  [pscustomobject]@{
    exists = $false
    currentUser = $currentUser
    currentUserSid = $currentUserSid
    signInEnabled = $false
    taskConfigPath = $null
    taskBinaryPath = $null
    xml = $null
  } | ConvertTo-Json -Compress
  exit 0
}
$taskUser = [string]$task.Principal.UserId
if (-not $taskUser -or $taskUser -match '(?i)^SYSTEM$|^NT AUTHORITY\\') {
  throw "The existing nanoctl task is not a per-user interactive task. Remove the managed installation with its administrator script before using this installer."
}
$logonType = [string]$task.Principal.LogonType
if ($logonType -and $logonType -notmatch '(?i)^(Interactive|InteractiveToken)$') {
  throw "The existing nanoctl task does not run in the interactive user session; refusing to migrate it."
}
$taskSid = if ($taskUser -match '^S-\d-') {
  ([Security.Principal.SecurityIdentifier]$taskUser).Value
} else {
  ([Security.Principal.NTAccount]$taskUser).Translate([Security.Principal.SecurityIdentifier]).Value
}
if ($taskSid -ne $currentUserSid) {
  throw "The existing nanoctl task belongs to '$taskUser', but this installer is running as '$currentUser'. Sign in as the account that owns the task before upgrading."
}
$signIn = $false
foreach ($trigger in @($task.Triggers)) {
  if ($trigger.CimClass.CimClassName -eq 'MSFT_TaskLogonTrigger' -and $trigger.Enabled) {
    $signIn = $true
  }
}
$taskConfigPath = $null
$taskBinaryPath = $null
foreach ($action in @($task.Actions)) {
  $arguments = [string]$action.Arguments
  if (-not $taskConfigPath) {
    if ($arguments -match '(?i)run-agent\.(?:vbs|ps1)"\s+"[^"]+"\s+"([^"]+)"') { $taskConfigPath = $Matches[1] }
    elseif ($arguments -match '(?i)(?:--config|-ConfigPath)\s+"([^"]+)"') { $taskConfigPath = $Matches[1] }
    elseif ($arguments -match '(?i)(?:--config|-ConfigPath)\s+([^\s]+)') { $taskConfigPath = $Matches[1] }
  }
  if (-not $taskBinaryPath) {
    if ($arguments -match '(?i)run-agent\.(?:vbs|ps1)"\s+"([^"]+)"') { $taskBinaryPath = $Matches[1] }
    elseif ($arguments -match '(?i)-BinaryPath\s+"([^"]+)"') { $taskBinaryPath = $Matches[1] }
    elseif ([string]$action.Execute -match '(?i)\\nanoctl\.exe$') { $taskBinaryPath = [string]$action.Execute }
  }
}
$xml = Export-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\'
[pscustomobject]@{
  exists = $true
  currentUser = $currentUser
  currentUserSid = $currentUserSid
  signInEnabled = $signIn
  taskConfigPath = $taskConfigPath
  taskBinaryPath = $taskBinaryPath
  xml = $xml
} | ConvertTo-Json -Compress
"#;
        let output = run_powershell(script)?;
        if !output.status.success() {
            return Err(powershell_error(
                "cannot inspect existing nanoctl Scheduled Task",
                &output,
            ));
        }
        serde_json::from_slice(&output.stdout)
            .context("Windows Task Scheduler returned invalid task metadata")
    }

    fn set_owner_protected_acl(data_root: &Path, log_path: &Path, user_sid: &str) -> Result<()> {
        if !log_path.is_file() {
            let _ = OpenOptions::new().create(true).append(true).open(log_path);
        }
        let user_grant_dir = format!("*{user_sid}:(OI)(CI)(M)");
        let user_grant_file = format!("*{user_sid}:(M)");
        for (target, user_grant, system_grant) in [
            (data_root, user_grant_dir.as_str(), "*S-1-5-18:(OI)(CI)(F)"),
            (log_path, user_grant_file.as_str(), "*S-1-5-18:(F)"),
        ] {
            let output = Command::new("icacls.exe")
                .arg(target)
                .arg("/inheritance:r")
                .arg("/grant:r")
                .arg(user_grant)
                .arg(system_grant)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .with_context(|| format!("cannot run icacls.exe on {}", target.display()))?;
            if !output.status.success() {
                return Err(powershell_error(
                    &format!("could not protect ACL on {}", target.display()),
                    &output,
                ));
            }
        }
        Ok(())
    }

    async fn stop_managed_agents(paths: &[PathBuf]) -> Result<()> {
        #[cfg(feature = "media")]
        if let Err(error) = crate::sign_in::pause() {
            tracing::warn!("the sign-in service did not stop: {error:#}");
        }
        if let Err(error) = crate::service_control::request_stop().await {
            tracing::warn!(%error, "graceful service stop failed; falling back to task/process stop");
        }
        let stop_task_script = r#"
$ErrorActionPreference = 'SilentlyContinue'
$task = Get-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue
if ($task) {
  Stop-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue
  for ($attempt = 0; $attempt -lt 50; $attempt++) {
    $state = (Get-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue).State
    if ($state -ne 'Running') { break }
    Start-Sleep -Milliseconds 100
  }
}
"#;
        let _ = run_powershell(stop_task_script);

        let normalized: Vec<String> = paths
            .iter()
            .map(|path| normalize_windows_path(path))
            .collect();
        if normalized.is_empty() {
            return Ok(());
        }
        let quoted_paths = normalized
            .iter()
            .map(|p| powershell_single_quoted(p))
            .collect::<Vec<_>>()
            .join(", ");
        let self_pid = std::process::id();
        let kill_script = format!(
            r#"
$ErrorActionPreference = 'Stop'
$targets = @({quoted_paths})
$procs = @(Get-Process -Name nanoctl, nanoctl-app -ErrorAction SilentlyContinue | Where-Object {{
  $_.Id -ne {self_pid} -and $_.Path -and ($targets -contains ([IO.Path]::GetFullPath($_.Path).TrimEnd('\').ToLowerInvariant()))
}})
foreach ($p in $procs) {{
  if (-not $p.HasExited) {{
    try {{
      $p.Kill()
      if (-not $p.WaitForExit(30000)) {{
        throw "Timed out waiting for nanoctl process $($p.Id) to exit."
      }}
    }} catch {{
      if (-not $p.HasExited) {{ throw }}
    }}
  }}
}}
"#
        );
        let output = run_powershell(&kill_script)?;
        if !output.status.success() {
            return Err(powershell_error(
                "could not stop running managed nanoctl process",
                &output,
            ));
        }
        Ok(())
    }

    fn query_binary_config_path(binary: &Path) -> Option<PathBuf> {
        if !binary.is_file() {
            return None;
        }
        let output = Command::new(binary)
            .arg("paths")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("config=") {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }
        }
        None
    }

    fn write_headless_runner(runner_path: &Path) -> Result<()> {
        fs::write(runner_path, RUN_AGENT_PS1).with_context(|| {
            format!(
                "cannot write headless agent runner at {}",
                runner_path.display()
            )
        })
    }

    struct TaskRegistration<'a> {
        current_user: &'a str,
        install_root: &'a Path,
        runner_path: &'a Path,
        binary_path: &'a Path,
        config_path: &'a Path,
        log_path: &'a Path,
        ready_path: &'a Path,
        transaction_id: &'a str,
        sign_in_enabled: bool,
    }

    fn register_agent_task(task: &TaskRegistration<'_>) -> Result<()> {
        let powershell = windows_powershell();
        let arguments = format!(
            "-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File \"{}\" \"{}\" \"{}\" \"{}\" \"{}\" \"{}\"",
            task.runner_path.display(),
            task.binary_path.display(),
            task.config_path.display(),
            task.log_path.display(),
            task.ready_path.display(),
            task.transaction_id,
        );
        let sign_in_literal = if task.sign_in_enabled {
            "$true"
        } else {
            "$false"
        };
        // Windows drops clicks and keys sent to an administrator window by a
        // process without administrator rights, and does not report it.
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
if (Get-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue) {{
  Unregister-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -Confirm:$false
}}
$action = New-ScheduledTaskAction -Execute {ps} -Argument {args} -WorkingDirectory {workdir}
$trigger = New-ScheduledTaskTrigger -AtLogOn -User {user}
$trigger.Enabled = {sign_in}
$principal = New-ScheduledTaskPrincipal -UserId {user} -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -Hidden -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -StartWhenAvailable
Register-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Description 'nanoctl remote desktop agent for the current desktop user.' | Out-Null
"#,
            ps = powershell_single_quoted(&powershell.display().to_string()),
            args = powershell_single_quoted(&arguments),
            workdir = powershell_single_quoted(&task.install_root.display().to_string()),
            user = powershell_single_quoted(task.current_user),
            sign_in = sign_in_literal,
        );
        let output = run_powershell(&script)?;
        if !output.status.success() {
            return Err(powershell_error(
                "cannot register nanoctl Agent Scheduled Task",
                &output,
            ));
        }
        Ok(())
    }

    fn unregister_agent_task() -> Result<()> {
        let script = r#"
$ErrorActionPreference = 'Stop'
if (Get-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue) {
  Stop-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -ErrorAction SilentlyContinue
  Unregister-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\' -Confirm:$false
}
"#;
        let output = run_powershell(script)?;
        if !output.status.success() {
            return Err(powershell_error(
                "cannot unregister nanoctl Agent Scheduled Task",
                &output,
            ));
        }
        Ok(())
    }

    fn restore_task_xml(xml: &str, start: bool) -> Result<()> {
        let start = if start {
            "Start-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\\' -ErrorAction Stop\n"
        } else {
            ""
        };
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
$xml = {xml_literal}\n\
Register-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\\' -Xml $xml -Force | Out-Null\n\
{start}",
            xml_literal = powershell_single_quoted(xml),
        );
        let output = run_powershell(&script)?;
        if !output.status.success() {
            return Err(powershell_error(
                "cannot restore previous nanoctl Scheduled Task",
                &output,
            ));
        }
        Ok(())
    }

    fn ready_agent_is_alive(
        ready_path: &Path,
        expected_binary: &Path,
        expected_token: &str,
        expected_version: &str,
    ) -> bool {
        let Ok(content) = fs::read_to_string(ready_path) else {
            return false;
        };
        let Some(marker) = parse_ready_marker(&content) else {
            return false;
        };
        if marker.token != expected_token || marker.version != expected_version {
            return false;
        }
        let Some(actual_binary) = process_executable_path(marker.pid) else {
            return false;
        };
        normalize_windows_path(&actual_binary) == normalize_windows_path(expected_binary)
    }

    fn failure_log_tail(log_path: &Path) -> String {
        let Ok(content) = fs::read_to_string(log_path) else {
            return format!("(agent log was not created at {})", log_path.display());
        };
        let lines: Vec<&str> = content.lines().collect();
        let start = lines.len().saturating_sub(30);
        lines[start..].join("\n")
    }

    async fn start_and_verify_agent(
        ready_path: &Path,
        binary_path: &Path,
        config_path: &Path,
        log_path: &Path,
        transaction_id: &str,
    ) -> Result<()> {
        let _ = fs::remove_file(ready_path);
        let start_script = "$ErrorActionPreference = 'Stop'; Start-ScheduledTask -TaskName 'nanoctl Agent' -TaskPath '\\'";
        let output = run_powershell(start_script)?;
        if !output.status.success() {
            return Err(powershell_error(
                "cannot start nanoctl Agent Scheduled Task",
                &output,
            ));
        }
        let expected_version = env!("CARGO_PKG_VERSION");
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut ready = false;
        while Instant::now() < deadline {
            if ready_agent_is_alive(ready_path, binary_path, transaction_id, expected_version) {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if !ready {
            bail!(
                "the nanoctl agent did not become ready within 90s.\nlog: {}\n{}",
                log_path.display(),
                failure_log_tail(log_path)
            );
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        if !ready_agent_is_alive(ready_path, binary_path, transaction_id, expected_version) {
            bail!(
                "the nanoctl agent exited during its startup stability window.\nlog: {}\n{}",
                log_path.display(),
                failure_log_tail(log_path)
            );
        }
        check_health(binary_path, config_path, log_path)
    }

    fn check_health(binary_path: &Path, config_path: &Path, log_path: &Path) -> Result<()> {
        let health = Command::new(binary_path)
            .arg("--config")
            .arg(config_path)
            .arg("config")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .with_context(|| format!("cannot run health check on {}", binary_path.display()))?;
        if !health.status.success() {
            let detail = String::from_utf8_lossy(&health.stderr).trim().to_owned();
            bail!(
                "nanoctl installed but failed its configuration health check: {detail}. See {} for diagnostics.",
                log_path.display()
            );
        }
        Ok(())
    }

    fn rename_with_retry(from: &Path, to: &Path) -> Result<()> {
        let mut last_error = None;
        for attempt in 0..20 {
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 19 {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
            }
        }
        Err(last_error.unwrap())
            .with_context(|| format!("cannot move {} to {}", from.display(), to.display()))
    }

    fn remove_legacy_credential(config_path: &Path) {
        let Ok(contents) = fs::read_to_string(config_path) else {
            return;
        };
        for line in contents.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix("device_id") else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest.strip_prefix('=') else {
                continue;
            };
            let value = rest.trim().trim_matches(|ch| ch == '"' || ch == '\'');
            if !value.is_empty() {
                let target = format!("/delete:{value}.dev.nanoctl.agent");
                let _ = Command::new("cmdkey.exe")
                    .arg(target)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .status();
                break;
            }
        }
    }

    fn spawn_post_exit_cleanup(files: &[PathBuf], remove_empty_dirs: &[PathBuf]) -> Result<()> {
        if files.is_empty() && remove_empty_dirs.is_empty() {
            return Ok(());
        }
        let script = render_post_exit_cleanup_script(std::process::id(), files, remove_empty_dirs);
        let encoded = encoded_command(&script);
        Command::new(windows_powershell())
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &encoded,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .context("cannot start post-exit cleanup helper")?;
        Ok(())
    }

    /// Returns the files that are still in use.
    fn remove_program_files(directory: &Path) -> Vec<PathBuf> {
        let _ = fs::remove_dir_all(directory.join("updates"));
        let _ = fs::remove_dir_all(directory.join("av2"));
        fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| is_program_file(&entry.file_name().to_string_lossy()))
            .map(|entry| entry.path())
            .filter(|path| fs::remove_file(path).is_err() && path.exists())
            .collect()
    }

    pub(super) async fn run_install(
        options: InstallOptions,
        explicit_config: Option<&Path>,
        default_config: &Path,
    ) -> Result<()> {
        let install_root = install_root()?;
        let data_root = data_root()?;
        let binary_path = installed_binary_path()?;
        let runner_path = install_root.join("run-agent.ps1");
        let log_path = data_root.join("agent.log");
        let ready_path = data_root.join("agent.ready");
        let current_exe =
            std::env::current_exe().context("cannot determine current executable path")?;
        let running_from_installed =
            normalize_windows_path(&current_exe) == normalize_windows_path(&binary_path);

        if !is_elevated() {
            bail!(
                "Windows requires Administrator permissions to register the nanoctl background service.\n\
                 Please re-run from an elevated terminal (right-click PowerShell or Command Prompt -> \"Run as administrator\")."
            );
        }
        let lock = InstallLockGuard::acquire(&install_root)?;
        let existing_task = inspect_existing_task()?;
        let is_fresh_install = !existing_task.exists;

        let legacy_binary_path = existing_task.task_binary_path.as_deref().map(PathBuf::from);
        let legacy_config_path = existing_task
            .task_config_path
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| {
                legacy_binary_path
                    .as_deref()
                    .and_then(query_binary_config_path)
            });

        let config_path = if let Some(explicit) = explicit_config {
            explicit.to_path_buf()
        } else if let Some(ref legacy) = legacy_config_path
            && legacy.is_file()
        {
            println!(
                "Preserving the existing configuration at {}.",
                legacy.display()
            );
            legacy.clone()
        } else {
            default_config.to_path_buf()
        };

        let existing_config = crate::config::AgentConfig::load_or_default(&config_path)?;
        existing_config.validate()?;

        let was_running = crate::service_control::service_is_running_default()?;
        let was_shared = existing_task.exists && (was_running || existing_task.sign_in_enabled);
        // An update, or opening the download again, must not start sharing by itself.
        let leave_stopped =
            !was_shared && (options.no_start || crate::service_manager::env_flag("NANOCTL_UPDATE"));
        let env_service = crate::service_manager::env_preference("NANOCTL_SERVICE")?;
        let env_auto_update = crate::service_manager::env_preference("NANOCTL_AUTO_UPDATE")?;
        let sign_in_enabled = resolve_sign_in_enabled(
            options.no_service || (options.no_start && leave_stopped),
            env_service,
            existing_task
                .exists
                .then_some(existing_task.sign_in_enabled),
        );
        let auto_update_target = resolve_auto_update(
            options.auto_update,
            env_auto_update,
            existing_config.service.auto_update,
            is_fresh_install,
        );

        fs::create_dir_all(&data_root)
            .with_context(|| format!("cannot create {}", data_root.display()))?;
        set_owner_protected_acl(&data_root, &log_path, &existing_task.current_user_sid)?;

        let app_path = installed_app_path()?;
        let app_candidate = install_root.join("nanoctl-app.installing.exe");
        if let Some(app) = APP {
            // Written before anything stops, so a full disk leaves the old version running.
            fs::write(&app_candidate, app)
                .with_context(|| format!("cannot write {}", app_candidate.display()))?;
        }

        let mut stop_paths = vec![data_root.join("nanoctl.exe")];
        if !running_from_installed {
            stop_paths.push(binary_path.clone());
        }
        if let Some(ref legacy_bin) = legacy_binary_path {
            stop_paths.push(legacy_bin.clone());
        }
        stop_managed_agents(&stop_paths).await?;

        let transaction_id = uuid::Uuid::new_v4().simple().to_string();
        let candidate_path = install_root.join("nanoctl.installing.exe");
        let previous_path = install_root.join(format!("nanoctl.{transaction_id}.previous.exe"));
        let failed_path = install_root.join(format!("nanoctl.{transaction_id}.failed.exe"));

        let mut binary_activated = false;
        let mut task_replaced = false;

        let install_result: Result<()> = async {
            if !running_from_installed {
                fs::copy(&current_exe, &candidate_path).with_context(|| {
                    format!(
                        "cannot copy {} to {}",
                        current_exe.display(),
                        candidate_path.display()
                    )
                })?;
                if binary_path.is_file() {
                    rename_with_retry(&binary_path, &previous_path)?;
                }
                rename_with_retry(&candidate_path, &binary_path)?;
                binary_activated = true;
            }

            if let Some(enabled) = auto_update_target
                && existing_config.service.auto_update != Some(enabled)
            {
                crate::service_manager::set_auto_update(&config_path, enabled)?;
            }

            // Only a Lab needs it, so it must not stop an install.
            if let Err(error) = write_av2(&install_root, &transaction_id) {
                eprintln!("Warning: the AV2 Lab is missing: {error:#}");
            }

            write_headless_runner(&runner_path)?;
            register_agent_task(&TaskRegistration {
                current_user: &existing_task.current_user,
                install_root: &install_root,
                runner_path: &runner_path,
                binary_path: &binary_path,
                config_path: &config_path,
                log_path: &log_path,
                ready_path: &ready_path,
                transaction_id: &transaction_id,
                sign_in_enabled,
            })?;
            task_replaced = true;

            if leave_stopped {
                check_health(&binary_path, &config_path, &log_path)?;
            } else {
                if crate::service_manager::env_flag("NANOCTL_UPDATE") {
                    crate::update_progress::write(&crate::update_progress::Step::Starting);
                }
                start_and_verify_agent(
                    &ready_path,
                    &binary_path,
                    &config_path,
                    &log_path,
                    &transaction_id,
                )
                .await?;
            }
            Ok(())
        }
        .await;

        if let Err(error) = install_result {
            if task_replaced {
                let _ = unregister_agent_task();
            }
            if binary_activated {
                let _ = stop_managed_agents(std::slice::from_ref(&binary_path)).await;
                if previous_path.is_file() {
                    if binary_path.is_file() {
                        let _ = rename_with_retry(&binary_path, &failed_path);
                    }
                    let _ = rename_with_retry(&previous_path, &binary_path);
                    let _ = fs::remove_file(&failed_path);
                } else {
                    let _ = fs::remove_file(&binary_path);
                }
            }
            let _ = fs::remove_file(&candidate_path);
            let _ = fs::remove_file(&app_candidate);
            let _ = fs::remove_file(&ready_path);
            // The old agent is already stopped here, even if its task was not replaced.
            if existing_task.exists
                && let Some(ref xml) = existing_task.xml
                && let Err(restore_error) = restore_task_xml(xml, !leave_stopped)
            {
                eprintln!(
                    "Warning: rollback could not fully restore the previous task: {restore_error:#}"
                );
            }
            lock.release();
            return Err(error);
        }

        let _ = fs::remove_file(&previous_path);
        let _ = fs::remove_file(&candidate_path);
        // The window comes last. It notices the change and opens again as this version.
        if APP.is_some() {
            replace_app(&app_candidate, &app_path, &transaction_id)?;
            if let Err(error) = create_shortcut(&app_path) {
                eprintln!("Warning: the Start menu entry is missing: {error:#}");
            }
        }

        // The new agent is running. The old copy in the user's folder can go now.
        let leftovers = remove_program_files(&data_root);
        if !leftovers.is_empty() {
            spawn_post_exit_cleanup(&leftovers, &[])?;
        }

        if let Err(error) = update_user_path(|current| {
            prepend_windows_path_entry(
                &remove_windows_path_entry(current, &data_root.display().to_string()),
                &install_root.display().to_string(),
            )
        }) {
            eprintln!("Warning: nanoctl is running, but User PATH could not be updated: {error:#}");
        }

        if let Err(error) = register_uninstall_entry(&install_root, &binary_path)
            .and_then(|()| delete_uninstall_entry(HKEY_CURRENT_USER))
        {
            eprintln!(
                "Warning: nanoctl is running, but Windows Installed Apps registration failed: {error:#}"
            );
        }

        // This reads the old device_id, so it must run before the cleanup.
        remove_legacy_credential(&config_path);
        match crate::config::AgentConfig::clean(&config_path) {
            Ok(removed) if !removed.is_empty() => println!(
                "Removed old settings that nanoctl ignores: {}",
                removed.join(", ")
            ),
            Ok(_) => {}
            Err(error) => eprintln!("Warning: old settings were not removed: {error:#}"),
        }
        lock.release();

        println!();
        if leave_stopped {
            println!("nanoctl is installed. This computer is not shared.");
        } else {
            println!("nanoctl is installed and running.");
        }
        if let Err(error) = crate::labs::run(Some(crate::labs::Action::FinishUpdate)).await {
            eprintln!("Cannot reset Labs: {error:#}");
        }
        println!("Installed version: nanoctl {}", env!("CARGO_PKG_VERSION"));
        println!("Command path: {}", binary_path.display());
        println!(
            "Start when you sign in: {}",
            if sign_in_enabled { "on" } else { "off" }
        );
        let effective_config = crate::config::AgentConfig::load_or_default(&config_path)?;
        println!(
            "Background auto-update: {}",
            if effective_config.service.auto_update == Some(true) {
                "on"
            } else {
                "off"
            }
        );
        println!("nanoctl is available in newly opened terminals.");
        println!(
            "Manage the background service: nanoctl service on/off. For status: nanoctl service."
        );
        println!("Run `nanoctl update` at any time to update, or `nanoctl uninstall` to remove.");

        if APP.is_some() {
            println!("Open nanoctl from the Start menu.");
        }
        match crate::resolve_viewer_url(&effective_config.tailnet, true).await {
            _ if leave_stopped => {}
            Ok(url) => {
                println!("Open on your Tailscale-connected iPhone or other device:");
                println!("  {url}");
            }
            Err(_) => {
                eprintln!(
                    "URL unavailable yet. Check that Tailscale (https://tailscale.com/download) is running and signed in, then retry `nanoctl url --wait`."
                );
            }
        }

        if !running_from_installed {
            let should_cleanup = if options.cleanup_source {
                true
            } else if !options.yes && crate::service_manager::interactive_terminal() {
                crate::service_manager::prompt_yes_no(
                    &format!(
                        "Delete the downloaded installer ({})?",
                        current_exe.display()
                    ),
                    false,
                )?
            } else {
                false
            };
            if should_cleanup {
                spawn_post_exit_cleanup(std::slice::from_ref(&current_exe), &[])?;
                println!("Scheduled removal of {} after exit.", current_exe.display());
            } else {
                println!(
                    "You can safely delete the downloaded installer: {}",
                    current_exe.display()
                );
            }
        }

        Ok(())
    }

    fn remove_dir_if_empty(dir: &Path) {
        if let Ok(mut entries) = fs::read_dir(dir)
            && entries.next().is_none()
        {
            let _ = fs::remove_dir(dir);
        }
    }

    pub(super) async fn run_uninstall(options: UninstallOptions, config_path: &Path) -> Result<()> {
        if !options.yes && crate::service_manager::interactive_terminal() {
            let prompt = if options.purge {
                "Uninstall nanoctl and remove configuration and logs?"
            } else {
                "Uninstall nanoctl?"
            };
            if !crate::service_manager::prompt_yes_no(prompt, false)? {
                println!("Uninstall cancelled.");
                return Ok(());
            }
        }

        if !is_elevated() {
            // Windows Settings starts uninstallers without administrator rights.
            let config = std::path::absolute(config_path)?;
            let mut args: Vec<&std::ffi::OsStr> = vec![
                "--config".as_ref(),
                config.as_os_str(),
                "uninstall".as_ref(),
                "--yes".as_ref(),
            ];
            if options.purge {
                args.push("--purge".as_ref());
            }
            // Settings gives no terminal, so there is nobody to read a window that stays open.
            let keep_open = !options.yes && crate::service_manager::interactive_terminal();
            relaunch_elevated(&args, keep_open)?;
            println!("Uninstalling in the administrator window.");
            return Ok(());
        }

        let install_root = install_root()?;
        let data_root = data_root()?;
        let binary_path = installed_binary_path()?;
        let log_path = data_root.join("agent.log");
        let log_rotated_path = data_root.join("agent.log.1");
        let ready_path = data_root.join("agent.ready");
        let update_marker_path = data_root.join("background-update-attempt");

        let lock = if install_root.is_dir() {
            Some(InstallLockGuard::acquire(&install_root)?)
        } else {
            None
        };

        stop_managed_agents(&[
            binary_path,
            installed_app_path()?,
            data_root.join("nanoctl.exe"),
        ])
        .await?;
        #[cfg(feature = "media")]
        if let Err(error) = crate::sign_in::remove() {
            eprintln!("Warning: the sign-in service is still there: {error:#}");
        }
        remove_shortcut();
        unregister_agent_task()?;

        if let Err(error) = update_user_path(|current| {
            remove_windows_path_entry(
                &remove_windows_path_entry(current, &data_root.display().to_string()),
                &install_root.display().to_string(),
            )
        }) {
            eprintln!("Warning: User PATH could not be updated: {error:#}");
        }

        delete_uninstall_entry(HKEY_LOCAL_MACHINE)?;
        delete_uninstall_entry(HKEY_CURRENT_USER)?;

        let _ = fs::remove_file(&ready_path);
        let _ = fs::remove_file(&update_marker_path);

        let mut deferred_files = Vec::new();
        if options.purge {
            if config_path.is_file() {
                let _ = fs::remove_file(config_path);
            }
            if let Some(config_dir) = config_path.parent() {
                remove_dir_if_empty(config_dir);
                if let Some(parent) = config_dir.parent() {
                    remove_dir_if_empty(parent);
                    if let Some(grandparent) = parent.parent() {
                        remove_dir_if_empty(grandparent);
                    }
                }
            }
            if let Some(project) = directories::ProjectDirs::from("dev", "nanoctl", "nanoctl") {
                let _ = fs::remove_dir_all(project.data_local_dir());
            }
            let _ = fs::remove_dir_all(data_root.join("app"));
            if fs::remove_file(&log_path).is_err() && log_path.exists() {
                deferred_files.push(log_path.clone());
            }
            if fs::remove_file(&log_rotated_path).is_err() && log_rotated_path.exists() {
                deferred_files.push(log_rotated_path.clone());
            }
        }

        if let Some(lock) = lock {
            lock.release();
        }

        deferred_files.extend(remove_program_files(&install_root));
        deferred_files.extend(remove_program_files(&data_root));
        if !deferred_files.is_empty() {
            spawn_post_exit_cleanup(&deferred_files, &[install_root, data_root])?;
        } else {
            remove_dir_if_empty(&install_root);
            remove_dir_if_empty(&data_root);
        }

        if options.purge {
            println!("nanoctl has been uninstalled (configuration and logs removed).");
        } else {
            println!("nanoctl has been uninstalled.");
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
pub(crate) fn is_windows_access_denied(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("access is denied")
        || lower.contains("0x80070005")
        || lower.contains("permissiondenied")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepend_windows_path_entry_deduplicates_case_insensitively() {
        let existing = r"C:\Windows\System32;c:\users\alice\appdata\local\nanoctl\;C:\Tools";
        let entry = r"C:\Users\Alice\AppData\Local\nanoctl";
        assert_eq!(
            prepend_windows_path_entry(existing, entry),
            r"C:\Users\Alice\AppData\Local\nanoctl;C:\Windows\System32;C:\Tools"
        );
    }

    #[test]
    fn prepend_windows_path_entry_handles_empty_path() {
        let entry = r"C:\Users\Alice\AppData\Local\nanoctl";
        assert_eq!(prepend_windows_path_entry("", entry), entry);
    }

    #[test]
    fn remove_windows_path_entry_removes_case_insensitively() {
        let existing = r"C:\Users\Alice\AppData\Local\nanoctl\;C:\Windows\System32;C:\Tools";
        let entry = r"c:\users\alice\appdata\local\nanoctl";
        assert_eq!(
            remove_windows_path_entry(existing, entry),
            r"C:\Windows\System32;C:\Tools"
        );
    }

    #[test]
    fn an_old_download_opens_the_newer_installed_app() {
        let version = |text: &str| semver::Version::parse(text).unwrap();
        let this = version("3.0.1-alpha.8");
        assert!(should_install(None, &this));
        assert!(should_install(Some(&version("3.0.1-alpha.7")), &this));
        assert!(!should_install(Some(&this), &this));
        assert!(!should_install(Some(&version("3.0.1")), &this));
    }

    #[test]
    fn resolve_sign_in_enabled_respects_precedence() {
        assert!(!resolve_sign_in_enabled(true, Some(true), Some(true)));
        assert!(!resolve_sign_in_enabled(false, Some(false), Some(true)));
        assert!(resolve_sign_in_enabled(false, Some(true), Some(false)));
        assert!(!resolve_sign_in_enabled(false, None, Some(false)));
        assert!(resolve_sign_in_enabled(false, None, Some(true)));
        assert!(resolve_sign_in_enabled(false, None, None));
    }

    #[test]
    fn resolve_auto_update_defaults_true_on_fresh_install_and_preserves_upgrade() {
        assert_eq!(
            resolve_auto_update(Some(false), Some(true), Some(true), true),
            Some(false)
        );
        assert_eq!(
            resolve_auto_update(Some(true), Some(false), Some(false), false),
            Some(true)
        );
        assert_eq!(
            resolve_auto_update(None, Some(false), Some(true), false),
            Some(false)
        );
        assert_eq!(resolve_auto_update(None, None, Some(false), false), None);
        assert_eq!(resolve_auto_update(None, None, Some(true), true), None);
        assert_eq!(resolve_auto_update(None, None, None, true), Some(true));
        assert_eq!(resolve_auto_update(None, None, None, false), None);
    }

    #[test]
    fn outside_install_root_detects_loose_and_installed_binaries() {
        let root = Path::new(r"C:\Users\Alice\AppData\Local\nanoctl");
        assert!(!is_outside_install_root(
            Path::new(r"C:\Users\Alice\AppData\Local\nanoctl\nanoctl.exe"),
            root
        ));
        assert!(!is_outside_install_root(
            Path::new(r"c:\users\alice\appdata\local\nanoctl\NANOCTL.EXE"),
            root
        ));
        assert!(is_outside_install_root(
            Path::new(r"C:\Users\Alice\Downloads\nanoctl-windows-x64 (1).exe"),
            root
        ));
        assert!(is_outside_install_root(
            Path::new(r"C:\Users\Alice\AppData\Local\nanoctl-other\nanoctl.exe"),
            root
        ));
        assert_eq!(
            format_install_command(Path::new(r"C:\Users\Alice\Downloads\nanoctl (1).exe")),
            r#""C:\Users\Alice\Downloads\nanoctl (1).exe" install"#
        );
    }

    #[test]
    fn program_files_exclude_logs_and_settings() {
        for name in [
            "nanoctl.exe",
            "NANOCTL.EXE",
            "run-agent.ps1",
            "nanoctl.installing.exe",
            "nanoctl.0123.previous.exe",
            "nanoctl.0123.failed.exe",
            "nanoctl-app.exe",
            "nanoctl-app.installing.exe",
            "nanoctl-app.0123.previous.exe",
        ] {
            assert!(is_program_file(name), "{name}");
        }
        for name in [
            "agent.log",
            "agent.log.1",
            "agent.ready",
            "nanoctl",
            "nanoctl-application.txt",
            "config.toml",
        ] {
            assert!(!is_program_file(name), "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn elevated_agent_only_starts_programs_from_program_files() {
        let root = install_root().unwrap();
        assert!(may_start_program(&root.join("nanoctl.exe")));
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("tailscale.exe");
        fs::write(&program, b"").unwrap();
        assert_eq!(may_start_program(&program), !is_elevated());
        assert!(windows_powershell().is_file());
    }

    #[test]
    fn parses_ready_marker() {
        let marker =
            parse_ready_marker("pid=1234\nversion=3.0.0-alpha.47\ntoken=abc123\n").unwrap();
        assert_eq!(
            marker,
            ReadyMarker {
                pid: 1234,
                token: "abc123".to_owned(),
                version: "3.0.0-alpha.47".to_owned(),
            }
        );
        assert!(parse_ready_marker("pid=1234\nversion=3.0.0\n").is_none());
    }

    #[test]
    fn post_exit_cleanup_script_escapes_single_quotes() {
        let script = render_post_exit_cleanup_script(
            4242,
            &[PathBuf::from(r"C:\Users\O'Brien\Downloads\nanoctl (1).exe")],
            &[PathBuf::from(r"C:\Users\O'Brien\AppData\Local\nanoctl")],
        );
        assert!(script.contains("Get-Process -Id 4242"));
        assert!(script.contains(r"'C:\Users\O''Brien\Downloads\nanoctl (1).exe'"));
        assert!(script.contains(r"'C:\Users\O''Brien\AppData\Local\nanoctl'"));
    }

    #[cfg(windows)]
    #[test]
    fn post_exit_cleanup_script_parses_as_powershell() {
        let script = render_post_exit_cleanup_script(
            4242,
            &[PathBuf::from(
                r"C:\Users\Alice\Downloads\nanoctl-windows-x64 (1).exe",
            )],
            &[PathBuf::from(r"C:\Users\Alice\AppData\Local\nanoctl")],
        );
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("cleanup.ps1");
        fs::write(&script_path, script).unwrap();
        let literal = powershell_single_quoted(&script_path.display().to_string());
        let check = format!(
            "$errors=$null; [void][System.Management.Automation.Language.Parser]::ParseFile({literal}, [ref]$null, [ref]$errors); if ($errors.Count) {{ exit 1 }}"
        );
        let status = std::process::Command::new(windows_powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn windows_access_denied_detector_matches_cim_errors() {
        assert!(is_windows_access_denied(
            "Unregister-ScheduledTask : Access is denied.\n+ FullyQualifiedErrorId : HRESULT 0x80070005,Unregister-ScheduledTask"
        ));
        assert!(is_windows_access_denied(
            "CategoryInfo : PermissionDenied: (MSFT_ScheduledTask)"
        ));
        assert!(is_windows_access_denied("HRESULT 0x80070005"));
        assert!(!is_windows_access_denied(
            "No mapping between account names"
        ));
    }
}
