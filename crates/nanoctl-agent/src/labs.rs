//! Host-only Elements. Read the applied selection once, before the agent starts.
//!
//! Adding one? Follow "Add an Element" in docs/OPERATIONS.md. It includes what to log.
use std::{
    collections::BTreeSet,
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
    sync::OnceLock,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

mod menu;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const NOTICE: &str = "Labs has been reset after the update. Labs Elements are experimental and not meant for real world use. If an Element was beneficial, it has shipped in the base program.";

struct Element {
    id: &'static str,
    title: &'static str,
    description: &'static str,
    tradeoff: &'static str,
    conflicts: &'static [&'static str],
}

#[cfg(all(windows, feature = "media"))]
pub(crate) const AV2: &str = "av2-vulkan";

#[cfg(all(windows, feature = "media"))]
pub(crate) const NVENC_AV1: &str = "nvenc-av1";

#[cfg(all(windows, feature = "media"))]
pub(crate) const NVENC_EVENTS: &str = "nvenc-events";

#[cfg(all(windows, feature = "media"))]
pub(crate) const TARGET_QUALITY: &str = "target-quality";

#[cfg(all(windows, feature = "media"))]
pub(crate) const GENERATED_FRAMES: &str = "generated-frames";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_SPLIT_COPY: &str = "dxgi-split-copy";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_DAMAGE_COPY: &str = "dxgi-damage-copy";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_MAPPED_READBACK: &str = "dxgi-mapped-readback";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DUALSENSE: &str = "dualsense";

#[cfg(all(windows, feature = "media"))]
pub(crate) const CAPTURE_ON_DEMAND: &str = "capture-on-demand";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DISPLAY_SYNC: &str = "display-sync";

#[cfg(all(windows, feature = "media"))]
pub(crate) const FULL_COLOR: &str = "full-color";

#[cfg(feature = "media")]
pub(crate) const LAN_FRAME_CREDIT: &str = "lan-frame-credit";

#[cfg(feature = "media")]
pub(crate) const CLIPBOARD: &str = "advanced-clipboard";

#[cfg(feature = "media")]
pub(crate) const DRAW_AT_ONCE: &str = "draw-at-once";

#[cfg(feature = "web-viewer")]
pub(crate) const WEB_VIEWER: &str = "web-viewer";

#[cfg(all(windows, feature = "media"))]
pub(crate) const SIGN_IN: &str = "sign-in-screen";

// Register each Element here. Select its implementation during setup,
// before entering frame, packet, or input processing loops.
static ELEMENTS: &[Element] = &[
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: SIGN_IN,
        title: "Sign in to Windows from afar",
        description: "Reach this PC after a restart, before anybody has signed in. Turn on “Run unattended” in the Tailscale menu on this PC first.",
        tradeoff: "Adds a Windows service with system rights that runs while nobody is signed in. People who can control this PC can then type at its sign-in screen. Turning this off or updating removes the service. The lock screen still does not work.",
        conflicts: &[],
    },
    #[cfg(feature = "web-viewer")]
    Element {
        id: WEB_VIEWER,
        title: "Open the desktop in a browser",
        description: "Open /viewer at the host HTTPS address on your tailnet. Use a browser with WebTransport and WebCodecs.",
        tradeoff: "Connecting replaces the current session. Clipboard transfers are text only. The host can try a direct path outside Tailscale unless disabled in config.toml.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: CLIPBOARD,
        title: "Advanced clipboard sharing",
        description: "Copy and paste pictures and screenshots, not only text. Needs the Mac or Windows app on this version or later.",
        tradeoff: "Pasting a large picture waits until it has arrived.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: DRAW_AT_ONCE,
        title: "Draw each frame as soon as it arrives",
        description: "The Mac app draws a frame right after decoding it instead of waiting for its screen to refresh. This can take up to one refresh off the delay. Needs the Mac app on this version or later.",
        tradeoff: "Helps in games, not while the cursor moves on the desktop. Redraws the window more often, which costs the Mac a little more power.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: LAN_FRAME_CREDIT,
        title: "Send large frames sooner on fast local networks",
        description: "Send a whole video frame at once instead of spreading it out, while the viewer is close by and nothing gets lost. Takes effect above roughly 20 Mbps.",
        tradeoff: "Larger bursts can fill a slow Wi-Fi queue and delay other traffic.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: CAPTURE_ON_DEMAND,
        title: "Capture only the frames that get sent",
        description: "Wait for the next frame to be due before copying the screen, so games above the stream's frame rate lose less GPU time.",
        tradeoff: "A frame can go out up to 1 ms later. Games at or below the stream's frame rate gain nothing.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DISPLAY_SYNC,
        title: "Time frames to the viewer’s screen",
        description: "Send each frame so it arrives shortly before the viewer’s screen refreshes. This can reduce stutter and delay. Needs the Mac app on this version or later.",
        tradeoff: "Uneven networks leave less to gain. The timing adjusts for a few seconds after a stream starts.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: FULL_COLOR,
        title: "Sharper colored text (4:4:4)",
        description: "Send the color of every pixel, so small colored text and thin lines stay crisp. Needs an NVIDIA GPU here and the Mac app. Choose HEVC in the viewer.",
        tradeoff: "Uses more of the bitrate for color, so fast games can look worse. Encoding and decoding take longer.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: AV2,
        title: "Stream AV2 with Vulkan",
        description: "Adds AV2 Lab to Video format in the Mac and Windows app. Choose it there. Nothing else uses it. Needs a Vulkan GPU on this PC.",
        tradeoff: "The stream can take several seconds to start. Encoding competes with games for GPU time, and the viewer decodes on its CPU.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: TARGET_QUALITY,
        title: "Send only what the picture needs",
        description: "Aim for a sharp picture instead of filling the bitrate. Busy scenes can still use all of it. Easy ones send less, so their frames arrive sooner. Needs an NVIDIA GPU here.",
        tradeoff: "Still pictures and text can be slightly softer. After a calm scene, the first seconds of a busy one can be too, while the bitrate climbs.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: NVENC_AV1,
        title: "Clearer motion with NVIDIA AV1",
        description: "Spend more of each frame’s bitrate where compression is visible. Select AV1 on the viewer and use an NVIDIA GPU with AV1 encoding.",
        tradeoff: "Uses more GPU time and memory. Run nanoctl bench av1 to compare both modes on this PC.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: NVENC_EVENTS,
        title: "Sleep while NVIDIA encodes AV1",
        description: "Let the driver wake the encoder thread when each frame is ready. Compare CPU use with nanoctl bench av1 --events.",
        tradeoff: "Waking the thread can delay a frame on busy PCs. Requires NVIDIA asynchronous encoding support.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: GENERATED_FRAMES,
        title: "Stream frames made by frame generation",
        description: "Keep an invisible one-pixel window above the game, so Windows shows every frame to the capture.",
        tradeoff: "While someone watches, the monitor on this computer can lag one more frame and lose G-Sync. Exclusive full screen is not affected.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DUALSENSE,
        title: "Experimental: advanced DualSense support",
        description: "Games see a real DualSense, with adaptive triggers and haptics. First install USBip 0.9.8.1 from github.com/vadimgrn/usbip-win2 on this PC and restart it. Without it, games keep seeing a DualShock 4.",
        tradeoff: "USBip is a third-party driver, and older versions have crashed Windows. Sound that a game plays through the controller's own speaker is lost.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DXGI_MAPPED_READBACK,
        title: "Read full desktop frames directly",
        description: "Read CPU pixels from the Windows capture buffer without first copying the entire screen.",
        tradeoff: "Can use more staging memory. Some drivers are slower when reading mapped textures.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DXGI_SPLIT_COPY,
        title: "Copy separate screen updates on the GPU",
        description: "Copy up to four changed regions instead of the area between them.",
        tradeoff: "Extra commands take GPU time. Missed driver updates can leave stale pixels.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DXGI_DAMAGE_COPY,
        title: "Partial GPU copies for Windows capture",
        description: "Copy the area that changed when reusing GPU textures.",
        tradeoff: "May leave stale pixels if the driver misses an update. Full-screen motion can still require a full copy.",
        conflicts: &[],
    },
];

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Show applied and pending Elements.
    List,
    /// Stage one or more Elements.
    Enable {
        #[arg(required = true)]
        elements: Vec<String>,
    },
    /// Stage removal of one or more Elements.
    Disable {
        #[arg(required = true)]
        elements: Vec<String>,
    },
    /// Stage removal of all Elements.
    Reset {
        /// Apply the reset now.
        #[arg(long)]
        apply: bool,
    },
    /// Apply pending changes and restart the running agent once.
    Apply,
    #[command(hide = true)]
    FinishUpdate,
}

type Selection = BTreeSet<String>;

#[derive(Default, Serialize, Deserialize)]
struct State {
    version: String,
    applied: Selection,
    pending: Selection,
    #[serde(default)]
    show_notice: bool,
}

impl State {
    fn load(path: &Path) -> Result<Self> {
        let contents = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut state: Self = toml::from_str(&contents).context("cannot read labs.toml")?;
        if state.version != VERSION {
            return Ok(Self {
                show_notice: state.show_notice
                    || !state.applied.is_empty()
                    || !state.pending.is_empty(),
                ..Self::default()
            });
        }
        // Local builds can remove Elements without changing the release version.
        let known = |id: &String| ELEMENTS.iter().any(|e| e.id == id);
        state.applied.retain(known);
        state.pending.retain(known);
        Ok(state)
    }

    fn save(&mut self, path: &Path) -> Result<()> {
        self.version = VERSION.into();
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        file.write_all(toml::to_string(self)?.as_bytes())?;
        file.persist(path)?;
        Ok(())
    }
}

fn set(selection: &mut Selection, id: &str, enabled: bool) -> Result<()> {
    let Some(element) = ELEMENTS.iter().find(|e| e.id == id) else {
        bail!("Unknown Element '{id}'. Run `nanoctl labs list`.");
    };
    if enabled {
        for &other in element.conflicts {
            ensure!(!selection.contains(other), "Conflicts with {other}");
        }
        selection.insert(id.into());
    } else {
        selection.remove(id);
    }
    Ok(())
}

fn validate(selection: &Selection) -> Result<()> {
    let mut checked = Selection::new();
    for id in selection {
        set(&mut checked, id, true)?;
    }
    Ok(())
}

static ACTIVE: OnceLock<Selection> = OnceLock::new();

pub fn init() -> Result<()> {
    if ELEMENTS.is_empty() {
        return Ok(());
    }
    let state =
        State::load(&crate::config::AgentConfig::default_path()?.with_file_name("labs.toml"))?;
    validate(&state.applied)?;
    let _ = ACTIVE.set(state.applied);
    Ok(())
}

pub fn active() -> &'static Selection {
    ACTIVE.get_or_init(Selection::new)
}

fn status(state: &State, id: &str) -> &'static str {
    match (state.applied.contains(id), state.pending.contains(id)) {
        (true, true) => "On",
        (false, false) => "Off",
        (true, false) => "On -> Off",
        (false, true) => "Off -> On",
    }
}

fn state_path() -> Result<std::path::PathBuf> {
    Ok(crate::config::AgentConfig::default_path()?.with_file_name("labs.toml"))
}

/// The Elements for the settings screen, with the ones that are switched on.
pub fn list() -> Result<Vec<crate::setup_protocol::Lab>> {
    list_at(&state_path()?)
}

fn list_at(path: &Path) -> Result<Vec<crate::setup_protocol::Lab>> {
    let state = State::load(path)?;
    Ok(ELEMENTS
        .iter()
        .map(|e| crate::setup_protocol::Lab {
            id: e.id.into(),
            title: e.title.into(),
            description: e.description.into(),
            tradeoff: e.tradeoff.into(),
            on: state.applied.contains(e.id),
        })
        .collect())
}

/// Replace the selection and restart the host if it is running.
pub async fn choose(ids: &[String]) -> Result<()> {
    let path = state_path()?;
    fs::create_dir_all(path.parent().unwrap())?;
    let mut state = chosen(&path, ids)?;
    crate::service_control::apply_and_restart(|| state.save(&path)).await?;
    Ok(())
}

fn chosen(path: &Path, ids: &[String]) -> Result<State> {
    let mut state = State::load(path)?;
    let mut selection = Selection::new();
    for id in ids {
        set(&mut selection, id, true)?;
    }
    validate(&selection)?;
    state.pending.clone_from(&selection);
    state.applied = selection;
    state.show_notice = false;
    Ok(state)
}

pub async fn run(action: Option<Action>) -> Result<()> {
    let path = state_path()?;
    if matches!(action, Some(Action::FinishUpdate)) && !path.exists() {
        return Ok(());
    }
    fs::create_dir_all(path.parent().unwrap())?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .context("Labs is open in another terminal")?;
    let mut state = State::load(&path)?;
    let installer = matches!(action, Some(Action::FinishUpdate));
    if state.show_notice {
        println!("{NOTICE}\n");
        state.show_notice = installer && !io::stdout().is_terminal();
        state.save(&path)?;
    }
    if installer {
        return Ok(());
    }
    if ELEMENTS.is_empty() {
        println!(
            "This release ({VERSION}) has no Elements. Check again after updating to a version that does."
        );
        return Ok(());
    }

    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let apply = match action {
        None if interactive => {
            if !menu::select(&mut state, ELEMENTS)? {
                return Ok(());
            }
            true
        }
        None | Some(Action::List) => {
            println!("nanoctl Labs   {VERSION}\n");
            for element in ELEMENTS {
                println!(
                    "  {:<20} {:<12} {}",
                    element.id,
                    status(&state, element.id),
                    element.title
                );
            }
            if state.pending != state.applied {
                println!("\nRun `nanoctl labs apply` to apply pending changes.");
            }
            return Ok(());
        }
        Some(Action::Enable { elements }) => {
            for id in elements {
                set(&mut state.pending, &id, true)?;
            }
            false
        }
        Some(Action::Disable { elements }) => {
            for id in elements {
                set(&mut state.pending, &id, false)?;
            }
            false
        }
        Some(Action::Reset { apply }) => {
            state.pending.clear();
            apply
        }
        Some(Action::Apply) => true,
        Some(Action::FinishUpdate) => unreachable!(),
    };

    let changed = state.applied != state.pending;
    if !apply || !changed {
        state.save(&path)?;
        if changed {
            println!("Changes staged. Run `nanoctl labs apply` to apply them.");
        } else {
            println!("No pending changes.");
        }
        return Ok(());
    }

    validate(&state.pending)?;
    state.applied.clone_from(&state.pending);
    if crate::service_control::apply_and_restart(|| state.save(&path)).await? {
        println!("Labs applied. Agent restarted.");
    } else {
        println!("Labs applied. The agent is stopped.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_screen_replaces_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("labs.toml");
        let choose = |ids: &[&str]| {
            let ids: Vec<String> = ids.iter().map(|id| (*id).into()).collect();
            chosen(&path, &ids)?.save(&path)
        };
        let on = || -> Vec<String> {
            let labs = list_at(&path).unwrap();
            labs.into_iter().filter(|l| l.on).map(|l| l.id).collect()
        };
        assert!(on().is_empty());
        let Some(first) = ELEMENTS.first() else {
            return;
        };
        choose(&[first.id]).unwrap();
        assert_eq!(on(), [first.id]);
        assert!(choose(&["nonsense"]).is_err());
        assert_eq!(on(), [first.id]);
        choose(&[]).unwrap();
        assert!(on().is_empty());
    }

    #[test]
    fn update_ignores_applied_and_pending_elements_without_breaking_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("labs.toml");
        let previous = State {
            version: "previous".into(),
            applied: Selection::from(["first".into()]),
            pending: Selection::from(["second".into()]),
            show_notice: false,
        };
        let original = toml::to_string(&previous).unwrap();
        fs::write(&path, &original).unwrap();
        let updated = State::load(&path).unwrap();
        assert!(updated.applied.is_empty() && updated.pending.is_empty());
        assert!(updated.show_notice);
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }
}
