#[cfg(windows)]
use std::io::IsTerminal;
use std::io::{self, BufRead};
#[cfg(not(windows))]
use std::os::unix::process::CommandExt;
#[cfg(not(windows))]
use std::process::{Child, Command, Stdio};
#[cfg(windows)]
use std::sync::OnceLock;

use tokio::task::spawn_blocking;
#[cfg(windows)]
use winapi_util::console;

use crate::interrupt::enter_prompt;
use crate::{log, log_debug, printer};

pub struct ConsoleGuard {
    /// Releases the keep-awake request when dropped.
    #[cfg(windows)]
    _awake: Option<keepawake::KeepAwake>,
    #[cfg(not(windows))]
    _awake: Option<Child>,
}

/// Console input mode before QuickEdit was turned off. QuickEdit is a setting
/// of the console window, which outlives this program, so it's restored on
/// exit (by `ConsoleGuard` or, before `process::exit`, by `restore`).
#[cfg(windows)]
static INPUT_MODE: OnceLock<u32> = OnceLock::new();

/// Undoes console changes; call before `std::process::exit`.
pub fn restore() {
    #[cfg(windows)]
    if let Some(&mode) = INPUT_MODE.get()
        && let Err(error) = console::set_mode(io::stdin(), mode)
    {
        log_debug!("Could not restore the console mode: {error}");
    }
}

#[cfg(not(windows))]
pub fn setup() -> ConsoleGuard {
    let mut command = if cfg!(target_os = "macos") {
        let mut caffeinate = Command::new("caffeinate");
        caffeinate.arg("-i");
        caffeinate
    } else {
        let mut inhibit = Command::new("systemd-inhibit");
        inhibit.args(["--what=idle", "--who=ytarchive", "--why=Downloading a livestream"]);
        inhibit
    };
    let awake = command
        // Ends when its stdin closes, so the request can't outlive ytarchive,
        // even one that is killed.
        .arg("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Out of reach of the terminal's Ctrl-C: merging comes after it.
        .process_group(0)
        .spawn()
        .inspect_err(|error| log_debug!("Could not prevent system sleep: {error}"))
        .ok();
    ConsoleGuard { _awake: awake }
}

#[cfg(windows)]
const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
/// Must be set along with the QuickEdit change for it to take effect (Go
/// left it out, so its attempt to disable QuickEdit did nothing).
#[cfg(windows)]
const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;

#[cfg(windows)]
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

/// Turns on ANSI escapes for the console; `false` when it can't (a legacy
/// console). Called before the first log line, so startup errors aren't
/// printed with raw escape codes.
#[cfg(windows)]
pub fn enable_ansi() -> bool {
    let stderr = io::stderr();
    let Ok(mode) = console::mode(&stderr) else {
        // Redirected, or the window of Git Bash (mintty), a terminal that
        // Windows sees as a pipe. It shows ANSI escapes.
        return stderr.is_terminal();
    };
    mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
        || console::set_mode(&stderr, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
}

#[cfg(not(windows))]
pub fn enable_ansi() -> bool {
    true
}

#[cfg(windows)]
pub fn setup() -> ConsoleGuard {
    // Same as Go's SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED),
    // made from the main thread, which lives for the whole run.
    let awake = keepawake::Builder::default()
        .idle(true)
        .reason("Downloading a livestream")
        .app_name("ytarchive")
        .create()
        .inspect_err(|error| log_debug!("Could not prevent system sleep: {error}"))
        .ok();
    disable_quick_edit();
    ConsoleGuard { _awake: awake }
}

/// QuickEdit turns a stray click into a selection that pauses all output
/// (and the progress line) until a key is pressed. Fails quietly when stdin
/// isn't a console (redirected, or no console at all).
#[cfg(windows)]
fn disable_quick_edit() -> Option<()> {
    let stdin = io::stdin();
    let mode =
        console::mode(&stdin).inspect_err(|error| log_debug!("Could not read the console mode: {error}")).ok()?;
    console::set_mode(&stdin, (mode | ENABLE_EXTENDED_FLAGS) & !ENABLE_QUICK_EDIT_MODE)
        .inspect_err(|error| log_debug!("Could not disable QuickEdit mode: {error}"))
        .ok()?;
    INPUT_MODE.set(mode).ok()
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Context for a prompt. It goes to stdout with the prompt, so `--quiet` or
/// redirected stderr doesn't leave the question without it.
pub fn explain(text: &str) {
    log::finish_inline();
    printer::stdout(format!("{text}\n"));
}

/// Prints `prompt` and reads one trimmed line from stdin, or `None` when
/// stdin is closed or unreadable.
pub async fn read_answer(prompt: &str) -> Option<String> {
    printer::stdout(prompt);
    printer::flush_async().await;

    let _prompt = enter_prompt();
    let answer = spawn_blocking(|| {
        let mut text = String::new();
        match io::stdin().lock().read_line(&mut text) {
            Ok(0) => None,
            Ok(_) => Some(text.trim().to_string()),
            Err(error) => {
                log_debug!("Could not read the answer: {error}");
                None
            }
        }
    })
    .await
    .ok()
    .flatten();
    // Closed stdin leaves the cursor after the prompt.
    if answer.is_none() {
        printer::stdout("\n");
    }
    answer
}

/// Prints `prompt` and reads one trimmed line from stdin (empty when stdin
/// is closed or unreadable).
pub async fn get_user_input(prompt: &str) -> String {
    read_answer(prompt).await.unwrap_or_default()
}

/// `prompt [y/N]: ` — anything starting with `y` is yes, or `None` when stdin
/// is closed or unreadable.
pub async fn read_yes_no(prompt: &str) -> Option<bool> {
    read_answer(&format!("{prompt} [y/N]: ")).await.map(|answer| is_yes(&answer))
}

fn is_yes(answer: &str) -> bool {
    answer.to_lowercase().starts_with('y')
}
