use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentConfig {
    pub tailnet: TailnetConfig,
    pub quality: QualityConfig,
    pub features: FeatureConfig,
    pub service: ServiceConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct QualityConfig {
    pub codec: CodecPreference,
    pub encoder: EncoderPreference,
    pub max_fps: u16,
    pub max_bitrate_kbps: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub latency_mode: LatencyMode,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct TailnetConfig {
    pub discover_peers: bool,
    pub port: u16,
    pub allow_users: Vec<String>,
    pub allow_tags: Vec<String>,
    /// Only enable on single-user machines when fronted by tailscale serve.
    pub serve_loopback: bool,
    pub tls: TlsMode,
    pub tailscale_cli: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct FeatureConfig {
    pub system_audio: bool,
    pub clipboard: bool,
    pub remote_input: bool,
    /// Look for an encrypted path outside Tailscale when Tailscale uses a relay.
    /// Asks a public STUN server for this host's address.
    pub direct_connection: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Alpha,
}

impl UpdateChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Alpha => "alpha",
        }
    }
}

impl std::fmt::Display for UpdateChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ServiceConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<UpdateChannel>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    #[default]
    Auto,
    Off,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecPreference {
    #[default]
    Auto,
    H264,
    Hevc,
    Vp9,
    Av1,
}

use crate::setup_protocol::{Advanced, HostOptions};
pub use crate::setup_protocol::{EncoderPreference, LatencyMode};

impl Default for QualityConfig {
    fn default() -> Self {
        Self {
            codec: CodecPreference::Auto,
            encoder: EncoderPreference::Auto,
            max_fps: 0,
            max_bitrate_kbps: 100_000,
            max_width: 3840,
            max_height: 2160,
            latency_mode: LatencyMode::Responsiveness,
        }
    }
}

impl Default for TailnetConfig {
    fn default() -> Self {
        Self {
            discover_peers: true,
            port: 7337,
            allow_users: Vec::new(),
            allow_tags: Vec::new(),
            serve_loopback: false,
            tls: TlsMode::Auto,
            tailscale_cli: None,
        }
    }
}

impl Default for FeatureConfig {
    fn default() -> Self {
        Self {
            system_audio: true,
            clipboard: true,
            remote_input: true,
            direct_connection: true,
        }
    }
}

impl AgentConfig {
    pub fn default_path() -> Result<PathBuf> {
        let dirs = ProjectDirs::from("dev", "nanoctl", "nanoctl")
            .context("operating system has no configuration directory")?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let value = fs::read_to_string(path)
            .with_context(|| format!("cannot read configuration at {}", path.display()))?;
        let mut raw: toml::Value = toml::from_str(&value).context("configuration is invalid")?;
        for key in drop_control_plane_defaults(&mut raw) {
            tracing::warn!(
                key = key.join("."),
                "using the current default instead of a value saved by a control-plane release; remove control_plane_url to keep it"
            );
        }
        for key in unknown_keys(&raw)? {
            tracing::warn!(
                key = key.join("."),
                "ignoring unknown or legacy configuration key"
            );
        }
        let config: Self = raw.try_into().context("configuration is invalid")?;
        config.validate()?;
        Ok(config)
    }

    /// Remove the keys that `load` ignores and return their names. The settings in effect stay
    /// the same.
    pub fn clean(path: &Path) -> Result<Vec<String>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read configuration at {}", path.display()))?;
        let mut raw: toml::Value = toml::from_str(&text).context("configuration is invalid")?;
        let mut ignored = drop_control_plane_defaults(&mut raw);
        ignored.extend(unknown_keys(&raw)?);
        if ignored.is_empty() {
            return Ok(Vec::new());
        }
        let mut document: toml_edit::DocumentMut =
            text.parse().context("configuration is invalid")?;
        for key in &ignored {
            remove_key(document.as_table_mut(), key);
        }
        let cleaned = document.to_string();
        let before: Self = raw.try_into().context("configuration is invalid")?;
        let after: Self = toml::from_str(&cleaned).context("cleaned configuration is invalid")?;
        if toml::Value::try_from(before)? != toml::Value::try_from(after)? {
            bail!("removing old keys would change the settings in effect");
        }
        crate::service_manager::replace_config(path, &cleaned)?;
        Ok(ignored.iter().map(|key| key.join(".")).collect())
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn advanced(&self) -> Advanced {
        Advanced {
            explicit_track: self.service.update_channel.is_some(),
            alpha: crate::self_update::effective_update_channel_for_current(
                self.service.update_channel,
            ) == UpdateChannel::Alpha,
            auto_update: self.service.auto_update == Some(true),
            host: HostOptions {
                remote_input: self.features.remote_input,
                clipboard: self.features.clipboard,
                system_audio: self.features.system_audio,
                direct_connection: self.features.direct_connection,
                encoder: self.quality.encoder,
                latency_mode: self.quality.latency_mode,
                max_fps: self.quality.max_fps,
                max_bitrate_kbps: self.quality.max_bitrate_kbps,
                resolution: (self.quality.max_width, self.quality.max_height),
            },
        }
    }

    /// Edit only fields the user changed. Reject a stale window instead of overwriting newer choices.
    pub fn save_advanced(path: &Path, before: Advanced, after: Advanced) -> Result<()> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let mut raw: toml::Value = toml::from_str(&text)?;
        let ignored = drop_control_plane_defaults(&mut raw);
        let current: Self = raw.try_into()?;
        anyhow::ensure!(
            current.advanced() == before,
            "settings changed while the window was open"
        );
        let mut doc: toml_edit::DocumentMut = text.parse()?;
        let mut header = String::new();
        if before.host != after.host && doc.contains_key("control_plane_url") {
            // Keep comments above the obsolete marker. Remove its ignored defaults
            // so that new choices such as 60 fps or clipboard off are respected.
            if let Some(prefix) = doc
                .key("control_plane_url")
                .and_then(|k| k.leaf_decor().prefix())
            {
                header.push_str(prefix.as_str().unwrap_or_default());
            }
            doc.remove("control_plane_url");
            for key in ignored {
                remove_key(doc.as_table_mut(), &key);
            }
        }
        let mut put = |section: &str, key: &str, mut value: toml_edit::Value| {
            if !doc.contains_key(section) {
                doc[section] = toml_edit::Item::Table(toml_edit::Table::new());
            }
            if let Some(old) = doc[section].get(key).and_then(toml_edit::Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            doc[section][key] = toml_edit::value(value);
        };
        if before.alpha != after.alpha || before.explicit_track != after.explicit_track {
            put(
                "service",
                "update_channel",
                if after.alpha { "alpha" } else { "stable" }.into(),
            );
        }
        if before.auto_update != after.auto_update {
            put("service", "auto_update", after.auto_update.into());
        }
        let (old, new) = (before.host, after.host);
        if old != new {
            let edited = toml::to_string(&new)?.parse::<toml_edit::DocumentMut>()?;
            macro_rules! field {
                ($section:literal, $key:ident) => {
                    if old.$key != new.$key {
                        let key = stringify!($key);
                        put(
                            $section,
                            key,
                            edited[key].as_value().context("missing setting")?.clone(),
                        );
                    }
                };
            }
            field!("features", remote_input);
            field!("features", clipboard);
            field!("features", system_audio);
            field!("features", direct_connection);
            field!("quality", encoder);
            field!("quality", latency_mode);
            field!("quality", max_fps);
            field!("quality", max_bitrate_kbps);
            if old.resolution != new.resolution {
                put("quality", "max_width", i64::from(new.resolution.0).into());
                put("quality", "max_height", i64::from(new.resolution.1).into());
            }
        }
        let rendered = format!("{header}{doc}");
        let mut raw: toml::Value = toml::from_str(&rendered)?;
        drop_control_plane_defaults(&mut raw);
        let saved: Self = raw.try_into()?;
        saved.validate()?;
        anyhow::ensure!(saved.advanced() == after, "settings did not round trip");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        crate::service_manager::replace_config(path, &rendered)
    }

    pub fn validate(&self) -> Result<()> {
        if self.tailnet.port == 0 {
            bail!("tailnet.port must not be zero");
        }
        if self.quality.max_fps != 0 && !(24..=240).contains(&self.quality.max_fps) {
            bail!("quality.max_fps must be 0 (display refresh rate) or between 24 and 240");
        }
        if !(500..=100_000).contains(&self.quality.max_bitrate_kbps) {
            bail!("quality.max_bitrate_kbps must be between 500 and 100000");
        }
        if !(320..=7680).contains(&self.quality.max_width)
            || !(240..=4320).contains(&self.quality.max_height)
        {
            bail!("quality resolution limits are outside the supported range");
        }
        if matches!(self.quality.codec, CodecPreference::Vp9) {
            bail!("quality.codec must be auto, h264, hevc or av1");
        }
        Ok(())
    }
}

/// Control-plane releases saved every default to disk, so their `[quality]` and `[features]`
/// tables pin values that have since changed (audio and clipboard off, 60 fps, 24 Mbps).
/// Those values are indistinguishable from a choice, so files with the control-plane marker
/// fall back to current defaults for them; any other value is kept as configured.
const CONTROL_PLANE_DEFAULTS: [(&str, &str, toml::Value); 4] = [
    ("quality", "max_fps", toml::Value::Integer(60)),
    ("quality", "max_bitrate_kbps", toml::Value::Integer(24_000)),
    ("features", "system_audio", toml::Value::Boolean(false)),
    ("features", "clipboard", toml::Value::Boolean(false)),
];

type KeyPath = Vec<String>;

fn drop_control_plane_defaults(raw: &mut toml::Value) -> Vec<KeyPath> {
    let mut dropped = Vec::new();
    let Some(root) = raw.as_table_mut() else {
        return dropped;
    };
    if !root.contains_key("control_plane_url") {
        return dropped;
    }
    for (section, key, legacy) in &CONTROL_PLANE_DEFAULTS {
        let Some(table) = root.get_mut(*section).and_then(toml::Value::as_table_mut) else {
            continue;
        };
        if table.get(*key) == Some(legacy) {
            table.remove(*key);
            dropped.push(vec![(*section).to_owned(), (*key).to_owned()]);
        }
    }
    dropped
}

fn unknown_keys(raw: &toml::Value) -> Result<Vec<KeyPath>> {
    // Unset options are not serialized, so give each one a value here. `clean` deletes every key
    // that is missing from this list.
    let mut known = AgentConfig::default();
    known.tailnet.tailscale_cli = Some(PathBuf::new());
    known.service.auto_update = Some(false);
    known.service.update_channel = Some(UpdateChannel::Stable);
    let mut unknown = Vec::new();
    collect_unknown(
        raw,
        &toml::Value::try_from(known)?,
        &mut Vec::new(),
        &mut unknown,
    );
    Ok(unknown)
}

fn collect_unknown(
    value: &toml::Value,
    known: &toml::Value,
    path: &mut KeyPath,
    unknown: &mut Vec<KeyPath>,
) {
    for (key, value) in value.as_table().into_iter().flatten() {
        path.push(key.clone());
        match known.get(key) {
            Some(known) => collect_unknown(value, known, path, unknown),
            None => unknown.push(path.clone()),
        }
        path.pop();
    }
}

/// Also removes a section that becomes empty.
fn remove_key(table: &mut dyn toml_edit::TableLike, path: &[String]) {
    let Some((key, rest)) = path.split_first() else {
        return;
    };
    if !rest.is_empty() {
        let Some(section) = table
            .get_mut(key)
            .and_then(toml_edit::Item::as_table_like_mut)
        else {
            return;
        };
        remove_key(section, rest);
        if !section.is_empty() {
            return;
        }
    }
    table.remove(key);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_only_changes_preserve_implicit_host_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut before = AgentConfig::default().advanced();
        for alpha in [before.alpha, !before.alpha, before.alpha] {
            let after = Advanced {
                alpha,
                explicit_track: true,
                ..before
            };
            AgentConfig::save_advanced(&path, before, after).unwrap();
            let config = AgentConfig::load(&path).unwrap();
            assert_eq!(config.advanced(), after);
            assert!(config.service.update_channel.is_some());
            assert_eq!(config.service.auto_update, None);
            assert!(!fs::read_to_string(&path).unwrap().contains("quality"));
            before = after;
        }
    }

    #[test]
    fn advanced_edits_preserve_host_access_and_reject_stale_or_invalid_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# keep me\ncontrol_plane_url = 'old'\n[tailnet]\nallow_tags = ['tag:gaming']\n[quality]\nmax_bitrate_kbps = 24000\nmax_width = 1700\n").unwrap();
        let initial = AgentConfig::load(&path).unwrap().advanced();
        let mut next = initial;
        next.alpha = !initial.alpha;
        next.explicit_track = true;
        next.host.clipboard = false;
        next.host.max_fps = 60;
        next.host.encoder = EncoderPreference::Software;
        AgentConfig::save_advanced(&path, initial, next).unwrap();
        let saved = AgentConfig::load(&path).unwrap();
        assert_eq!(saved.advanced(), next);
        assert_eq!(saved.tailnet.allow_tags, ["tag:gaming"]);
        assert_eq!(saved.quality.max_bitrate_kbps, 100_000);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"));
        assert!(AgentConfig::save_advanced(&path, initial, initial).is_err());
        let mut invalid = next;
        invalid.host.max_fps = 500;
        assert!(AgentConfig::save_advanced(&path, next, invalid).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn legacy_configuration_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "device_id = 'old'\ncontrol_plane_url = 'https://old.example'\n[network]\nheartbeat_seconds = 30\n").unwrap();
        assert_eq!(AgentConfig::load(&path).unwrap().tailnet.port, 7337);
        assert!(AgentConfig::load(&path).unwrap().tailnet.discover_peers);
        fs::write(&path, "[tailnet]\ndiscover_peers = false\n").unwrap();
        assert!(!AgentConfig::load(&path).unwrap().tailnet.discover_peers);
    }

    #[test]
    fn direct_connection_is_on_unless_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // A file written before the setting existed gets the default.
        fs::write(&path, "[features]\nremote_input = true\n").unwrap();
        assert!(AgentConfig::load(&path).unwrap().features.direct_connection);
        fs::write(&path, "[features]\ndirect_connection = false\n").unwrap();
        assert!(!AgentConfig::load(&path).unwrap().features.direct_connection);
        assert!(AgentConfig::clean(&path).unwrap().is_empty());
    }

    #[test]
    fn control_plane_defaults_fall_back_to_current_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let saved = [
            "device_id = 'old'",
            "control_plane_url = 'https://old.example'",
            "[quality]",
            "max_fps = 60",
            "max_bitrate_kbps = 24000",
            "max_width = 1920",
            "[features]",
            "system_audio = false",
            "clipboard = false",
            "remote_input = false",
        ]
        .join("\n");
        fs::write(&path, &saved).unwrap();
        let config = AgentConfig::load(&path).unwrap();
        let defaults = AgentConfig::default();
        assert_eq!(config.quality.max_fps, defaults.quality.max_fps);
        assert_eq!(
            config.quality.max_bitrate_kbps,
            defaults.quality.max_bitrate_kbps
        );
        assert_eq!(config.quality.max_width, 1920);
        assert!(config.features.system_audio);
        assert!(config.features.clipboard);
        assert!(!config.features.remote_input);

        fs::write(&path, saved.replace("max_fps = 60", "max_fps = 120")).unwrap();
        assert_eq!(AgentConfig::load(&path).unwrap().quality.max_fps, 120);

        fs::write(
            &path,
            "[quality]\nmax_fps = 60\n[features]\nsystem_audio = false\n",
        )
        .unwrap();
        let config = AgentConfig::load(&path).unwrap();
        assert_eq!(config.quality.max_fps, 60);
        assert!(!config.features.system_audio);
    }

    #[test]
    fn cleaning_removes_only_ignored_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"device_id = "old"
control_plane_url = "https://old.example"

[network]
heartbeat_seconds = 30

# my port
[tailnet]
port = 7447
tailscale_cli = "/opt/tailscale"

[quality]
max_fps = 60
max_bitrate_kbps = 24000
max_width = 1920

[features]
system_audio = false
clipboard = false

[service]
auto_update = true
update_channel = "alpha"
"#;
        fs::write(&path, original).unwrap();
        let before = AgentConfig::load(&path).unwrap();
        let mut removed = AgentConfig::clean(&path).unwrap();
        removed.sort();
        assert_eq!(
            removed,
            [
                "control_plane_url",
                "device_id",
                "features.clipboard",
                "features.system_audio",
                "network",
                "quality.max_bitrate_kbps",
                "quality.max_fps",
            ]
        );
        let cleaned = fs::read_to_string(&path).unwrap();
        for kept in [
            "# my port",
            "port = 7447",
            "tailscale_cli",
            "max_width = 1920",
            "auto_update = true",
            "update_channel = \"alpha\"",
        ] {
            assert!(cleaned.contains(kept), "{kept} is missing from:\n{cleaned}");
        }
        assert!(!cleaned.contains("[features]"));
        assert_eq!(
            toml::Value::try_from(before).unwrap(),
            toml::Value::try_from(AgentConfig::load(&path).unwrap()).unwrap()
        );

        // A clean file is left alone.
        assert!(AgentConfig::clean(&path).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), cleaned);
        assert!(
            AgentConfig::clean(&dir.path().join("missing.toml"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn defaults_to_the_lowest_latency_measured_mode() {
        assert_eq!(
            AgentConfig::default().quality.latency_mode,
            LatencyMode::Responsiveness
        );
    }

    #[test]
    fn accepts_clipboard_and_system_audio() {
        let mut config = AgentConfig::default();
        config.features.clipboard = true;
        assert!(config.validate().is_ok());
        config.features.clipboard = false;
        config.features.system_audio = true;
        assert!(config.validate().is_ok());
        assert!(AgentConfig::default().features.system_audio);
    }

    #[test]
    fn accepts_explicit_encoder_policy() {
        let mut config = AgentConfig::default();
        config.quality.encoder = EncoderPreference::Software;
        assert!(config.validate().is_ok());
        config.quality.encoder = EncoderPreference::Hardware;
        assert!(config.validate().is_ok());
    }
}
