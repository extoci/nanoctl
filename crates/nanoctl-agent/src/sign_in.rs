//! Lab: control the PC while nobody is signed in, such as after a restart.
//!
//! The normal agent runs as the user, so it cannot exist before that user signs in. A small Windows
//! service fills the gap. While the screen shows the sign-in page, it starts a second agent there.
//! That one leaves as soon as somebody signs in, and the normal agent takes the port over.
//!
//! The service runs as the system, so it takes nothing from files a normal program could change: it
//! is the installed program with its own copy of the settings, both in Program Files.
use std::{
    fs,
    os::windows::{ffi::OsStrExt, io::AsRawHandle, io::FromRawHandle, io::OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicIsize, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::{
    Foundation::{ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, HANDLE},
    Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS,
        TokenPrimary, TokenSessionId,
    },
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        RemoteDesktop::{
            ProcessIdToSessionId, WTSFreeMemory, WTSGetActiveConsoleSessionId,
            WTSQuerySessionInformationW, WTSUserName,
        },
        Services::*,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessAsUserW, GetCurrentProcess,
            GetCurrentProcessId, OpenProcessToken, PROCESS_INFORMATION, ResumeThread, STARTUPINFOW,
            TerminateProcess, WaitForSingleObject,
        },
    },
};

use crate::config::AgentConfig;

pub(crate) const SERVICE: &str = "nanoctl-sign-in";
const TITLE: &str = "nanoctl at the sign-in screen";
/// The `DELETE` access right.
const DELETE: u32 = 0x0001_0000;
const CHECK: Duration = Duration::from_millis(500);
/// How long the agent gets to say goodbye to its viewer after somebody signed in.
const GOODBYE: Duration = Duration::from_secs(5);

static STOP: AtomicBool = AtomicBool::new(false);
static HERE: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicIsize = AtomicIsize::new(0);

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn check(result: i32, what: &'static str) -> Result<()> {
    if result == 0 {
        return Err(std::io::Error::last_os_error()).context(what);
    }
    Ok(())
}

/// The settings the service uses. Only administrators can change this copy.
fn settings_path() -> Result<PathBuf> {
    Ok(crate::windows_install::install_root()?.join("sign-in.toml"))
}

/// What the service and its agent report. Everybody can read it, only administrators can change it.
fn log_path() -> Result<PathBuf> {
    Ok(crate::windows_install::install_root()?.join("sign-in.log"))
}

/// Somebody can type at the sign-in screen, but there is no desktop, sound or clipboard to share.
fn settings(config: &AgentConfig) -> AgentConfig {
    let mut config = config.clone();
    config.features.clipboard = false;
    config.features.system_audio = false;
    config.tailnet.serve_loopback = false;
    config.tailnet.tailscale_cli = None;
    config.service.auto_update = Some(false);
    config
}

/// Matches the service to the Lab. The agent calls this whenever it starts, so turning the Lab on or
/// off needs nothing else, and an update that resets Labs also removes the service.
pub(crate) async fn follow_lab(config: AgentConfig) {
    let wanted = crate::labs::active().contains(crate::labs::SIGN_IN);
    if wanted && let Some(false) = tailscale_stays(&config).await {
        tracing::warn!(target: "nanoctl::status", "Tailscale stops when nobody is signed in. Turn on \"Run unattended\" in its menu to use the sign-in screen Lab");
    }
    let result =
        tokio::task::spawn_blocking(move || if wanted { install(&config) } else { remove() })
            .await
            .unwrap_or_else(|error| Err(error.into()));
    match result {
        Ok(()) if wanted => tracing::info!("The sign-in screen Lab is ready"),
        Ok(()) => {}
        Err(error) => tracing::warn!("The sign-in screen Lab could not be set up: {error:#}"),
    }
}

/// Whether Tailscale keeps running while nobody is signed in.
async fn tailscale_stays(config: &AgentConfig) -> Option<bool> {
    let tailscale = crate::tailnet::CliTailnet::discover(&config.tailnet).ok()?;
    tailscale.command(&["debug", "prefs"]).await.ok()?["ForceDaemon"].as_bool()
}

/// A handle from the service manager.
struct Service(SC_HANDLE);

impl Drop for Service {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

impl Service {
    fn new(handle: SC_HANDLE, what: &'static str) -> Result<Self> {
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context(what);
        }
        Ok(Self(handle))
    }

    fn manager(access: u32) -> Result<Self> {
        Self::new(
            unsafe { OpenSCManagerW(null(), null(), access) },
            "cannot reach the Windows service manager",
        )
    }

    /// `None` when it is not installed.
    fn open(manager: &Self, access: u32) -> Result<Option<Self>> {
        let handle = unsafe { OpenServiceW(manager.0, wide(SERVICE).as_ptr(), access) };
        if handle.is_null()
            && std::io::Error::last_os_error().raw_os_error()
                == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32)
        {
            return Ok(None);
        }
        Self::new(handle, "cannot open the sign-in service").map(Some)
    }
}

fn install(config: &AgentConfig) -> Result<()> {
    let program = std::env::current_exe()?;
    ensure!(
        crate::windows_install::may_start_program(&program),
        "it needs the installed nanoctl, not a copy started by hand"
    );
    fs::write(settings_path()?, toml::to_string_pretty(&settings(config))?)?;
    let manager = Service::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let command = wide(format!(
        "\"{}\" --log-file \"{}\" sign-in-service",
        program.display(),
        log_path()?.display()
    ));
    let service = match Service::open(&manager, SERVICE_START)? {
        Some(service) => service,
        None => Service::new(
            unsafe {
                CreateServiceW(
                    manager.0,
                    wide(SERVICE).as_ptr(),
                    wide(TITLE).as_ptr(),
                    SERVICE_START,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(), // As the system, the only account that reaches the sign-in screen.
                    null(),
                )
            },
            "cannot add the sign-in service",
        )?,
    };
    if unsafe { StartServiceW(service.0, 0, null()) } == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
            return Err(error).context("cannot start the sign-in service");
        }
    }
    Ok(())
}

/// Takes the service away, if there is one.
pub(crate) fn remove() -> Result<()> {
    let manager = Service::manager(SC_MANAGER_CONNECT)?;
    let Some(service) = Service::open(&manager, SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE)?
    else {
        return Ok(());
    };
    stop(&service);
    check(
        unsafe { DeleteService(service.0) },
        "cannot remove the sign-in service",
    )?;
    let _ = fs::remove_file(settings_path()?);
    let _ = fs::remove_file(log_path()?);
    Ok(())
}

/// Stops the service so its program can be replaced. The next start of the agent brings it back.
pub(crate) fn pause() -> Result<()> {
    let manager = Service::manager(SC_MANAGER_CONNECT)?;
    if let Some(service) = Service::open(&manager, SERVICE_STOP | SERVICE_QUERY_STATUS)? {
        stop(&service);
    }
    Ok(())
}

fn stop(service: &Service) {
    let mut status = unsafe { std::mem::zeroed::<SERVICE_STATUS>() };
    unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
    let started = Instant::now();
    while started.elapsed() < GOODBYE * 2
        && unsafe { QueryServiceStatus(service.0, &mut status) } != 0
        && status.dwCurrentState != SERVICE_STOPPED
    {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `nanoctl sign-in-service`, which Windows starts with the computer.
pub(crate) fn run_service() -> Result<()> {
    let mut name = wide(SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    check(
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) },
        "only Windows can start this command",
    )
}

fn report(state: u32) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    let handle = STATUS.load(Ordering::Acquire) as SERVICE_STATUS_HANDLE;
    unsafe { SetServiceStatus(handle, &status) };
}

unsafe extern "system" fn control(
    control: u32,
    _: u32,
    _: *mut std::ffi::c_void,
    _: *mut std::ffi::c_void,
) -> u32 {
    if matches!(control, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        STOP.store(true, Ordering::Release);
    }
    0
}

unsafe extern "system" fn service_main(_: u32, _: *mut windows_sys::core::PWSTR) {
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(wide(SERVICE).as_ptr(), Some(control), null()) };
    STATUS.store(handle as isize, Ordering::Release);
    report(SERVICE_RUNNING);
    watch();
    report(SERVICE_STOPPED);
}

fn watch() {
    let mut agent: Option<(u32, Agent)> = None;
    let mut retry = (Instant::now(), CHECK);
    while !STOP.load(Ordering::Acquire) {
        let session = signed_out_screen();
        // One that ended by itself, or that belongs to a screen nobody sees anymore.
        if agent
            .as_ref()
            .is_some_and(|(old, agent)| !agent.is_running() || session != Some(*old))
        {
            let (_, old) = agent.take().unwrap();
            old.finish();
        }
        if let (Some(session), None) = (session, &agent)
            && Instant::now() >= retry.0
        {
            match Agent::start(session) {
                Ok(started) => {
                    tracing::info!(session, "nobody is signed in, started the agent");
                    agent = Some((session, started));
                }
                Err(error) => tracing::warn!("cannot start at the sign-in screen: {error:#}"),
            }
            // It should run until somebody signs in. Start a failing one less and less often.
            retry = (
                Instant::now() + retry.1,
                (retry.1 * 2).min(Duration::from_secs(60)),
            );
        }
        if session.is_none() {
            retry = (Instant::now(), CHECK);
        }
        std::thread::sleep(CHECK);
    }
}

/// The session on the PC's own screen, if nobody is signed in to it.
fn signed_out_screen() -> Option<u32> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    // 0xffffffff while Windows switches from one session to another.
    (session != u32::MAX && session != 0 && is_signed_out(session)).then_some(session)
}

fn is_signed_out(session: u32) -> bool {
    let mut name = null_mut();
    let mut bytes = 0;
    if unsafe {
        WTSQuerySessionInformationW(null_mut(), session, WTSUserName, &mut name, &mut bytes)
    } == 0
    {
        return false;
    }
    let empty = name.is_null() || unsafe { *name } == 0;
    unsafe { WTSFreeMemory(name.cast()) };
    empty
}

struct Agent {
    process: OwnedHandle,
    /// Windows ends the agent when this closes, even if the service crashes.
    _job: OwnedHandle,
}

impl Agent {
    /// Starts the agent on the sign-in screen, with the rights of this service.
    fn start(session: u32) -> Result<Self> {
        unsafe {
            let job = CreateJobObjectW(null(), null());
            ensure!(!job.is_null(), "cannot create a job");
            let job = OwnedHandle::from_raw_handle(job);
            let mut limits = std::mem::zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            check(
                SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                ),
                "cannot set up the job",
            )?;

            let mut own: HANDLE = null_mut();
            check(
                OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own),
                "cannot read the service's rights",
            )?;
            let own = OwnedHandle::from_raw_handle(own);
            let mut token: HANDLE = null_mut();
            check(
                DuplicateTokenEx(
                    own.as_raw_handle(),
                    TOKEN_ALL_ACCESS,
                    null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut token,
                ),
                "cannot copy the service's rights",
            )?;
            let token = OwnedHandle::from_raw_handle(token);
            check(
                SetTokenInformation(
                    token.as_raw_handle(),
                    TokenSessionId,
                    (&raw const session).cast(),
                    size_of_val(&session) as u32,
                ),
                "cannot move to the sign-in screen",
            )?;

            let program = std::env::current_exe()?;
            let mut command = wide(format!(
                "\"{}\" --config \"{}\" --log-file \"{}\" sign-in-agent",
                program.display(),
                settings_path()?.display(),
                log_path()?.display()
            ));
            // The sign-in page is on a desktop of its own.
            let mut desktop = wide("winsta0\\Winlogon");
            let mut startup = std::mem::zeroed::<STARTUPINFOW>();
            startup.cb = size_of::<STARTUPINFOW>() as u32;
            startup.lpDesktop = desktop.as_mut_ptr();
            let folder = wide(program.parent().unwrap_or(Path::new(r"C:\")));
            let mut process = std::mem::zeroed::<PROCESS_INFORMATION>();
            check(
                CreateProcessAsUserW(
                    token.as_raw_handle(),
                    wide(&program).as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    CREATE_NO_WINDOW | CREATE_SUSPENDED,
                    null(),
                    folder.as_ptr(),
                    &startup,
                    &mut process,
                ),
                "cannot start on the sign-in screen",
            )?;
            let thread = OwnedHandle::from_raw_handle(process.hThread);
            let process = OwnedHandle::from_raw_handle(process.hProcess);
            if let Err(error) = check(
                AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()),
                "cannot tie the agent to the service",
            ) {
                TerminateProcess(process.as_raw_handle(), 1);
                return Err(error);
            }
            ResumeThread(thread.as_raw_handle());
            Ok(Self { process, _job: job })
        }
    }

    fn is_running(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) != 0 }
    }

    /// It notices by itself that somebody signed in. Dropping it ends one that did not.
    fn finish(self) {
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), GOODBYE.as_millis() as u32) };
    }
}

/// Whether this process is the one on the sign-in screen, which has no taskbar.
pub(crate) fn runs_here() -> bool {
    HERE.load(Ordering::Relaxed)
}

/// `nanoctl sign-in-agent`, which the service starts on the sign-in screen.
pub(crate) async fn run_agent(config: AgentConfig) -> Result<()> {
    HERE.store(true, Ordering::Relaxed);
    let mut session = 0;
    check(
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) },
        "cannot find the screen this runs on",
    )?;
    crate::service::run_until(settings(&config), None, None, async {
        loop {
            tokio::time::sleep(CHECK).await;
            if !is_signed_out(session) {
                return Ok("somebody signed in");
            }
        }
    })
    .await
}
