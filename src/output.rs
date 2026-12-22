use std::fs::{self, File, TryLockError};
use std::path::{Component, Path, PathBuf};

use crate::download::read_state;
use crate::error::{Error, Result};
use crate::types::{DownloadState, FormatInfo, Options};
use crate::util::filename::{MAX_FILENAME_LEN, SUFFIX_ROOM, format_filename_untruncated};
use crate::util::{
    NameStyle, apply_mode, create_temp_dir, format_filename, portable_file_name, remove_file_with_retry,
    sterilize_filename, try_delete, with_lock_retry,
};
use crate::{log_debug, log_error, log_warn};

#[derive(Debug, Clone)]
pub struct OutputPlan {
    pub final_dir: PathBuf,
    /// Base file name, without extension.
    pub file_name: String,
    pub temp_dir: PathBuf,
}

impl OutputPlan {
    pub fn temp(&self, suffix: &str) -> PathBuf {
        self.temp_dir.join(format!("{}{suffix}", self.file_name))
    }

    pub fn final_path(&self, suffix: &str) -> PathBuf {
        self.final_dir.join(format!("{}{suffix}", self.file_name))
    }

    /// `path`, one of `final_path`, with `-{number}` after the file name (0
    /// leaves it as it is). A path of another name is returned unchanged.
    pub fn numbered(&self, path: &Path, number: u32) -> PathBuf {
        let suffix =
            path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_prefix(self.file_name.as_str()));
        match suffix {
            Some(suffix) if number > 0 => self.final_path(&format!("-{number}{suffix}")),
            _ => path.to_path_buf(),
        }
    }

    /// The number `numbered` gave `name`, a file name without its suffix.
    pub fn number_of(&self, name: &str) -> Option<u32> {
        match name.strip_prefix(self.file_name.as_str())? {
            "" => Some(0),
            rest => rest.strip_prefix('-')?.parse().ok(),
        }
    }

    /// Whether `dir` is a `{video_id}__XXXX` temp dir we created (not
    /// `final_dir` or an arbitrary dir named in a state file).
    pub fn owns_dir(&self, dir: &Path, video_id: &str) -> bool {
        dir != self.final_dir
            && dir.file_name().is_some_and(|name| name.to_string_lossy().starts_with(&format!("{video_id}__")))
    }

    pub fn owns_temp_dir(&self, video_id: &str) -> bool {
        self.owns_dir(&self.temp_dir, video_id)
    }

    /// Removes our temp dir. Data an earlier run left there that couldn't be
    /// resumed (`*.old`, plus SQLite's `*.old-wal` / `*.old-shm` sidecars; see
    /// `download::sink`) is never deleted: then only the other files are
    /// removed and the folder stays.
    pub fn remove_temp_dir(&self, video_id: &str) {
        if !self.owns_temp_dir(video_id) {
            return;
        }
        let entries: Vec<PathBuf> = fs::read_dir(&self.temp_dir)
            .map(|entries| entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect())
            .unwrap_or_default();
        let (kept, others): (Vec<PathBuf>, Vec<PathBuf>) = entries.into_iter().partition(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| matches!(extension, "old" | "old-wal" | "old-shm"))
        });
        if kept.is_empty() {
            if let Err(error) = with_lock_retry(|| fs::remove_dir_all(&self.temp_dir)) {
                log_warn!("Error removing temporary directory {}: {error}", self.temp_dir.display());
            }
            return;
        }
        for path in others {
            let removed = if path.is_dir() {
                with_lock_retry(|| fs::remove_dir_all(&path))
            } else {
                remove_file_with_retry(&path)
            };
            if let Err(error) = removed {
                log_warn!("Error removing {}: {error}", path.display());
            }
        }
        log_warn!(
            "{} still holds data from an earlier download that couldn't be resumed ({} file(s) ending in .old). Delete the folder once you don't need it.",
            self.temp_dir.display(),
            kept.len()
        );
    }

    /// Removes only the current stream's files from an owned temp dir,
    /// leaving another kept stream's files untouched.
    pub fn remove_stream_temp_files(&self, video_id: &str, ts_files: &[PathBuf], extra_files: &[PathBuf]) {
        if !self.owns_temp_dir(video_id) {
            return;
        }
        remove_stream_files(ts_files, &["ts", "sqlite", "sqlite-wal", "sqlite-shm"], extra_files);
        log_warn!(
            "Other kept stream data remains in {}; leaving that folder. Delete it once you don't need it.",
            self.temp_dir.display()
        );
    }
}

pub fn remove_stream_files(ts_files: &[PathBuf], extensions: &[&str], extra_files: &[PathBuf]) {
    for path in ts_files {
        for extension in extensions {
            try_delete(&path.with_extension(extension));
        }
    }
    for path in extra_files {
        try_delete(path);
    }
}

/// Windows' MAX_PATH: 260 UTF-16 units, including the terminating NUL.
const WINDOWS_MAX_PATH: usize = 260;
/// Random part of a `{id}__XXXX` temp dir name (see `create_temp_dir`).
const TEMP_DIR_RANDOM: usize = 8;

/// Final directory and base file name from the output template. With
/// `--windows-filenames` (unless `--no-path-limit`), the title is shortened
/// so every file path (final and temporary, with any suffix) fits in MAX_PATH.
pub fn final_location(opts: &Options, format_info: &FormatInfo) -> Result<(PathBuf, String)> {
    let style = NameStyle { lookalike: opts.lookalike_chars, windows: opts.windows_filenames };
    let (full, dir, room) = if style.windows && !opts.no_path_limit {
        let initial = format_filename_untruncated(&opts.output_format, format_info, style)?;
        let initial_dir = output_dir(opts, &initial, style);
        let video_id = format_info.get("id").map_or("", String::as_str);
        let units = windows_name_room(opts, &initial_dir, video_id);
        let full = format_filename(&opts.output_format, format_info, style, Some(units))?;
        let dir = output_dir(opts, &full, style);
        (full, dir, Some(units))
    } else {
        let full = format_filename(&opts.output_format, format_info, style, None)?;
        let dir = output_dir(opts, &full, style);
        (full, dir, None)
    };
    let full_path = Path::new(&full);

    let mut name = sterilize_filename(
        full_path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default().as_str(),
        style,
    );
    if name.starts_with('-') {
        name.insert(0, '_');
    }
    if name.trim().is_empty() || name == "." {
        log_error!("Expanded output file path: {full}");
        return Err(Error::InvalidFormat("output file name appears to be empty after formatting".into()));
    }
    let name = if style.windows { portable_file_name(&name) } else { name };
    if name.len() > MAX_FILENAME_LEN {
        return Err(Error::InvalidFormat(format!("output file name is too long ({} bytes)", name.len())));
    }
    if room.is_some_and(|limit| name.encode_utf16().count() > limit) {
        log_warn!(
            "The output paths are longer than the Windows limit of {WINDOWS_MAX_PATH} characters even after shortening the title; writing files may fail."
        );
    }
    Ok((dir, name))
}

fn output_dir(opts: &Options, full: &str, style: NameStyle) -> PathBuf {
    let mut dir = Path::new(full).parent().map(Path::to_path_buf).unwrap_or_default();
    // Relative templates must stay relative (a value can't make them absolute).
    // `has_root`: on Windows, `/videos` is on the current drive's root but
    // isn't `is_absolute`.
    if !Path::new(&opts.output_format).has_root() {
        dir = dir.components().filter(|component| !matches!(component, Component::RootDir)).collect();
    }
    // With --windows-filenames, folder names from the template (e.g.
    // %(channel)s) must be valid on Windows too; drive prefixes, roots, `.`
    // and `..` are kept as-is.
    if style.windows {
        dir = dir
            .components()
            .map(|component| match component {
                Component::Normal(name) => PathBuf::from(portable_file_name(&name.to_string_lossy())),
                other => PathBuf::from(other.as_os_str()),
            })
            .collect();
    }
    if dir.as_os_str().is_empty() {
        dir = PathBuf::from(".");
    }
    std::path::absolute(&dir).unwrap_or(dir)
}

/// UTF-16 units left for the base name so that `{dir}\{name}{suffix}` fits
/// in MAX_PATH for both the final dir and the `{id}__XXXX` temp dir.
fn windows_name_room(opts: &Options, final_dir: &Path, video_id: &str) -> usize {
    let units = |path: &Path| path.as_os_str().to_string_lossy().encode_utf16().count();
    let temp_parent = match &opts.temp_dir {
        Some(path) => std::path::absolute(path).unwrap_or_else(|_| path.clone()),
        None => final_dir.to_path_buf(),
    };
    let temp_dir = units(&temp_parent) + 1 + video_id.len() + 2 + TEMP_DIR_RANDOM;
    let longest_dir = units(final_dir).max(temp_dir);
    // dir + separator + name + suffix + NUL
    (WINDOWS_MAX_PATH - 1).saturating_sub(longest_dir + 1 + SUFFIX_ROOM)
}

/// Creates `dir`, falling back to the current directory on failure.
/// Applies `mode` to every newly created directory (not pre-existing parents).
pub fn ensure_dir(dir: PathBuf, mode: u32, what: &str) -> PathBuf {
    if dir == Path::new(".") || dir.is_dir() {
        return dir;
    }
    let created: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty() && !path.exists())
        .map(Path::to_path_buf)
        .collect();
    match fs::create_dir_all(&dir) {
        Ok(()) => {
            // Apply bottom-up so restrictive modes (e.g. 0555) on parents don't
            // block setting modes on children.
            for path in created {
                apply_mode(&path, mode);
            }
            dir
        }
        Err(error) => {
            log_warn!("Error creating {what} directory {}: {error}", dir.display());
            log_warn!("Using the current working directory instead");
            fallback_dir()
        }
    }
}

/// The current directory, absolute: state files store the temp dir, and a
/// later run may start elsewhere.
pub fn fallback_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// `{temp-dir option or cwd}/{video_id}.f{itag}.state`
pub fn state_file(opts: &Options, video_id: &str, itag: u32) -> PathBuf {
    opts.temp_dir.clone().unwrap_or_default().join(format!("{video_id}.f{itag}.state"))
}

/// Keeps another run from resuming a stream while this one records it. The
/// lock ends with the process, so a file left by a crash blocks nothing.
#[derive(Debug)]
pub struct StateLock {
    path: PathBuf,
    /// Holds the lock while open.
    _file: File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        if let Err(error) = remove_file_with_retry(&self.path) {
            log_debug!("Could not delete {}: {error}", self.path.display());
        }
    }
}

/// Locks the state files of these streams. `None` if another run holds one.
/// A folder that can't be locked (it doesn't exist yet, or its file system
/// has no locks) is used without.
pub fn lock_states(opts: &Options, video_id: &str, itags: &[u32]) -> Option<Vec<StateLock>> {
    let mut locks = Vec::new();
    if opts.disable_save_state {
        return Some(locks);
    }
    for &itag in itags {
        let path = state_file(opts, video_id, itag).with_extension("lock");
        // Windows can't lock a file opened only for appending.
        let file = match File::options().create(true).read(true).write(true).truncate(false).open(&path) {
            Ok(file) => file,
            Err(error) => {
                log_debug!("Could not open {}: {error}", path.display());
                continue;
            }
        };
        match file.try_lock() {
            Ok(()) => locks.push(StateLock { path, _file: file }),
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Error(error)) => log_debug!("Could not lock {}: {error}", path.display()),
        }
    }
    Some(locks)
}

/// Loads saved state for each itag (unless disabled). Returns states and the
/// temp dir a previous run used, if any.
pub fn load_states(opts: &Options, video_id: &str, itags: &[u32]) -> (Vec<DownloadState>, Option<PathBuf>) {
    let mut prev_dir = None;
    let states = itags
        .iter()
        .map(|&itag| {
            if opts.disable_save_state {
                return DownloadState::default();
            }
            let path = state_file(opts, video_id, itag);
            let state = read_state(&path)
                .unwrap_or_else(|error| {
                    log_warn!("Could not read {} ({error}); starting the download over.", path.display());
                    None
                })
                .unwrap_or_default();
            if prev_dir.is_none() && !state.temp_dir.as_os_str().is_empty() && state.temp_dir.is_dir() {
                prev_dir = Some(state.temp_dir.clone());
            }
            DownloadState { file: path, ..state }
        })
        .collect();
    (states, prev_dir)
}

/// Picks the temp dir: the previous run's, else a new `{id}__XXXX` under the
/// temp-dir option (or the final dir). Falls back to the final dir.
pub fn temp_dir(opts: &Options, prev: Option<PathBuf>, final_dir: &Path, video_id: &str) -> PathBuf {
    if let Some(path) = prev {
        return path;
    }
    let base = opts.temp_dir.clone().unwrap_or_else(|| final_dir.to_path_buf());
    match create_temp_dir(&base, &format!("{video_id}__"), opts.dir_mode) {
        Ok(dir) => dir,
        Err(error) => {
            log_warn!("Error creating temp directory: {error}");
            log_warn!("Will download data directly to {} instead", final_dir.display());
            final_dir.to_path_buf()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path;

    use super::*;
    use crate::test_http::TestDir;
    use crate::types::new_format_info;

    fn format_info(title: &str) -> FormatInfo {
        let mut info = new_format_info();
        info.insert("title".into(), title.into());
        info.insert("id".into(), "vid".into());
        info.insert("channel".into(), "Chan/nel".into());
        info
    }

    fn opts(format: &str, windows: bool) -> Options {
        Options { output_format: format.into(), windows_filenames: windows, ..Default::default() }
    }

    #[test]
    fn location_from_template() {
        let options = opts("%(channel)s/%(title)s-%(id)s", true);
        let (dir, name) = final_location(&options, &format_info("A: B")).unwrap();
        assert_eq!(name, "A_ B-vid");
        assert!(dir.is_absolute());
        assert!(dir.ends_with("Chan_nel"));

        let options = opts("%(title)s", true);
        assert_eq!(final_location(&options, &format_info("-x")).unwrap().1, "_-x");
        assert!(final_location(&options, &format_info("")).is_err());
        assert!(final_location(&options, &format_info(".")).is_err());

        let options = opts("out/%(channel)s/%(title)s", true);
        let mut info = format_info("t");
        info.insert("channel".into(), "Mr. ".into());
        let (dir, _) = final_location(&options, &info).unwrap();
        assert!(dir.ends_with("out/Mr__"), "{}", dir.display());
        // `..` in the template itself is kept.
        let (dir, _) = final_location(&opts("../%(title)s", true), &info).unwrap();
        assert_eq!(dir, path::absolute("..").unwrap());
    }

    #[test]
    fn minimal_sanitizing() {
        let options = opts("%(channel)s/%(title)s", false);
        let mut info = format_info("Why? A: B.");
        let (dir, name) = final_location(&options, &info).unwrap();
        assert_eq!(name, "Why? A: B.");
        // A separator in a value still can't create a folder.
        assert!(dir.ends_with("Chan_nel"));
        // Reserved names are left alone. (Not checked on Windows, where
        // making "Con" absolute yields the device path `\\.\Con`, which is
        // why --windows-filenames is the default there.)
        if cfg!(not(windows)) {
            info.insert("channel".into(), "Con".into());
            assert!(final_location(&options, &info).unwrap().0.ends_with("Con"));
        }
    }

    #[test]
    fn title_is_cut_to_fit_windows_max_path() {
        let units = |plan: &Path| plan.as_os_str().to_string_lossy().encode_utf16().count();
        let deep = "d".repeat(120);
        let options = opts(&format!("{deep}/%(title)s [%(id)s]"), true);
        let (dir, name) = final_location(&options, &format_info(&"t".repeat(200))).unwrap();
        assert!(name.ends_with(" [vid]"), "{name}");
        let longest = dir.join(format!("{name}.f399.frag12345678.ts"));
        assert!(units(&longest) < WINDOWS_MAX_PATH, "{}", units(&longest));
        let temp = dir.join("vid__ffffffff").join(format!("{name}.f399.frag12345678.ts"));
        assert!(units(&temp) < WINDOWS_MAX_PATH, "{}", units(&temp));

        // A longer --temporary-dir leaves less room. Nested inside the output
        // folder so it's longer whatever the working directory is.
        let temp_dir = PathBuf::from(format!("{deep}/{}", "t".repeat(30)));
        let options = Options { temp_dir: Some(temp_dir.clone()), ..options };
        let (_, short) = final_location(&options, &format_info(&"t".repeat(200))).unwrap();
        assert!(short.len() < name.len());
        let temp =
            path::absolute(&temp_dir).unwrap().join("vid__ffffffff").join(format!("{short}.f399.frag12345678.ts"));
        assert!(units(&temp) < WINDOWS_MAX_PATH, "{}", units(&temp));

        // Without --windows-filenames, only the 255-byte name limit applies.
        let options = opts(&format!("{deep}/%(title)s [%(id)s]"), false);
        assert_eq!(final_location(&options, &format_info(&"t".repeat(200))).unwrap().1.len(), 206);
        // Nor with --no-path-limit.
        let options = Options { no_path_limit: true, ..opts(&format!("{deep}/%(title)s [%(id)s]"), true) };
        assert_eq!(final_location(&options, &format_info(&"t".repeat(200))).unwrap().1.len(), 206);
    }

    #[test]
    fn a_stream_is_recorded_by_one_run_at_a_time() {
        let dir = TestDir::new("state-lock");
        let options = Options { temp_dir: Some(dir.path().to_path_buf()), ..opts("%(title)s", true) };
        let first = lock_states(&options, "vid", &[140, 299]).unwrap();
        assert_eq!(first.len(), 2);
        // The same audio with another video format would share a state file.
        assert!(lock_states(&options, "vid", &[140, 303]).is_none());
        assert_eq!(lock_states(&options, "other", &[140]).unwrap().len(), 1);
        drop(first);
        assert_eq!(lock_states(&options, "vid", &[140, 303]).unwrap().len(), 2);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "lock files are deleted");
    }

    #[test]
    fn cleanup_keeps_data_set_aside_from_an_earlier_run() {
        let base = TestDir::new("cleanup");
        let temp_dir = base.join("vid__ab12");
        fs::create_dir_all(&temp_dir).unwrap();
        let plan =
            OutputPlan { final_dir: base.path().to_path_buf(), file_name: "n".into(), temp_dir: temp_dir.clone() };
        fs::write(plan.temp(".f140.ts"), b"new").unwrap();
        fs::write(plan.temp(".f140.ts.old"), b"earlier").unwrap();
        fs::write(plan.temp(".f140.sqlite.old"), b"db").unwrap();
        fs::write(plan.temp(".f140.sqlite.old-wal"), b"wal").unwrap();
        fs::write(plan.temp(".f140.sqlite.old-shm"), b"shm").unwrap();
        plan.remove_temp_dir("vid");
        assert!(!plan.temp(".f140.ts").exists());
        assert_eq!(fs::read(plan.temp(".f140.ts.old")).unwrap(), b"earlier");
        assert_eq!(fs::read(plan.temp(".f140.sqlite.old")).unwrap(), b"db");
        assert_eq!(fs::read(plan.temp(".f140.sqlite.old-wal")).unwrap(), b"wal");
        assert_eq!(fs::read(plan.temp(".f140.sqlite.old-shm")).unwrap(), b"shm");

        for suffix in [".f140.ts.old", ".f140.sqlite.old", ".f140.sqlite.old-wal", ".f140.sqlite.old-shm"] {
            fs::remove_file(plan.temp(suffix)).unwrap();
        }
        plan.remove_temp_dir("vid");
        assert!(!temp_dir.exists());
    }

    #[test]
    fn state_paths_and_loading() {
        let dir = TestDir::new("out");
        let options = Options { temp_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        let path = state_file(&options, "vid", 140);
        assert_eq!(path, dir.join("vid.f140.state"));
        // serde_json escapes Windows backslashes in the path.
        let json = serde_json::json!({"StartFrag": 5, "Fragments": 2, "Size": 10, "TempDir": dir.path()});
        fs::write(&path, json.to_string()).unwrap();
        let (states, prev) = load_states(&options, "vid", &[140, 299]);
        assert_eq!(states[0].start_frag, 5);
        assert_eq!(states[0].file, path);
        assert_eq!(states[1].fragments, 0);
        assert_eq!(prev.as_deref(), Some(dir.path()));
        assert!(read_state(&state_file(&options, "vid", 299)).unwrap().is_none());

        // A corrupt state is an error to warn about, then a fresh start.
        let corrupt = state_file(&options, "vid", 299);
        fs::write(&corrupt, b"{\"StartFrag\": 5,").unwrap();
        assert!(read_state(&corrupt).is_err());
        assert_eq!(load_states(&options, "vid", &[299]).0[0].fragments, 0);

        let disabled = Options { disable_save_state: true, ..options };
        assert_eq!(load_states(&disabled, "vid", &[140]).0[0].fragments, 0);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dir_sets_mode_on_newly_created_parents() {
        let base = TestDir::new("ensure-dir");
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();

        let parent = base.join("new-parent");
        let leaf = parent.join("new-leaf");
        let created = ensure_dir(leaf.clone(), 0o700, "test");
        assert_eq!(created, leaf);

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&base), 0o755);
        assert_eq!(mode(&parent), 0o700);
        assert_eq!(mode(&leaf), 0o700);
    }
}
