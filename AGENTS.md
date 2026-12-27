# AGENTS.md

Rust port of [dreammu/ytarchive](https://github.com/dreammu/ytarchive) (fork of [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive)), a YouTube livestream archiver: yt-dlp extracts URLs, ytarchive downloads fragments, ffmpeg muxes. `--sqlite` and `--recover-private` come from [CanOfSocks/livestream_dl](https://github.com/CanOfSocks/livestream_dl).

## Porting

- Match dreammu/ytarchive by default: flags, defaults, file names (`.f{itag}.ts`, `{id}.f{itag}.state`, `{id}__XXXX` temp dirs), state format, log messages.
- Fix Go bugs, don't copy them. Log every fix or intentional change in `docs/CHANGES_FROM_GO.md` (Go did X, the port does Y).
- Don't port dead code (InnerTube, ytcfg, SAPISIDHASH, DASH, UMP); list it under "Not ported".
- Reference copy (gitignored): `git clone https://github.com/dreammu/ytarchive refs/dreammu-ytarchive`.

## Platforms

- Windows, Linux, macOS, each x64 and arm64. Every change must build and pass tests on all three.
- File names go through `util::sterilize_filename` (`NameStyle`), plus `util::portable_file_name` with `--windows-filenames`. A suffix longer than `.f{itag}.frag{seq}.ts` needs a bigger `SUFFIX_ROOM` (`output::final_location` keeps paths within MAX_PATH).
- On Windows, find programs by name only as `.exe` (`util::find_executable`): a `.cmd` or `.bat` on `PATH` could be anyone's.
- No Unix assumptions in code or tests (hard-coded `/tmp` or `sh`, unescaped paths in JSON). Gate platform code with `#[cfg(windows)]`/`#[cfg(unix)]` (e.g. `console::setup`, `util::files::set_mode`).
- `rust-toolchain.toml` pins the oldest supported Rust, for CI too; releases and nightlies build with the version pinned in `build.yml` (1.101.0). Raise the oldest one only if a dependency or the code needs newer Rust, in its own commit, together with `rust-version` in `Cargo.toml` and README's "Building from source".
- TLS: rustls with `ring` and the OS certificate store, no OpenSSL. rustls 0.23.48+ deprecates `ring::default_provider()`; `http.rs` silences that.
- `.cargo/config.toml` builds SQLite without the parts `download/db_sink.rs` doesn't use (JSON, full-text search, R-tree); remove the flag there before using one.
- Fragment servers speak only HTTP/1.1 and send no `Content-Length`, so HTTP/2 settings don't affect downloads; benchmark with chunked bodies.
- Measured, keep as is: Tokio `current_thread` (less CPU and memory, same speed), the default allocator (mimalloc used 2–4× the memory), unboxed rarely awaited futures, `opt-level = "s"` (SQLite too), `bytes()` for bodies without a size.
- Blocking work (files, SQLite) goes in `spawn_blocking`, or it stalls every download. Single lookups have helpers: `util::exists`, `util::resolve_program`, `util::apply_mode_async`.
- Several recordings can run at once (`run/mod`, `run/monitor`): spawn their tasks with `log::spawn_for_stream`, `log::spawn_in_set`, and `log::spawn_blocking`, or log lines lose the stream's ID (clippy checks all but `JoinSet::spawn_local`, which needs `log::for_stream`).
- Print only through `log` and `printer`: `println!` panics once `| head` has ended, and waits for a frozen terminal. Call `printer::flush_async` before a prompt or a program that prints.
- Keep panic unwinding: download code catches panicked workers, and `ConsoleGuard` restores the Windows console.

## Code

- One primary module per file. Split >800-line files only while editing; report splits. Don't refactor untouched files unless asked.
- Shared types live in `src/types/`; update them before the feature using them.
- No clippy warnings and no crate-wide `allow(...)`; silence false positives narrowly with `#[expect(..., reason = "...")]`. Delete unused code, deps, and obsolete tests.
- Dependencies: `cargo add`/`cargo remove`, never edit `Cargo.lock`. Keep each at its newest release within its major (`0.x` counts as major); new majors only when asked.
- No `unsafe` unless truly necessary (prefer a safe crate). Lifting `#![forbid(unsafe_code)]` needs a good reason and a `// SAFETY:` comment per block.
- Outside tests: no `unwrap()`/`expect()` (use `?`), `panic!`, `unreachable!`, `todo!`, or `dbg!`, unchecked indexing or slicing, or `let _ =` on a `Result` (handle or log it). Enforced by `[lints.clippy]` in `Cargo.toml`; `clippy.toml` exempts tests and lists functions that have a replacement here (`fs::rename`, `tokio::spawn`, …). Use `util::lock` for mutexes and `util::apply_mode` for permissions that may fail.
- Clear names. Imports at file top, grouped `std`, external, `crate::`; short one-off paths may stay inline (`std::env::temp_dir()`). Clone/shadow before `async move`.
- Comments only for a non-obvious why (especially Go differences) or a hidden contract (data copied, what `None` means, why a value is clamped). No summaries or section headers.
- Times stay in UTC (Unix seconds) until shown to a person: logs, file names, and metadata are local (`util::to_local`).
- Paths stay `OsString`/`PathBuf` until shown to a person, ffmpeg and yt-dlp arguments included; `to_string_lossy` only for display.
- Never pass yt-dlp `--extractor-args`: a later `youtube:` set replaces the user's whole set (PO tokens, `player_client`).

## Testing

Before pushing, run separately (clippy is the typecheck; no `cargo check`):

```sh
cargo fmt
cargo test -q --profile fast
cargo clippy -q --all-targets --profile fast -- -D warnings
```

- While working: `cargo test -q --profile fast <name>` after each change, clippy after related changes, full suite only for broad changes. Reuse passing checks while inputs are unchanged. If a quiet command fails, rerun only that target once without `-q`.
- Run a baseline only if a failure may predate your change; report it.
- Local binary: `cargo build --profile fast` (`target/fast/`), unoptimized.
- Test only downloads, storage, muxing, and what fails silently or is hard to trigger: quality and start selection, Windows and long file names, yt-dlp output and errors, watch pages, cookies, invalid options. Check the rest (option values, URL forms, yt-dlp arguments, logging, help, small helpers) with a real run.
- Bug fixes need no new test if types, existing tests, or a real run already cover them.
- Unit tests sit with their module. A module, in `src/` or inside a folder, may keep inline tests (`#[cfg(test)] mod tests { … }`) if the file fits in 800 lines. Otherwise it's a folder with its own `tests.rs` (`finish/tests.rs`).
- For another input, add a case to a table-driven test (named in each assert), not a new test.
- Helpers: `test_http.rs` (HTTP servers, temp dirs), `download/tests/` (fake googlevideo server).
- Download or mux changes also need a short real run (`--live-from now --capture-duration 15s -o '/tmp/x/%(id)s' URL 144p/240p/360p`) checked with ffprobe. Never capture more than 15 seconds, use the lowest quality, and run it in the background while going on.
- Failing fragments on a real stream: a `--ytdlp-path` wrapper rewrites googlevideo URLs to a local forwarding server (`http://127.0.0.1:PORT/HOST/…`).
- Moving the wall clock without root (Linux): `LD_PRELOAD` a shim over `clock_gettime(CLOCK_REALTIME)` (Rust's `SystemTime` uses libc).
- Windows: a scripted Ctrl-C may never arrive; send Ctrl-Break, or call `SetConsoleCtrlHandler(NULL, FALSE)` in the launcher.
- Benchmarks (keep short): a `--ytdlp-path` wrapper whose URLs (`...&noclen=1&itag=N`) point to a local fake server, a no-op `--ffmpeg-path`, `--threads` (not `-t`). A fake server writing headers and body separately needs `TCP_NODELAY`.
- `docs/NOT_TESTED.md` lists what isn't verified (never CI jobs); delete a line once verified.

## Download rules

- Give up a live fragment only while others download or YouTube still serves newer ones (`oldest::served_after`), while the stream is held at `MEMORY_LIMIT`, or once a `--capture-duration` download started its last fragment. Remove none of these, or a download can wait forever.
- Check whether a fragment is still served with a one-byte GET (`Range: bytes=0-0`): YouTube answers HEAD with 200 for any (`download/oldest.rs`).
- State may lag the data, never lead it: save state only after its fragment is stored.
- Never merge a download that returned an error (merging moves data away from its state); `run/download.rs` treats every `download_stream` error as a storage error.
- Never delete `.ts` files on ffmpeg's exit code 0 alone: it stops at bad data without an error, so `finish/merge.rs` also compares sizes (`cut_short`).
- No `sync_all` in `util::write_atomic`: saves get 20× slower and resume gets no safer (`.ts` data isn't synced either).
- Measure on a slow disk before changing `wal_autocheckpoint` (`download/db_sink.rs`); larger values make single inserts pause longer.
- Keep WAL: `journal_mode = TRUNCATE` writes 30% less at the same speed on SSDs, but was about 70% slower on a simulated SD card.
- Move a database together with its `-wal` file, which can hold fragments: after a crash, and after a normal close too (`skip_last_checkpoint`).
- No larger SQLite pages (16 and 64 KiB tried: no faster, and slower for 64 KB fragments).
- Renaming the SQLite `urls`/`meta` tables or keys needs handling for old databases; `--recover-private` reads them later.
- No index on `segments` (tried: resume no faster, inserts 7% slower).
- A prompt where an empty answer means "go ahead" must tell closed stdin from an empty line (`console::get_user_input` returns `""` for both) and treat closed stdin as "no".

## Working in the repo

- Grep before Read when the path is unknown; use offset/limit; don't re-read after Edit. Cap output (`| head`; `| tail` for failures). Never read lockfiles, dependency dirs, or build outputs.
- Git: `git status -s`, `git diff --stat`, `git log --oneline -n 20`.
- Delete temp files after pushing or before finishing.
- Report completion in 1 sentence, then only non-empty lists: failing tests, untested changes, file splits, skipped steps, assumptions.
- Keep code, comments, commits, issues, PRs, handoffs, and docs brief and plain.

## Commits

- Title: `<type>(<scope>): <lowercase imperative summary>`, no period. Types: `feat`, `fix`, `refactor`, `test`, `docs`, `ci`, `chore`. Scope is the module (`download`, `cli`), omitted for broad changes. `(#12)` only for PR commits. Releases: `chore: release 0.2.0`.
- Body: bullets of what changed, then a paragraph on Go bugs fixed or behavior changes.
- One commit per completed step. Each builds alone and carries the docs it affects (`README.md`, `docs/CHANGES_FROM_GO.md`, `docs/NOT_TESTED.md`, this file).
- Push only when asked; never commit secrets. Never force-push or rewrite pushed history. Unpushed commits may be reorganized; fold a fix into the unpushed commit it fixes.
- Before pushing, check each message against its diff and drop stale lines.
- Do everything a handoff asks, including PR descriptions and questions for the user.

## Releases and CI

- Release: push a `v*` tag (suffixed = prerelease). The tag sets `YTARCHIVE_VERSION`, so `build.rs` omits the commit. Before it, update the Firefox version in `http.rs` (`USER_AGENT`) and `docs/CHANGES_FROM_GO.md`.
- Workflows default to `contents: read`; only `publish` jobs get `contents: write`.
- `nightly.yml`: manual, Windows x64 and Linux x64. It deletes the old nightly before publishing, so a failed publish leaves none until the next run. Pick targets in `build.yml`'s list, not a matrix `exclude` (an `include` brings excluded ones back).
- `ci.yml`: add new build or check files to its `paths`.
- `audit.yml`: add new permissive licenses to `deny.toml`.

## Map

Flow: `main` → `cli` → `run` → `prepare` → `download` → `finish`.

| Path | Does |
|---|---|
| `main.rs` | Log and console setup; checks before any network work (template, programs, qualities, cookies), then `run::start` |
| `cli/` | clap flags (Go names), `args` rewrites `-threads`-style flags, `resolve` builds `Options` |
| `types/` | Shared types: `Options`, fragments and `FragmentUrl`, `player_response`, state, yt-dlp output |
| `run/` | `mod` (one run, or all live streams with `--simultaneous-streams`; streams and start sequence), `monitor` (`--monitor-channel`; searches while muxing, and while recording with `--simultaneous-streams`), `download` (paths, tasks, hand-off to `finish`) |
| `prepare` | Input URL → formats and stream facts (extraction, kept databases) |
| `input_url` | Completes and classifies the command-line URL; builds watch URLs |
| `video_info/` | Status, metadata, URLs: `watch_mode` (default), `ytdlp_mode` (`--ytdlp-info`, or when the watch page can't be read), `player` (watch page), `wait` (scheduled streams), `channel` (channel `/live`) |
| `watch_page` | Embedded JSON from watch and `/streams` pages |
| `ytdlp` | Runs yt-dlp (arguments, timeout, retries, errors), parses its JSON, probes `X-Head-Seqnum` |
| `formats` | Quality and codec selection |
| `live_from` | `--live-from`/`--start-delay` sequence math, duration and clock time parsing |
| `session` | Per-stream shared state: URLs, live/unavailable flags, refreshes (every 5 hours) |
| `stream_meta` | Filename-template values and file metadata |
| `download/` | `mod` (`StreamParams`, `CaptureUntil`, `MEMORY_LIMIT`, `StateSaver`), `stream` (workers → sink), `worker` (dispatch), `fragment` (one request, also used by `recovery`, and its retries), `oldest` (which fragments are still served), `recovery` (`--recover-private`), `sink/` (`ts` writer, strips `sidx`/`ftyp` so fragments concatenate), `db_sink` (SQLite) |
| `finish/` | Ctrl-C choices, moves, `merge` (normal end; muxes straight from the temp folder when it can) |
| `mux` | ffmpeg command; pipes a database to it |
| `output` | Final/temp paths, state files, cleanup |
| `http`, `cookies` | HTTP client; cookies for our requests, and the lock other ytarchive programs wait for before running yt-dlp |
| `util/` | `files` (permissions, Windows retries, atomic writes), `filename`, `backoff` (failing channel checks), locks, sleeps |
| `log.rs`, `printer.rs`, `interrupt.rs`, `console.rs`, `error.rs` | Go-style logs (with stream IDs while several record) and the progress line; the printing thread; signals; console setup, keeping the PC awake, and stdin prompts; crate error type |
| `test_http.rs` | Test HTTP server and `TestDir` |
