//! How far an update has come. The host program and the installer write it, the app reads it.
//! A file, because the installer replaces both programs and outlives the one that started it.
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase", tag = "step")]
pub enum Step {
    Downloading { percent: u8 },
    Checking,
    Installing,
    Starting,
    Done,
    Failed { error: String },
}

/// The app's folder for this user. The scheduled installer runs as the same user.
pub fn path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    #[cfg(not(windows))]
    let base = directories::BaseDirs::new()?.data_local_dir().to_owned();
    base.is_absolute()
        .then(|| base.join("nanoctl").join("update.json"))
}

pub fn read() -> Option<Step> {
    serde_json::from_slice(&fs::read(path()?).ok()?).ok()
}

/// Progress is only for show, so an update never fails because of it.
pub fn write(step: &Step) {
    let Some(path) = path() else { return };
    let Ok(data) = serde_json::to_vec(step) else {
        return;
    };
    if let Some(folder) = path.parent() {
        let _ = fs::create_dir_all(folder);
    }
    let next = path.with_extension("tmp");
    if fs::write(&next, data).is_ok() {
        let _ = fs::rename(next, path);
    }
}

pub fn clear() {
    if let Some(path) = path() {
        let _ = fs::remove_file(path);
    }
}

/// Keep the first error. The program that started the installer only knows that it failed.
pub fn fail(error: &str) {
    if !matches!(read(), Some(Step::Failed { .. })) {
        let line = error.lines().next().unwrap_or_default();
        write(&Step::Failed {
            error: line.chars().take(300).collect(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::Step;

    /// The installer can be a different version from the app that reads this.
    #[test]
    fn the_format_stays_readable_across_versions() {
        for (json, step) in [
            (
                r#"{"step":"downloading","percent":65}"#,
                Step::Downloading { percent: 65 },
            ),
            (r#"{"step":"starting"}"#, Step::Starting),
            (
                r#"{"step":"failed","error":"no"}"#,
                Step::Failed { error: "no".into() },
            ),
        ] {
            assert_eq!(serde_json::from_str::<Step>(json).unwrap(), step);
            assert_eq!(serde_json::to_string(&step).unwrap(), json);
        }
    }
}
