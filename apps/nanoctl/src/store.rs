//! What the app remembers, in nanoctl's own folder on this computer.
use std::{fs, io, path::PathBuf};

pub fn folder() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    #[cfg(not(windows))]
    let base = directories::BaseDirs::new()?.data_local_dir().to_owned();
    base.is_absolute().then(|| base.join("nanoctl").join("app"))
}

pub fn load(name: &str) -> Option<Vec<u8>> {
    fs::read(folder()?.join(name)).ok()
}

/// Replace the file in one step, so closing the app halfway keeps the old one.
pub fn save(name: &str, data: &[u8]) -> io::Result<()> {
    let folder = folder().ok_or_else(|| io::Error::other("no user folder"))?;
    fs::create_dir_all(&folder)?;
    let path = folder.join(name);
    let next = path.with_extension("tmp");
    fs::write(&next, data)?;
    fs::rename(next, path)
}
