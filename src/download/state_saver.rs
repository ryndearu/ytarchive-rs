//! A stream's resume state file: saved on a blocking thread, so a slow disk
//! doesn't hold up the download, and read back to resume.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};

use crate::error::Result;
use crate::log_warn;
use crate::types::DownloadState;
use crate::util::write_atomic_via;

#[derive(Clone, Copy)]
struct Counters {
    start_frag: u64,
    fragments: u64,
    skipped: u64,
    size: u64,
}

/// Only the newest state is written: while one save runs, later ones replace
/// each other. The file can be behind the stored data but never ahead of it,
/// and resuming cuts the data file back to what the state says.
pub struct StateSaver {
    sender: watch::Sender<Option<Counters>>,
    task: JoinHandle<()>,
}

impl StateSaver {
    pub fn start(path: PathBuf, temp_dir: &Path, mode: u32) -> Self {
        let mut temp_name = path.as_os_str().to_os_string();
        temp_name.push(".tmp");
        let temp_path = PathBuf::from(temp_name);
        let temp_dir_json = serde_json::to_string(temp_dir).unwrap_or_else(|_| "\"\"".into());
        let suffix = format!(r#","TempDir":{temp_dir_json}}}"#);
        let (sender, mut receiver) = watch::channel(None::<Counters>);
        let task = tokio::spawn(async move {
            let mut buf = Vec::with_capacity(96 + suffix.len());
            while receiver.changed().await.is_ok() {
                let Some(counters) = *receiver.borrow_and_update() else { continue };
                buf.clear();
                // Keeps Go's exact PascalCase JSON layout, omitting "Skipped" when 0.
                let formatted = if counters.skipped == 0 {
                    write!(
                        &mut buf,
                        r#"{{"StartFrag":{},"Fragments":{},"Size":{}{suffix}"#,
                        counters.start_frag, counters.fragments, counters.size
                    )
                } else {
                    write!(
                        &mut buf,
                        r#"{{"StartFrag":{},"Fragments":{},"Skipped":{},"Size":{}{suffix}"#,
                        counters.start_frag, counters.fragments, counters.skipped, counters.size
                    )
                };
                if let Err(error) = formatted {
                    log_warn!("Error when saving state: {error}");
                    continue;
                }
                let (returned_buf, written) = spawn_blocking({
                    let path = path.clone();
                    let temp_path = temp_path.clone();
                    move || {
                        let res = write_atomic_via(&path, &temp_path, &buf, mode);
                        (buf, res)
                    }
                })
                .await
                .unwrap_or_else(|error| (Vec::new(), Err(io::Error::other(error))));
                buf = returned_buf;
                if let Err(error) = written {
                    log_warn!("Error when saving state: {error}");
                }
            }
        });
        Self { sender, task }
    }

    pub fn save(&self, state: &DownloadState) {
        self.sender.send_replace(Some(Counters {
            start_frag: state.start_frag,
            fragments: state.fragments,
            skipped: state.skipped,
            size: state.size,
        }));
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
        let saver = StateSaver::start(path.clone(), &dir, 0o644);
        for fragments in 1..=1000 {
            saver.save(&DownloadState { fragments, temp_dir: dir.clone(), ..Default::default() });
        }
        saver.finish().await;
        let loaded = load_state(&path).unwrap();
        assert_eq!(loaded.fragments, 1000);
        assert_eq!(loaded.temp_dir, dir);
        assert!(!dir.join("abc.f140.state.tmp").exists(), "no temporary file is left");
        fs::remove_dir_all(&dir).unwrap();
    }
}
