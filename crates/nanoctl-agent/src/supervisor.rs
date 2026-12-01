use std::{future::Future, io::Read, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::{
    process::Command,
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const STABLE_RUN: Duration = Duration::from_secs(60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONSECUTIVE_CRASHES: u32 = 10;

#[derive(Clone, Copy, Debug)]
struct SupervisorPolicy {
    initial_backoff: Duration,
    max_backoff: Duration,
    stable_run: Duration,
    shutdown_timeout: Duration,
    kill_wait_timeout: Duration,
    max_consecutive_crashes: u32,
}

impl Default for SupervisorPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: INITIAL_BACKOFF,
            max_backoff: MAX_BACKOFF,
            stable_run: STABLE_RUN,
            shutdown_timeout: SHUTDOWN_TIMEOUT,
            kill_wait_timeout: KILL_WAIT_TIMEOUT,
            max_consecutive_crashes: MAX_CONSECUTIVE_CRASHES,
        }
    }
}

#[cfg(windows)]
pub(crate) async fn run(control: crate::service_control::ServiceControl) -> Result<()> {
    let mut interrupt = tokio::signal::windows::ctrl_c().context("cannot listen for Ctrl+C")?;
    let mut close =
        tokio::signal::windows::ctrl_close().context("cannot listen for console close")?;
    let mut command = Command::new(std::env::current_exe().context("cannot locate the agent")?);
    command
        .arg("--supervised-worker")
        .args(std::env::args_os().skip(1));
    supervise(command, async {
        tokio::select! {
            _ = interrupt.recv() => Ok("Ctrl+C"),
            _ = close.recv() => Ok("console close"),
            result = crate::service::wait_for_stop_request(&control) => result,
        }
    })
    .await
}

pub(crate) fn parent_shutdown() -> Result<oneshot::Receiver<()>> {
    let (shutdown, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("supervisor-shutdown".into())
        .spawn(move || {
            let _ = std::io::stdin().lock().read(&mut [0]);
            let _ = shutdown.send(());
        })
        .context("cannot watch the supervisor shutdown pipe")?;
    Ok(receiver)
}

async fn supervise(
    command: Command,
    stop: impl Future<Output = Result<&'static str>>,
) -> Result<()> {
    supervise_with_policy(command, stop, SupervisorPolicy::default()).await
}

async fn supervise_with_policy(
    mut command: Command,
    stop: impl Future<Output = Result<&'static str>>,
    policy: SupervisorPolicy,
) -> Result<()> {
    command.stdin(Stdio::piped()).kill_on_drop(true);
    tokio::pin!(stop);
    let mut backoff = policy.initial_backoff;
    let mut consecutive_crashes = 0_u32;
    loop {
        let mut worker = match command.spawn() {
            Ok(worker) => worker,
            Err(error) => {
                consecutive_crashes = consecutive_crashes.saturating_add(1);
                if consecutive_crashes >= policy.max_consecutive_crashes {
                    bail!(
                        "cannot start the agent worker after {consecutive_crashes} consecutive attempts: {error}"
                    );
                }
                tracing::warn!(
                    target: "nanoctl::status",
                    %error,
                    attempt = consecutive_crashes,
                    delay_seconds = backoff.as_secs(),
                    "Failed to start agent worker; retrying"
                );
                tokio::select! {
                    biased;
                    result = &mut stop => {
                        let reason = result.as_ref().copied().unwrap_or("stop monitor failed");
                        tracing::info!(reason, "agent worker restart canceled");
                        return result.map(|_| ());
                    }
                    _ = sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(policy.max_backoff);
                continue;
            }
        };
        let pipe = worker.stdin.take().context("missing agent shutdown pipe")?;
        let started = Instant::now();
        let status = tokio::select! {
            biased;
            result = &mut stop => {
                let reason = result.as_ref().copied().unwrap_or("stop monitor failed");
                drop(pipe);
                match timeout(policy.shutdown_timeout, worker.wait()).await {
                    Ok(wait_result) => {
                        let status = wait_result.context("cannot wait for the agent worker")?;
                        tracing::info!(%status, code = status.code(), reason, "agent worker stopped");
                    }
                    Err(_) => {
                        tracing::warn!(
                            target: "nanoctl::status",
                            reason,
                            "Agent worker did not stop in time; terminating it"
                        );
                        if let Err(error) = worker.start_kill() {
                            tracing::warn!(%error, reason, "agent worker kill request returned an error");
                        }
                        match timeout(policy.kill_wait_timeout, worker.wait()).await {
                            Ok(Ok(status)) => {
                                tracing::info!(%status, code = status.code(), reason, "agent worker terminated");
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(%error, reason, "cannot reap terminated agent worker");
                            }
                            Err(_) => {
                                tracing::warn!(
                                    target: "nanoctl::status",
                                    reason,
                                    "Terminated agent worker did not exit within grace window; continuing shutdown"
                                );
                            }
                        }
                    }
                }
                return result.map(|_| ());
            }
            status = worker.wait() => status.context("cannot wait for the agent worker")?,
        };
        if started.elapsed() >= policy.stable_run {
            backoff = policy.initial_backoff;
            consecutive_crashes = 0;
        }
        consecutive_crashes = consecutive_crashes.saturating_add(1);
        if consecutive_crashes >= policy.max_consecutive_crashes {
            tracing::error!(
                target: "nanoctl::status",
                %status,
                code = status.code(),
                consecutive_crashes,
                "Agent worker entered a crash loop; stopping supervisor"
            );
            bail!(
                "agent worker entered a crash loop after {consecutive_crashes} consecutive exits (last status: {status})"
            );
        }
        if consecutive_crashes == 1 {
            tracing::warn!(
                target: "nanoctl::status",
                %status,
                code = status.code(),
                delay_seconds = backoff.as_secs(),
                "Agent worker exited unexpectedly; restarting"
            );
        } else {
            tracing::warn!(
                %status,
                code = status.code(),
                consecutive_crashes,
                delay_seconds = backoff.as_secs(),
                "Agent worker exited unexpectedly; restarting"
            );
        }
        tokio::select! {
            biased;
            result = &mut stop => {
                let reason = result.as_ref().copied().unwrap_or("stop monitor failed");
                tracing::info!(%status, code = status.code(), reason, "agent worker restart canceled");
                return result.map(|_| ());
            }
            _ = sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(policy.max_backoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    const WORKER_LOG: &str = "NANOCTL_TEST_SUPERVISOR_LOG";
    const WORKER_MODE: &str = "NANOCTL_TEST_SUPERVISOR_MODE";
    const TEST_TIMEOUT: Duration = Duration::from_secs(15);

    fn worker_command(log: &Path, mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "supervisor::tests::worker_fixture"])
            .env(WORKER_LOG, log)
            .env(WORKER_MODE, mode)
            .stdout(Stdio::null());
        command
    }

    #[test]
    fn worker_fixture() {
        let Some(log) = std::env::var_os(WORKER_LOG) else {
            return;
        };
        let previous = fs::read_to_string(&log).unwrap_or_default();
        let started = format!("{previous}started\n");
        fs::write(&log, &started).unwrap();
        match std::env::var(WORKER_MODE).unwrap().as_str() {
            "fail-once" if previous.is_empty() => std::process::exit(7),
            "exit-zero-once" if previous.is_empty() => {}
            "always-crash" => std::process::exit(42),
            "ignore-shutdown" => loop {
                std::thread::sleep(Duration::from_secs(60));
            },
            _ => {
                parent_shutdown().unwrap().blocking_recv().unwrap();
                fs::write(&log, format!("{started}stopped\n")).unwrap();
            }
        }
    }

    async fn stop_after_worker_starts(log: &Path, mode: &str, marker: &str) {
        timeout(
            TEST_TIMEOUT,
            supervise(worker_command(log, mode), async {
                while fs::read_to_string(log).as_deref().ok() != Some(marker) {
                    sleep(Duration::from_millis(10)).await;
                }
                Ok("stop request")
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            format!("{marker}stopped\n")
        );
    }

    #[tokio::test]
    async fn abnormal_worker_exit_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let started = Instant::now();
        stop_after_worker_starts(&log, "fail-once", "started\nstarted\n").await;
        assert!(started.elapsed() >= INITIAL_BACKOFF);
    }

    #[tokio::test]
    async fn unexpected_exit_zero_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        stop_after_worker_starts(&log, "exit-zero-once", "started\nstarted\n").await;
    }

    #[tokio::test]
    async fn requested_shutdown_waits_for_worker_to_exit_without_restarting() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        stop_after_worker_starts(&log, "wait-for-parent", "started\n").await;
    }

    #[tokio::test]
    async fn rapid_crash_loop_trips_circuit_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let policy = SupervisorPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(40),
            stable_run: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(5),
            kill_wait_timeout: Duration::from_secs(2),
            max_consecutive_crashes: 3,
        };
        let result = timeout(
            TEST_TIMEOUT,
            supervise_with_policy(
                worker_command(&log, "always-crash"),
                std::future::pending(),
                policy,
            ),
        )
        .await
        .expect("crash-loop breaker should trip promptly");
        let error = result.expect_err("crash loop must return an error");
        assert!(error.to_string().contains("crash loop"));
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "started\nstarted\nstarted\n"
        );
    }

    #[tokio::test]
    async fn hung_worker_is_force_terminated_after_shutdown_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let policy = SupervisorPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(40),
            stable_run: Duration::from_secs(60),
            shutdown_timeout: Duration::from_millis(150),
            kill_wait_timeout: Duration::from_secs(5),
            max_consecutive_crashes: 3,
        };
        timeout(
            TEST_TIMEOUT,
            supervise_with_policy(
                worker_command(&log, "ignore-shutdown"),
                async {
                    while fs::read_to_string(&log).as_deref().ok() != Some("started\n") {
                        sleep(Duration::from_millis(10)).await;
                    }
                    Ok("stop request")
                },
                policy,
            ),
        )
        .await
        .expect("supervisor should force-kill hung worker within timeout")
        .expect("forced shutdown should return Ok");
        assert_eq!(fs::read_to_string(&log).unwrap(), "started\n");
    }

    #[tokio::test]
    async fn stop_during_restart_backoff_exits_without_respawning() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let policy = SupervisorPolicy {
            initial_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(30),
            stable_run: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(5),
            kill_wait_timeout: Duration::from_secs(2),
            max_consecutive_crashes: 5,
        };
        let started = Instant::now();
        timeout(
            TEST_TIMEOUT,
            supervise_with_policy(
                worker_command(&log, "always-crash"),
                async {
                    while fs::read_to_string(&log).as_deref().ok() != Some("started\n") {
                        sleep(Duration::from_millis(10)).await;
                    }
                    // Give the worker a moment to exit and enter the 30s backoff sleep.
                    sleep(Duration::from_millis(50)).await;
                    Ok("stop request")
                },
                policy,
            ),
        )
        .await
        .expect("stop should cancel backoff promptly")
        .expect("canceled backoff should return Ok");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(fs::read_to_string(&log).unwrap(), "started\n");
    }
}
