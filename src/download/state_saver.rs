//! A stream's resume state file: saved on a blocking thread, so a slow disk
//! doesn't hold up the download, and read back to resume.

use std::io;
use std::path::{Path, PathBuf};

use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};

use crate::error::Result;
use crate::log_warn;
use crate::types::DownloadState;
use crate::util::write_atomic;

/// Only the newest state is written: while one save runs, later ones replace
/// each other. The file can be behind the stored data but never ahead of it,
/// and resuming cuts the data file back to what the state says.
pub struct StateSaver {
    sender: watch::Sender<Option<Vec<u8>>>,
    task: JoinHandle<()>,
}

impl StateSaver {
    pub fn start(path: PathBuf, mode: u32) -> Self {
        let (sender, mut receiver) = watch::channel(None::<Vec<u8>>);
        let task = tokio::spawn(async move {
            while receiver.changed().await.is_ok() {
                let Some(data) = receiver.borrow_and_update().clone() else { continue };
                let written = spawn_blocking({
                    let path = path.clone();
                    move || write_atomic(&path, &data, mode)
                })
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)));
                if let Err(error) = written {
                    log_warn!("Error when saving state: {error}");
                }
            }
        });
        Self { sender, task }
    }

    pub fn save(&self, state: &DownloadState) {
        match serde_json::to_vec(state) {
            Ok(data) => {
                self.sender.send_replace(Some(data));
            }
            Err(error) => log_warn!("Error when saving state: {error}"),
        }
    }

    /// Waits until the last state given to `save` is on disk.
    pub async fn finish(self) {
        drop(self.sender);
        if let Err(error) = self.task.await {
            log_warn!("Error when saving state: {error}");
        }
    }
}

/// Loads a saved state file, if present and valid.
#[cfg(test)]
pub fn load_state(path: &Path) -> Option<DownloadState> {
    read_state(path).ok().flatten()
}

/// Loads a saved state file. `Ok(None)` if there is none.
pub fn read_state(path: &Path) -> Result<Option<DownloadState>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut state: DownloadState = serde_json::from_slice(&data)?;
    state.file = path.to_path_buf();
    Ok(Some(state))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Saves faster than the disk replace each other, and `finish` leaves the
    /// newest one on disk.
    #[tokio::test]
    async fn finish_writes_the_newest_state() {
        let dir = std::env::temp_dir().join(format!("ytarchive-rs-state-saver-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc.f140.state");
        let saver = StateSaver::start(path.clone(), 0o644);
        for fragments in 1..=1000 {
            saver.save(&DownloadState { fragments, ..Default::default() });
        }
        saver.finish().await;
        assert_eq!(load_state(&path).unwrap().fragments, 1000);
        assert!(!dir.join("abc.f140.state.tmp").exists(), "no temporary file is left");
        fs::remove_dir_all(&dir).unwrap();
    }
}
