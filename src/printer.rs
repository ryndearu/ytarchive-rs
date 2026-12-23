//! Prints from a thread of its own, so a terminal that stops reading (Ctrl-S,
//! a hung SSH connection) doesn't stop the downloads too. Write errors are
//! ignored, as in Go: `println!` panics on them, e.g. once `| head` has ended.

use std::io::{self, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use crate::log_warn;

/// Texts waiting for a terminal that doesn't read; more are dropped.
const BACKLOG: usize = 1024;
/// How long `flush` waits for such a terminal.
const FLUSH_WAIT: Duration = Duration::from_secs(1);

enum Job {
    Stdout(String),
    Stderr(String),
    /// Answered once everything before it is printed.
    Flush(Sender<()>),
}

static JOBS: OnceLock<SyncSender<Job>> = OnceLock::new();
/// Lines dropped since the last message about them.
static DROPPED: AtomicUsize = AtomicUsize::new(0);

/// Prints what is left when dropped.
pub struct Printer;

impl Drop for Printer {
    fn drop(&mut self) {
        flush();
    }
}

pub fn start() -> Printer {
    let (sender, receiver) = mpsc::sync_channel(BACKLOG);
    // Without the thread, `print` writes directly.
    if thread::Builder::new().name("printer".into()).spawn(move || run(&receiver)).is_ok() {
        JOBS.get_or_init(|| sender);
    }
    Printer
}

fn run(jobs: &Receiver<Job>) {
    loop {
        let job = jobs.try_recv().or_else(|_| {
            // Only with an empty backlog, or this could be dropped as well.
            let dropped = DROPPED.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                log_warn!("The terminal stopped reading for a while; {dropped} line(s) could not be shown.");
            }
            jobs.recv()
        });
        match job {
            Ok(job) => write(job),
            Err(_) => break,
        }
    }
}

#[expect(clippy::print_stdout, clippy::print_stderr, reason = "only the macros' output is captured by the tests")]
fn write(job: Job) {
    fn write_to(mut stream: impl Write, text: &str) {
        // There's nowhere left to report an error to.
        stream.write_all(text.as_bytes()).and_then(|()| stream.flush()).ok();
    }
    match job {
        Job::Stdout(text) if cfg!(test) => print!("{text}"),
        Job::Stderr(text) if cfg!(test) => eprint!("{text}"),
        Job::Stdout(text) => write_to(io::stdout(), &text),
        Job::Stderr(text) => write_to(io::stderr(), &text),
        Job::Flush(done) => {
            // An error means `flush` stopped waiting.
            done.send(()).ok();
        }
    }
}

fn print(job: Job) {
    match JOBS.get() {
        Some(jobs) => {
            // Updates of the progress line don't end in a newline.
            if let Err(TrySendError::Full(Job::Stdout(text) | Job::Stderr(text))) = jobs.try_send(job)
                && text.ends_with('\n')
            {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        None => write(job),
    }
}

pub fn stdout(text: impl Into<String>) {
    print(Job::Stdout(text.into()));
}

pub fn stderr(text: impl Into<String>) {
    print(Job::Stderr(text.into()));
}

/// `flush` for before a prompt or a program that prints too: other recordings
/// go on while it waits.
#[expect(clippy::disallowed_methods, reason = "logs nothing")]
pub async fn flush_async() {
    // An error means the runtime is shutting down.
    tokio::task::spawn_blocking(flush).await.ok();
}

/// Waits until everything is printed, for before the exit. It blocks every
/// download, so use `flush_async` elsewhere.
pub fn flush() {
    let (done, printed) = mpsc::channel();
    print(Job::Flush(done));
    // An error means the terminal doesn't read.
    printed.recv_timeout(FLUSH_WAIT).ok();
}
