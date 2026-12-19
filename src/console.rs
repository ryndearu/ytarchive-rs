//! Signal handling for the whole program: the first interrupt (`SIGINT` /
//! `SIGTERM` on Unix, Ctrl-C / Ctrl-Break on Windows) stops the current
//! download gracefully; a second one exits immediately, like Go's
//! `signal.Reset`. Prompts exit immediately on the first signal.

use std::io::{self, BufRead, Write};
use std::process;
use std::sync::Arc;
#[cfg(windows)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
#[cfg(windows)]
use tokio::signal::windows::{CtrlBreak, CtrlC, CtrlClose, ctrl_break, ctrl_c, ctrl_close};
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;
#[cfg(windows)]
use winapi_util::console;

use crate::types::LogLevel;
use crate::util::sleep_wall_clock;
use crate::{log, log_debug, log_warn, ytdlp_cookies};

pub struct ConsoleGuard {
    /// Releases the keep-awake request when dropped.
    #[cfg(windows)]
    _awake: Option<keepawake::KeepAwake>,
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
    ConsoleGuard {}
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
        return false;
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
    println!("{text}");
}

/// Prints `prompt` and reads one trimmed line from stdin, or `None` when
/// stdin is closed or unreadable.
pub async fn read_answer(prompt: &str) -> Option<String> {
    print!("{prompt}");
    if let Err(error) = io::stdout().flush() {
        log_debug!("Could not show the prompt: {error}");
    }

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
        println!();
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

/// True while waiting on an interactive stdin prompt, so an interrupt exits
/// immediately without a competing signal listener.
static PROMPTING: AtomicBool = AtomicBool::new(false);

pub struct PromptGuard;

impl Drop for PromptGuard {
    fn drop(&mut self) {
        PROMPTING.store(false, Ordering::SeqCst);
    }
}

pub fn enter_prompt() -> PromptGuard {
    PROMPTING.store(true, Ordering::SeqCst);
    PromptGuard
}

struct Signals {
    #[cfg(windows)]
    ctrl_c: CtrlC,
    #[cfg(windows)]
    ctrl_break: CtrlBreak,
    #[cfg(windows)]
    ctrl_close: CtrlClose,
    #[cfg(unix)]
    sigint: Signal,
    #[cfg(unix)]
    sigterm: Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(windows)]
            ctrl_c: ctrl_c()?,
            #[cfg(windows)]
            ctrl_break: ctrl_break()?,
            #[cfg(windows)]
            ctrl_close: ctrl_close()?,
            #[cfg(unix)]
            sigint: signal(SignalKind::interrupt())?,
            #[cfg(unix)]
            sigterm: signal(SignalKind::terminate())?,
        })
    }

    /// Waits for the next interrupt and returns its exit code (130 or 143).
    #[cfg(windows)]
    async fn recv(&mut self) -> Option<i32> {
        tokio::select! {
            signal = self.ctrl_c.recv() => signal.map(|()| 130),
            signal = self.ctrl_break.recv() => signal.map(|()| 130),
            // Like SIGTERM: no one is there to answer a prompt, and Windows
            // ends the process a few seconds later.
            signal = self.ctrl_close.recv() => signal.map(|()| 143),
        }
    }

    #[cfg(unix)]
    async fn recv(&mut self) -> Option<i32> {
        tokio::select! {
            signal = self.sigint.recv() => signal.map(|()| 130),
            signal = self.sigterm.recv() => signal.map(|()| 143),
        }
    }

    #[cfg(not(any(windows, unix)))]
    async fn recv(&mut self) -> Option<i32> {
        tokio::signal::ctrl_c().await.ok().map(|()| 130)
    }
}

pub struct Interrupt {
    signal: AtomicI32,
    token: CancellationToken,
}

impl Interrupt {
    pub fn install() -> Arc<Self> {
        let interrupt = Arc::new(Self { signal: AtomicI32::new(0), token: CancellationToken::new() });
        tokio::spawn({
            let interrupt = interrupt.clone();
            async move {
                let Ok(mut signals) = Signals::new() else { return };
                while let Some(code) = signals.recv().await {
                    let quiet = log::level() <= LogLevel::Quiet;
                    let already_interrupted =
                        interrupt.signal.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst).is_err();
                    if PROMPTING.load(Ordering::SeqCst) || already_interrupted {
                        let exit_code = if already_interrupted || code == 143 { code } else { 1 };
                        if !quiet {
                            eprintln!("\nExiting...");
                        }
                        restore();
                        ytdlp_cookies::remove();
                        process::exit(exit_code);
                    }
                    if !quiet {
                        eprintln!();
                    }
                    if code == 143 {
                        log_warn!("Termination signal received, Stopping download...");
                    } else {
                        log_warn!("User Interrupt, Stopping download...");
                    }
                    interrupt.token.cancel();
                }
            }
        });
        interrupt
    }

    #[cfg(test)]
    pub fn for_test(code: i32) -> Self {
        let interrupt = Self { signal: AtomicI32::new(code), token: CancellationToken::new() };
        interrupt.token.cancel();
        interrupt
    }

    pub fn is_set(&self) -> bool {
        self.signal.load(Ordering::SeqCst) != 0
    }

    pub fn terminated(&self) -> bool {
        self.signal.load(Ordering::SeqCst) == 143
    }

    /// Exit code for an interrupt: 143 on `SIGTERM`, 2 on user Ctrl-C.
    pub fn cancel_code(&self) -> i32 {
        if self.terminated() { 143 } else { 2 }
    }

    pub fn child_token(&self) -> CancellationToken {
        self.token.child_token()
    }

    /// Waits for `dur` measured by the wall clock unless interrupted first. Returns `false` if interrupted.
    pub async fn sleep(&self, dur: Duration) -> bool {
        sleep_wall_clock(&self.token, dur).await
    }
}
