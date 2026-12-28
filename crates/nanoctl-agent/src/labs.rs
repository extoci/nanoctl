//! Host-only Elements. Read the applied selection once, before the agent starts.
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
pub(crate) const DXGI_SPLIT_COPY: &str = "dxgi-split-copy";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_DAMAGE_COPY: &str = "dxgi-damage-copy";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_SKIP_REPLAY: &str = "dxgi-skip-replay";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_DENSE_COPY: &str = "dxgi-dense-copy";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_GROUP_DAMAGE: &str = "dxgi-group-damage";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_SPARE_FRAME: &str = "dxgi-spare-frame";

#[cfg(all(windows, feature = "media"))]
pub(crate) const DXGI_MAPPED_READBACK: &str = "dxgi-mapped-readback";

#[cfg(all(windows, feature = "media"))]
pub(crate) const GAMEPAD_FEEDBACK: &str = "gamepad-feedback";

#[cfg(all(windows, feature = "media"))]
pub(crate) const NV12_CALLER_ASSIST: &str = "nv12-caller-assist";

#[cfg(all(windows, feature = "media", feature = "udp"))]
pub(crate) const UDP_SEGMENTATION: &str = "udp-segmentation";

#[cfg(feature = "media")]
pub(crate) const EARLY_REPAIR: &str = "early-repair";

#[cfg(feature = "media")]
pub(crate) const COMPACT_REPAIR_CACHE: &str = "compact-repair-cache";

#[cfg(feature = "media")]
pub(crate) const UDP_FRAME_TAIL: &str = "udp-frame-tail";

#[cfg(feature = "media")]
pub(crate) const LAN_FRAME_CREDIT: &str = "lan-frame-credit";

#[cfg(feature = "media")]
pub(crate) const CAPPED_FPS: &str = "capped-fps";

#[cfg(feature = "media")]
pub(crate) const SHARED_CPU_FRAMES: &str = "shared-cpu-frames";

#[cfg(feature = "web-viewer")]
pub(crate) const WEB_VIEWER: &str = "web-viewer";

// Register each Element here. Select its implementation during setup,
// before entering frame, packet, or input processing loops.
static ELEMENTS: &[Element] = &[
    #[cfg(feature = "web-viewer")]
    Element {
        id: WEB_VIEWER,
        title: "Open the desktop in a browser",
        description: "Open /viewer at the host HTTPS address on your tailnet. Use a browser with WebTransport and WebCodecs.",
        tradeoff: "Connecting replaces the current session. No audio or clipboard. The host can try a direct path outside Tailscale unless disabled in config.toml.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: GAMEPAD_FEEDBACK,
        title: "Send controller feedback sooner",
        description: "Send rumble and lightbar updates when Windows reports them instead of waiting for the next 10 ms check.",
        tradeoff: "Frequent feedback can wake the host more often.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: NV12_CALLER_ASSIST,
        title: "Reduce video conversion stalls on busy CPUs",
        description: "Let the encoder finish queued color conversion work when a worker is busy.",
        tradeoff: "The encoder thread can use more CPU. Direct GPU capture skips this step.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media", feature = "udp"))]
    Element {
        id: UDP_SEGMENTATION,
        title: "Send video packets in groups on Windows",
        description: "Send up to four ready packets in one call to reduce CPU use at high bitrates.",
        tradeoff: "Packets can arrive closer together. Loss protection can wake the sender more often.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: EARLY_REPAIR,
        title: "Retry a missing video packet sooner",
        description: "Allow one early retry per frame when the viewer still needs a single packet.",
        tradeoff: "A delayed repair can cause one extra packet to be sent.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: COMPACT_REPAIR_CACHE,
        title: "Reduce video repair cache memory",
        description: "Start with smaller packet lists and fill memory as frames arrive.",
        tradeoff: "Large frames can grow packet lists during streaming.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: UDP_FRAME_TAIL,
        title: "Shorten the final wait for video packets",
        description: "Wait less than 1 ms when the remaining packets can go out sooner. Applies to UDP delta frames without parity packets.",
        tradeoff: "Timer precision varies by host. The sender can wake more often.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: LAN_FRAME_CREDIT,
        title: "Send large frames sooner on fast local networks",
        description: "Use more saved bandwidth for high-bitrate video when delivery is clean and round-trip time is at most 8 ms.",
        tradeoff: "Larger bursts can fill a slow Wi-Fi queue and delay other traffic.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: CAPPED_FPS,
        title: "Recover frame rate at the bitrate cap",
        description: "Restore the frame rate when a stable connection reaches a bitrate cap near 0.7, 2 or 5 Mbps.",
        tradeoff: "More frames share the same bitrate. Image detail can decrease and encoder load can increase.",
        conflicts: &[],
    },
    #[cfg(feature = "media")]
    Element {
        id: SHARED_CPU_FRAMES,
        title: "Share CPU frames with the hardware encoder",
        description: "Skip a full frame copy when the hardware encoder receives pixels from system memory.",
        tradeoff: "A stalled encoder can hold a frame in memory until it finishes. GPU-only frames are unaffected.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DXGI_DENSE_COPY,
        title: "Skip large screen update history",
        description: "Copy the screen once when a windowed game updates at least three quarters of the display.",
        tradeoff: "Reads more pixels from the GPU. Small updates after a large one can require a full copy.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DXGI_GROUP_DAMAGE,
        title: "Group nearby screen changes",
        description: "Avoid converting unchanged pixels between separate updates such as counters and a minimap.",
        tradeoff: "Grouping takes extra CPU time when many regions change. Full-screen motion benefits little.",
        conflicts: &[],
    },
    #[cfg(all(windows, feature = "media"))]
    Element {
        id: DXGI_SPARE_FRAME,
        title: "Keep one spare capture buffer",
        description: "Reuse a spare screen buffer when Windows capture runs ahead of the encoder.",
        tradeoff: "Can hold one extra frame in RAM, about 32 MiB at 4K. Helps only when frames finish in bursts.",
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
        id: DXGI_SKIP_REPLAY,
        title: "Skip redundant Windows capture copies",
        description: "Skip old pixels that the next desktop update will overwrite in CPU memory.",
        tradeoff: "Helps when the same area changes repeatedly. Checking scattered updates can add CPU work.",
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

/// The Elements for the settings screen, with the ones that are switched on.
#[cfg(feature = "prealpha")]
pub fn list() -> Result<Vec<crate::setup_protocol::Lab>> {
    list_at(&crate::prealpha::root().join("labs.toml"))
}

#[cfg(feature = "prealpha")]
fn list_at(path: &Path) -> Result<Vec<crate::setup_protocol::Lab>> {
    let state = State::load(path)?;
    Ok(offered()
        .map(|e| crate::setup_protocol::Lab {
            id: e.id.into(),
            title: e.title.into(),
            description: e.description.into(),
            tradeoff: e.tradeoff.into(),
            on: state.applied.contains(e.id),
        })
        .collect())
}

/// The pre-alpha always serves the web viewer, so its Element would do nothing.
#[cfg(feature = "prealpha")]
fn offered() -> impl Iterator<Item = &'static Element> {
    ELEMENTS.iter().filter(|e| e.id != "web-viewer")
}

/// Replace the selection. The host reads it the next time it starts.
#[cfg(feature = "prealpha")]
pub fn choose(ids: &[String]) -> Result<()> {
    choose_at(&crate::prealpha::root().join("labs.toml"), ids)
}

#[cfg(feature = "prealpha")]
fn choose_at(path: &Path, ids: &[String]) -> Result<()> {
    let mut state = State::load(path)?;
    let mut selection = Selection::new();
    for id in ids {
        ensure!(offered().any(|e| e.id == id), "Unknown Element '{id}'");
        set(&mut selection, id, true)?;
    }
    state.pending.clone_from(&selection);
    state.applied = selection;
    state.show_notice = false;
    state.save(path)
}

pub async fn run(action: Option<Action>) -> Result<()> {
    let path = crate::config::AgentConfig::default_path()?.with_file_name("labs.toml");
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

    #[cfg(feature = "prealpha")]
    #[test]
    fn the_settings_screen_replaces_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("labs.toml");
        let ids = |path: &Path| -> Vec<String> {
            let labs = list_at(path).unwrap();
            assert!(labs.iter().all(|lab| lab.id != "web-viewer"));
            labs.into_iter().filter(|l| l.on).map(|l| l.id).collect()
        };
        assert!(ids(&path).is_empty());
        let Some(first) = offered().next() else {
            return;
        };
        choose_at(&path, &[first.id.into()]).unwrap();
        assert_eq!(ids(&path), [first.id]);
        assert!(choose_at(&path, &["nonsense".into()]).is_err());
        assert_eq!(ids(&path), [first.id]);
        choose_at(&path, &[]).unwrap();
        assert!(ids(&path).is_empty());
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
