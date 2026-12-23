//! Signal handling for the whole program: the first interrupt (`SIGINT` /
//! `SIGTERM` on Unix, Ctrl-C / Ctrl-Break on Windows) stops the current
//! download gracefully; a second one exits immediately, like Go's
//! `signal.Reset`. Prompts exit immediately on the first signal.

use std::io;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
#[cfg(windows)]
use tokio::signal::windows::{CtrlBreak, CtrlC, CtrlClose, ctrl_break, ctrl_c, ctrl_close};
use tokio_util::sync::CancellationToken;

use crate::types::LogLevel;
use crate::util::sleep_wall_clock;
use crate::{console, log, log_warn, printer, ytdlp_cookies};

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
}

pub struct Interrupt {
    signal: AtomicI32,
    token: CancellationToken,
}

impl Interrupt {
    #[expect(clippy::disallowed_methods, reason = "belongs to the whole program, not one stream")]
    pub fn install() -> Arc<Self> {
        let interrupt = Arc::new(Self { signal: AtomicI32::new(0), token: CancellationToken::new() });
        tokio::spawn({
            let interrupt = interrupt.clone();
            async move {
                let mut signals = match Signals::new() {
                    Ok(signals) => signals,
                    Err(error) => {
                        log_warn!(
                            "Ctrl-C can't be handled ({error}): it will end ytarchive at once, without merging. Run the same command again to resume."
                        );
                        return;
                    }
                };
                while let Some(code) = signals.recv().await {
                    let quiet = log::level() <= LogLevel::Quiet;
                    let already_interrupted =
                        interrupt.signal.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst).is_err();
                    if PROMPTING.load(Ordering::SeqCst) || already_interrupted {
                        let exit_code = if already_interrupted || code == 143 { code } else { 1 };
                        if !quiet {
                            printer::stderr("\nExiting...\n");
                        }
                        printer::flush();
                        console::restore();
                        ytdlp_cookies::remove();
                        process::exit(exit_code);
                    }
                    if !quiet {
                        printer::stderr("\n");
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

    /// Already interrupted with `code`, or not yet with 0.
    #[cfg(test)]
    pub fn for_test(code: i32) -> Self {
        let interrupt = Self { signal: AtomicI32::new(code), token: CancellationToken::new() };
        if code != 0 {
            interrupt.token.cancel();
        }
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
