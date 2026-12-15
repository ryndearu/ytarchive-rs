# AGENTS.md

Rust port of [dreammu/ytarchive](https://github.com/dreammu/ytarchive) (fork of [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive)), a YouTube livestream archiver: yt-dlp extracts URLs, ytarchive downloads fragments, ffmpeg muxes. `--sqlite` and `--recover-private` come from [CanOfSocks/livestream_dl](https://github.com/CanOfSocks/livestream_dl).

## Porting

- Match dreammu/ytarchive unless there's a reason not to: flags, defaults, file names (`.f{itag}.ts`, `{id}.f{itag}.state`, `{id}__XXXX` temp dirs), state format, log messages.
- Fix Go bugs instead of copying them. Record every fix and intentional change in `docs/CHANGES_FROM_GO.md` (Go did X, the port does Y).
- Don't port dead code (InnerTube, ytcfg, SAPISIDHASH, DASH, UMP); list it under "Not ported".
- Compare against `refs/` (gitignored): `git clone https://github.com/dreammu/ytarchive refs/dreammu-ytarchive`.

## Platforms

- Windows, Linux, macOS, each x64 and arm64. Every change builds and passes tests on all three.
- Names go through `util::sterilize_filename` (with a `NameStyle`), plus `util::portable_file_name` under `--windows-filenames`. A suffix longer than `.f{itag}.frag{seq}.ts` needs a larger `SUFFIX_ROOM` (`output::final_location` keeps paths within MAX_PATH).
- No Unix assumptions in code or tests: no hard-coded `/tmp` or `sh`, no unescaped paths in JSON. Gate platform code with `#[cfg(windows)]`/`#[cfg(unix)]` (see `console::setup`, `util::files::set_mode`).
- `rust-toolchain.toml` pins Rust; raise it in its own commit. If a dependency needs newer Rust, update `rust-version` in `Cargo.toml` and the README's "Building from source".
- TLS: rustls with `ring` and the OS certificate store. No OpenSSL. rustls stays pinned at `=0.23.47`: 0.23.48 and later deprecate `ring::default_provider()`.
- No custom allocator without measuring (mimalloc used 2–4× the memory).
- Tokio is `current_thread` (measured: less CPU and memory, as fast). Keep blocking work (files, SQLite) in `spawn_blocking`, or it stalls every download.
- Don't box rarely awaited futures (measured: not worth it).
- Keep panic unwinding: download code catches panicked workers, and `ConsoleGuard` restores the Windows console.

## Code

- One primary component/module per file. Shared types go in `src/types/`, updated before the feature using them.
- Split files >400 lines only when already editing them; report splits. Never refactor untouched files unless asked.
- Fix clippy warnings; no crate-wide `allow(...)`. Suppress false positives narrowly with `#[expect(..., reason = "...")]`. Delete unused code, deps, and obsolete tests.
- Dependencies via `cargo add`/`cargo remove`; never edit `Cargo.lock`.
- Update each direct dependency to its newest release within the same major version (`0.x` counts as major). Move to a new major version only when asked.
- No `unsafe` unless truly necessary; prefer a safe crate or wrapper. Lifting `#![forbid(unsafe_code)]` needs a good reason and a `// SAFETY:` comment per block.
- Outside tests: no `unwrap()`/`expect()` (use `?`), no unchecked indexing or slicing, no `let _ =` on a `Result` (handle or log it). Clippy enforces this (`[lints.clippy]` in `Cargo.toml`; `clippy.toml` exempts tests). Use `util::lock` for mutexes and `util::apply_mode` for permissions that may fail.
- Clear variable names.
- Import at file top, grouped: `std`, external, `crate::`. Keep one-off paths inline if short names are unclear (e.g., `std::env::temp_dir()`).
- Clone/shadow variables before `async move` blocks.
- Comments only for a non-obvious *why* (especially differences from Go) or an unseen contract (when data is copied, what `None` means, why a value is clamped). No summaries or section headers.
- Paths stay `OsString`/`PathBuf` until shown to a person, including in ffmpeg and yt-dlp arguments; `to_string_lossy` only for display.
- Cookies are read twice on purpose: `cookies` follows Go for our requests; `ytdlp_cookies/` mirrors yt-dlp's loader only to decide whether yt-dlp needs a repaired copy. Keep them separate.
- Never pass yt-dlp `--extractor-args`: a later `youtube:` set replaces the user's whole set (PO tokens, `player_client`).

## Testing

Before pushing, as separate commands (clippy is the typecheck; no `cargo check`). Filter `cargo test` unless the change is broad. If a quiet command fails, rerun only that target once without `-q`.

```sh
cargo fmt
cargo test -q
cargo clippy -q --all-targets -- -D warnings
```

- While working: tests for what changed (`cargo test -q <name>`) after each change, clippy after related changes; full suite only if the change is broad. Reuse passing checks while inputs are unchanged.
- Baseline only when a failure may predate your change; report such failures.
- Local binary: `cargo build --profile fast` (`target/fast/`).
- Keep tests essential: every option in "Usage and options", downloads and storage, quality/codec selection, file names, ffmpeg arguments, and parsing (URLs, yt-dlp output, watch pages, durations, cookies). None for logging, the progress line, help, versions, or small helpers.
- Bug fixes need no new test if types, existing tests, or a real run already cover them.
- Minor-feature tests only in `src/minor_tests.rs` (`#[cfg(test)] mod minor_tests;`, created with the first), so they can be deleted together.
- Download tests use the fake googlevideo server and helpers in `download/tests/`.
- Unit tests live with the module they call. A module in `src/` may be a single file with inline tests (`#[cfg(test)] mod tests { … }`) if both fit in 400 lines. Otherwise, and inside a folder, a module with tests is a folder with its own `tests.rs` (`db_sink/tests.rs`).
- Don't repeat a test for another input: add a case to a table-driven test, naming the case in each assert.
- Local HTTP servers and temp dirs come from `test_http.rs`.
- Download or mux changes also need a short real run (`--live-from now --capture-duration 10s -o '/tmp/x/%(id)s'`) checked with ffprobe.
- To fail fragments on a real stream, a `--ytdlp-path` wrapper rewrites googlevideo URLs to a local forwarding server (`http://127.0.0.1:PORT/HOST/…`).
- To move the wall clock without root (Linux), `LD_PRELOAD` a small shim over `clock_gettime(CLOCK_REALTIME)`; Rust's `SystemTime` goes through libc.
- Benchmarks: `--audio-url`/`--video-url` (`http://*.googlevideo.com/...&noclen=1&itag=N`) via `--proxy` to a local fake server, `--ffmpeg-path` a no-op, `--threads` (not `-t`). Keep runs short. A fake server writing headers and body separately needs `TCP_NODELAY`.
- On Windows a scripted Ctrl-C may never arrive (agent shells may ignore it): send Ctrl-Break, or call `SetConsoleCtrlHandler(NULL, FALSE)` in the launcher.
- List what isn't verified in `docs/NOT_TESTED.md` (never CI jobs); delete a line once verified.

## Download rules

- A live fragment is given up only while others download, while the stream is held at `MEMORY_LIMIT`, or once a `--capture-duration` download started its last fragment. Keep all three, or a download can wait forever.
- The state file may lag the data, never lead it: save state only after its fragment is stored.
- Don't merge a download that returned an error (merging moves data away from its state). `run/download.rs` treats every `download_stream` error as a storage error.
- No `sync_all` in `util::write_atomic`: 20× slower saves for no safer resume (`.ts` data isn't synced either).
- Measure on a slow disk before changing `wal_autocheckpoint` (`db_sink/mod.rs`); larger values make single inserts pause longer.
- Don't rename the SQLite `urls`/`meta` tables or keys without handling old databases; `--recover-private` reads them later.
- No index on `segments`: tried, resume wasn't faster and inserts were 7% slower.
- A prompt where an empty answer means "go ahead" must tell closed stdin from an empty line (`console::get_user_input` returns `""` for both) and treat closed stdin as "no".

## Working in the repo

- Grep to locate before Read when path is unknown; use offset/limit. Don't re-read a file after Edit. Cap noisy output with `| head`; use `| tail` for test/build failures. Never read lockfiles, dependency dirs, or build outputs.
- Git: `git status -s`, `git diff --stat`, `git log --oneline -n 20`.
- Delete temp files after pushing or before finishing.
- State completion in 1 sentence, then list only non-empty: failing tests, untested changes, file splits, skipped steps, assumptions.
- Keep code, comments, commits, issues, PRs, handoffs, and docs brief, in plain sentences; no long prose.

## Commits

- Title: `<type>(<scope>): <lowercase imperative summary>`, no period. Types: `feat`, `fix`, `refactor`, `test`, `docs`, `ci`, `chore`. Scope = module (`download`, `cli`), omitted for broad changes. `(#12)` only for PR commits. Releases: `chore: release 0.2.0`.
- Body: bullets of what changed, plus a paragraph on Go bugs fixed or behavior changes.
- One commit per completed step; each builds alone and updates the docs it affects (`README.md`, `docs/CHANGES_FROM_GO.md`, `docs/NOT_TESTED.md`, this file). Attach each docs change to the commit it comes from.
- Push only when asked. Never force-push or rewrite pushed history; unpushed commits may be reorganized, and a fix is folded into the unpushed commit it fixes. Never commit secrets.
- Before pushing, check each message against its diff and drop lines that no longer match.
- Do everything a handoff asks, including PR descriptions and questions for the user.

## Releases and CI

- **Release:** push a `v*` tag (suffixed = prerelease). Workflows default to `contents: read`; only `publish` jobs get `contents: write`.
- **Nightly** (`nightly.yml`): manual, Windows x64 and Linux x64. Pick targets in `build.yml`'s list, not a matrix `exclude` (an `include` brings excluded ones back).
- A tag sets `YTARCHIVE_VERSION`, so `build.rs` omits the commit.
- **CI** (`ci.yml`): add new build or check files to its `paths`.
- **Audit** (`audit.yml`): add new permissive licenses to `deny.toml`.

## Map

Flow: `main` → `cli` → `run` → `prepare` → `download` → `finish`.

| Path | Does |
|---|---|
| `main.rs` | Startup checks (template, yt-dlp present), then `run::start` |
| `cli/` | clap flags (Go names), `args` rewrites `-threads`-style flags, `resolve` builds `Options` |
| `types/` | Shared types: `Options`, fragments and `FragmentUrl`, `player_response`, state, yt-dlp output |
| `run/` | `mod` (one run, or the `--monitor-channel` loop; streams and start sequence), `download` (paths, tasks, hand-off to `finish`) |
| `prepare/` | Input URL → formats and stream facts (extraction, direct googlevideo URLs, kept databases) |
| `input_url` | Classifies the command-line URL |
| `video_info/` | Status, metadata, URLs, scheduled waits: `watch_mode` (default), `ytdlp_mode` (`--ytdlp-info`), `player` (watch page), `wait` (scheduled streams), `channel` (channel `/live`) |
| `watch_page` | Embedded JSON from watch and `/streams` pages |
| `ytdlp/` | `command` (runs yt-dlp: arguments, timeout, retries, errors), `mod` (parses its JSON, probes `X-Head-Seqnum`) |
| `formats` | Quality and codec selection |
| `live_from` | `--live-from`/`--start-delay` sequence math, duration parsing |
| `session/` | Per-stream shared state: URLs, live/unavailable flags, refreshes (`periodic`: 5-hour refresh) |
| `stream_meta` | Filename-template values and file metadata |
| `download/` | `mod` (`StreamParams`, `MEMORY_LIMIT`, `StateSaver`), `stream` (workers → sink), `worker` (dispatch), `fragment` (one request and its retries), `recovery` (`--recover-private`), `sink/` (`ts` writer, strips `sidx`/`ftyp` so fragments concatenate), `db_sink/` (SQLite) |
| `finish/` | Ctrl-C choices, moves, `merge` (normal end) |
| `mux` | ffmpeg command |
| `output/` | Final/temp paths, state files, cleanup |
| `http/`, `cookies`, `ytdlp_cookies/` | HTTP client; cookies for our requests; repaired copy for yt-dlp |
| `util/` | Files (permissions, Windows retries, atomic writes), filenames, locks, sleeps |
| `log.rs`, `interrupt.rs`, `console.rs`, `error.rs` | Go-style logs, signals, Windows console and stdin prompts, crate error type |
| `test_http.rs` | Test HTTP server and `TestDir` |
