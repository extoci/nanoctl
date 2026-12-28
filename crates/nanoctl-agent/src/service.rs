use crate::{config::AgentConfig, service_control::ServiceControl};
use anyhow::{Context, Result};
use std::{future::Future, path::PathBuf};

pub async fn run(
    config: AgentConfig,
    control: ServiceControl,
    ready_file: Option<PathBuf>,
    ready_token: Option<String>,
    log_file: Option<PathBuf>,
) -> Result<()> {
    run_until(config, ready_file, ready_token, log_file, async {
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("cannot listen for Ctrl+C").map(|()| "Ctrl+C"),
            result = wait_for_stop_request(&control) => result,
        }
    })
    .await
}

pub(crate) async fn wait_for_stop_request(control: &ServiceControl) -> Result<&'static str> {
    control.wait_for_stop_request().await?;
    Ok("stop request")
}

#[cfg(windows)]
pub(crate) async fn run_worker(config: AgentConfig) -> Result<()> {
    let mut interrupt = tokio::signal::windows::ctrl_c().context("cannot listen for Ctrl+C")?;
    let parent = crate::supervisor::parent_shutdown()?;
    run_until(config, None, None, None, async {
        tokio::select! {
            _ = interrupt.recv() => Ok("Ctrl+C"),
            result = parent => result.context("supervisor shutdown pipe stopped").map(|()| "supervisor"),
        }
    })
    .await
}

async fn run_until(
    config: AgentConfig,
    ready_file: Option<PathBuf>,
    ready_token: Option<String>,
    log_file: Option<PathBuf>,
    shutdown_requested: impl Future<Output = Result<&'static str>>,
) -> Result<()> {
    #[cfg(all(windows, feature = "media"))]
    let _tray = crate::tray::start();
    let state =
        crate::server::ServerState::new(config.clone(), crate::tailnet::real(&config.tailnet));
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    if ready_file.is_some() && config.service.auto_update == Some(true) {
        spawn_background_update(
            log_file,
            config.service.update_channel,
            shutdown.subscribe(),
        );
    }
    #[cfg(all(feature = "media", target_os = "macos"))]
    crate::media::prewarm_capture_display_lookup();
    let recorder = tokio::spawn(crate::recording::follow(
        config.clone(),
        crate::tailnet::real(&config.tailnet),
        receiver.clone(),
    ));
    let server = tokio::spawn(crate::server::serve(state.clone(), receiver));
    #[cfg(feature = "media")]
    {
        let encoder = config.quality.encoder;
        tokio::task::spawn_blocking(move || {
            crate::media::ensure_codecs_probed(encoder);
            if let Err(error) = crate::media::cached_encoder_probe(encoder) {
                tracing::debug!(%error, "startup H.264 encoder probe unavailable");
            }
        });
    }
    let _ready = ready_file
        .map(|path| ReadyFile::create(path, ready_token.as_deref()))
        .transpose()?;
    crate::service_control::confirm_restart()?;
    let result = shutdown_requested.await;
    if let Ok(reason) = &result {
        tracing::info!(target: "nanoctl::status", reason, "Agent shutting down");
    }
    shutdown.send_replace(true);
    state.stop().await;
    let server_result = server.await;
    recorder.abort();
    crate::flight_recorder::shutdown();
    result?;
    server_result??;
    Ok(())
}

fn spawn_background_update(
    log_file: Option<PathBuf>,
    update_channel: Option<crate::config::UpdateChannel>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(run_background_update_when_due(
        shutdown,
        std::time::Duration::from_secs(3),
        move || async move {
            // Wi-Fi may still be connecting when Windows starts the sign-in task.
            if let Err(error) =
                crate::self_update::run_background_update(log_file.clone(), update_channel).await
            {
                tracing::warn!(%error, "Startup update failed, retrying in one minute");
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                return crate::self_update::run_background_update(log_file, update_channel).await;
            }
            Ok(())
        },
    ));
}

async fn run_background_update_when_due<F>(
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    delay: std::time::Duration,
    update: impl FnOnce() -> F,
) where
    F: Future<Output = Result<()>>,
{
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = shutdown.changed() => return,
    }
    tokio::select! {
        result = update() => {
            if let Err(error) = result {
                tracing::error!(target: "nanoctl::status", %error, "nanoctl background auto-update failed");
            }
        }
        _ = shutdown.changed() => {}
    }
}

struct ReadyFile {
    path: PathBuf,
}

impl ReadyFile {
    fn create(path: PathBuf, token: Option<&str>) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("cannot create readiness directory {}", parent.display())
            })?;
        }
        if token.is_some_and(|value| value.contains('\r') || value.contains('\n')) {
            anyhow::bail!("readiness token cannot contain a newline");
        }
        let token_line = token.map_or_else(String::new, |value| format!("token={value}\n"));
        std::fs::write(
            &path,
            format!(
                "pid={}\nversion={}\n{}",
                std::process::id(),
                env!("CARGO_PKG_VERSION"),
                token_line
            ),
        )
        .with_context(|| format!("cannot write readiness marker {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for ReadyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(feature = "media")]
pub(crate) fn spawn_media_udp(
    session: &crate::udp_transport::UdpHostSession,
    config: &AgentConfig,
) -> crate::media::VideoPipeline {
    crate::media::spawn_video(
        session.video_stream(),
        session.keyframe_requests(),
        session.link_feedback(),
        session.video_network_sender(),
        session.viewer_limits(),
        session.display_selection(),
        session.display_selection_feedback_sender(),
        session.connection_state(),
        crate::media::VideoQuality {
            max_bitrate_kbps: config.quality.max_bitrate_kbps,
            max_fps: crate::media::effective_max_fps(config.quality.max_fps),
            max_width: config.quality.max_width,
            max_height: config.quality.max_height,
            latency_mode: config.quality.latency_mode,
            // An automatic AV1 offer only permits hardware. A failed GPU must not
            // silently move an ordinary Auto session onto the CPU.
            encoder_preference: if session.video_codec() == crate::codec::VideoCodec::Av1
                && !session.allow_software_av1
            {
                crate::config::EncoderPreference::Hardware
            } else {
                config.quality.encoder
            },
            codec: session.video_codec(),
            h264_high: session.h264_high(),
            h264_cabac: session.h264_cabac(),
        },
    )
}

#[cfg(test)]
mod readiness_tests {
    use super::{ReadyFile, run_background_update_when_due};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn background_update_cancels_during_initial_delay() {
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let update_started = started.clone();
        let task = tokio::spawn(run_background_update_when_due(
            receiver,
            Duration::from_secs(3600),
            move || {
                update_started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { anyhow::Ok(()) }
            },
        ));
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("background update should stop promptly")
            .unwrap();
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn background_update_cancels_while_downloading() {
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(run_background_update_when_due(
            receiver,
            Duration::ZERO,
            move || async move {
                started_tx.send(()).unwrap();
                std::future::pending::<anyhow::Result<()>>().await
            },
        ));
        tokio::time::timeout(Duration::from_millis(500), started_rx)
            .await
            .expect("background update should start")
            .unwrap();
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("background update should stop promptly")
            .unwrap();
    }

    #[test]
    fn readiness_marker_is_transaction_bound_and_removed() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "nanoctl-ready-{}-{unique}.marker",
            std::process::id()
        ));
        let marker = ReadyFile::create(path.clone(), Some("transaction-123"))
            .expect("readiness marker should be writable");
        let contents = std::fs::read_to_string(&path).expect("readiness marker should be readable");
        assert!(contents.contains("pid="));
        assert!(contents.contains("version="));
        assert!(contents.contains("token=transaction-123"));
        drop(marker);
        assert!(!path.exists());
    }
}
