//! The bootloader baud the last successful flash of each device ran at.
//!
//! A clone Nano's bridge chip does not say which bootloader it carries, so a
//! first flash may start at the wrong baud and spend a round of sync attempts
//! finding the right one. The next flash of that device starts where the last
//! one ended — in this run of the app and, once [`BootloaderBauds::persist_to`]
//! has named a file, in the next.
//!
//! Keyed by `SerialHost::device_key`: USB ids and serial number where the
//! device has one, else USB ids and port name.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// File name of the memory inside the app's data directory.
pub const FILE_NAME: &str = "bootloader-bauds.json";

#[derive(Debug, Default)]
pub struct BootloaderBauds {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    known: BTreeMap<String, u32>,
    file: Option<PathBuf>,
}

impl BootloaderBauds {
    /// Keep the memory in `file` from now on: what it holds is loaded (a
    /// missing or unreadable file is an empty memory), and every change is
    /// written back.
    pub fn persist_to(&self, file: PathBuf) {
        let loaded = read(&file);
        let mut inner = self.lock();
        for (key, baud) in loaded {
            inner.known.entry(key).or_insert(baud);
        }
        inner.file = Some(file);
    }

    /// The baud `device` last answered at, if any.
    pub fn get(&self, device: &str) -> Option<u32> {
        self.lock().known.get(device).copied()
    }

    /// `device` answered at `baud`.
    pub fn set(&self, device: &str, baud: u32) {
        let mut inner = self.lock();
        if inner.known.insert(device.to_string(), baud) == Some(baud) {
            return;
        }
        if let Some(file) = &inner.file {
            // Losing it only costs the next flash its wrong first guess.
            if let Err(e) = write(file, &inner.known) {
                log::warn!("Could not save the bootloader bauds to {}: {e}", file.display());
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn read(file: &Path) -> BTreeMap<String, u32> {
    fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write(file: &Path, known: &BTreeMap<String, u32>) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(known).map_err(std::io::Error::other)?;
    fs::write(file, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remembered_baud_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("microflow-bauds-{}", std::process::id()));
        let file = dir.join(FILE_NAME);
        let _ = fs::remove_file(&file);

        let first_run = BootloaderBauds::default();
        first_run.persist_to(file.clone());
        assert_eq!(first_run.get("1a86:7523@/dev/cu.wchusbserial10"), None);
        first_run.set("1a86:7523@/dev/cu.wchusbserial10", 115_200);

        let next_run = BootloaderBauds::default();
        next_run.persist_to(file.clone());
        assert_eq!(next_run.get("1a86:7523@/dev/cu.wchusbserial10"), Some(115_200));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_file_is_an_empty_memory() {
        let dir = std::env::temp_dir().join(format!("microflow-bauds-bad-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(FILE_NAME);
        fs::write(&file, "not json").unwrap();
        let memory = BootloaderBauds::default();
        memory.persist_to(file.clone());
        assert_eq!(memory.get("anything"), None);
        memory.set("anything", 57_600);
        assert_eq!(read(&file).get("anything"), Some(&57_600), "and is put right on the next change");
        let _ = fs::remove_dir_all(dir);
    }
}
