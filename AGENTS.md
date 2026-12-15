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
- No Unix assumptions in code or tests: no hard-coded `/tmp` or `sh`, no unescaped paths in JSON. Gate platform code with `#[cfg(windows)]`/`#[cfg(unix)]` (see `platform.rs`, `util::files::set_mode`).
- `rust-toolchain.toml` pins Rust; raise it in its own commit. If a dependency needs newer Rust, update `rust-version` in `Cargo.toml` and the README's "Building from source".
- TLS: rustls with `ring` and the OS certificate store. No OpenSSL. rustls stays pinned at `=0.23.47`: 0.23.48 and later deprecate `ring::default_provider()`.
- No custom allocator without measuring (mimalloc used 2–4× the memory).
- Tokio is `current_thread`: ~30% less CPU and up to 6 MiB less memory than multi-thread, as fast at 20 ms latency (13–18% slower with `-t 4` only on a zero-latency local server). Keep blocking work (files, SQLite) in `spawn_blocking`, or it stalls every download.
- Boxing rarely awaited futures isn't worth it: the URL refresh is 2.6 KiB of each worker's 6.6 KiB future.
- Keep panic unwinding: download code catches panicked workers, and `ConsoleGuard` restores the Windows console.

## Code

- One module per file. Shared types go in `src/types/`, updated before the feature using them.
- Split a file over 400 lines only when editing it, and say so in the commit. Don't refactor untouched files unless asked.
- No crate-wide `allow(...)`. Fix clippy findings; suppress only false positives, narrowly, with `reason`. Remove unused code, dependencies, and their tests.
- Dependencies via `cargo add`/`cargo remove`; never hand-edit `Cargo.lock`.
- Update each direct dependency to its newest release within the same major version (`0.x` counts as major). Move to a new major version only when asked.
- No `unsafe` unless truly necessary; prefer a safe wrapper. Lifting `#![forbid(unsafe_code)]` needs a good reason and a `// SAFETY:` comment per block.
- Outside tests: no `unwrap()`/`expect()` (use `?`), no unchecked indexing or slicing, no `let _ =` on a `Result`. Clippy enforces this (`[lints.clippy]` in `Cargo.toml`; `clippy.toml` exempts tests). Use `util::lock` for mutexes and `util::apply_mode` for permissions that may fail.
- Full-word names (`sequence`, not `sq`), closure parameters too.
- Import with `use` (std, external, `crate::`): `Duration::from_secs(5)`. A one-off may stay inline if the short name is unclear (`std::env::temp_dir()`).
- Clone into a spawned async block under the same name: `tokio::spawn({ let session = session.clone(); async move { … } })`.
- Comments only for a non-obvious *why* (especially differences from Go) or an unseen contract (when data is copied, what `None` means, why a value is clamped). No summaries or section headers.
- Paths stay `OsString`/`PathBuf` until shown to a person, including in ffmpeg and yt-dlp arguments; `to_string_lossy` only for display.
- Cookies are read twice on purpose: `cookies.rs` follows Go for our requests; `ytdlp_cookies/` mirrors yt-dlp's loader only to decide whether yt-dlp needs a repaired copy. Keep them separate.
- Never pass yt-dlp `--extractor-args`: a later `youtube:` set replaces the user's whole set (PO tokens, `player_client`). `skip=hls` saved no measurable time anyway.

## Testing

Before pushing, as separate commands (clippy is the typecheck; no `cargo check`). If a quiet command fails, rerun only that target once without `-q`.

```sh
cargo fmt
cargo test -q
cargo clippy -q --all-targets -- -D warnings
```

- While working: tests for what changed (`cargo test <name>`) after each change, clippy after related changes, the full suite for broad changes and before pushing. A passing run stays valid while its inputs don't change.
- Baseline only when a failure may predate your change; report such failures.
- Local binary: `cargo build --profile fast` (`target/fast/`).
- Keep tests essential: every option in "Usage and options", downloads and storage, quality/codec selection, file names, ffmpeg arguments, and parsing (URLs, yt-dlp output, watch pages, durations, cookies). None for logging, the progress line, help, versions, or small helpers.
- Minor-feature tests only in `src/minor_tests.rs` (`#[cfg(test)] mod minor_tests;`, created with the first), so they can be deleted together.
- Download tests use the fake googlevideo server in `download/tests/` (`mod.rs`, `retry.rs`, `resume.rs`, `sqlite.rs`, `recovery.rs`), built from the helpers in `tests/mod.rs` (`session_for`, `download_quickly`, `assert_output`, `assert_complete`, `stored_database`, `fail_inserts`, `forbidden_from`).
- Unit tests live with the module they call (a `DbSink` test in `db_sink/tests.rs`).
- Don't repeat a test for another input: add a case to a table-driven test, naming the case in each assert.
- Local HTTP servers and temp dirs come from `test_http.rs` (`serve`, `path`, `response`, `client`, `TestDir`).
- Network tests are `#[ignore]` and run by hand against a 24/7 stream: `YTDLP_TEST_OPTS="--js-runtimes node" cargo test -- --ignored` (drop the variable with deno).
- Download or mux changes also need a short real run (`--live-from now --capture-duration 10s -o '/tmp/x/%(id)s'`) checked with ffprobe.
- To fail fragments on a real stream (5xx, 429, 403, never arriving), put a local server in between: a `--ytdlp-path` wrapper rewrites googlevideo URLs to `http://127.0.0.1:PORT/HOST/…`, and the server forwards the rest (GET and HEAD).
- Benchmarks without yt-dlp: direct `--audio-url`/`--video-url` (`http://*.googlevideo.com/...&noclen=1&itag=N`) through `--proxy` to a local fake server, with `--ffmpeg-path` set to a no-op to time ytarchive alone. Set threads with `--threads` (`-t` is `--thumbnail`). Keep runs short.
- On Windows a scripted Ctrl-C may never arrive (agent shells may ignore it): send Ctrl-Break, or call `SetConsoleCtrlHandler(NULL, FALSE)` in the launcher.
- List what isn't verified in `docs/NOT_TESTED.md` (never CI jobs); delete a line once verified.

## Download rules

- A live fragment is given up only while others download, while the stream is held at `MEMORY_LIMIT`, or once a `--capture-duration` download started its last fragment. Keep all three, or a download can wait forever.
- The state file may lag the data, never lead it: save state only after its fragment is stored.
- Don't merge a download that returned an error (merging moves data away from its state). `run/download.rs` treats every `download_stream` error as a storage error.
- No `sync_all` in `util::write_atomic` (tried, reverted): state saves went from ~0.03 to 0.6 ms per fragment for no safer resume, since `.ts` data isn't synced and `TsSink::resume` restarts when the file is shorter than its state.
- Measure on a slow disk before changing `wal_autocheckpoint` (`db_sink/mod.rs`); larger values make single inserts pause longer.
- Don't rename the SQLite `urls`/`meta` tables or keys without handling old databases; `--recover-private` reads them later.
- No index on `segments` (tried `(seq, LENGTH(data))`): the resume scan wasn't faster even from a cold cache, since large rows keep little on the table's pages, and inserts were 7% slower.
- A prompt where an empty answer means "go ahead" must tell closed stdin from an empty line (`prompt::get_user_input` returns `""` for both) and treat closed stdin as "no".

## Working in the repo

- Grep before opening files; read only what you need (`offset`/`limit`); cap output (`| head`, `| tail` for failures). Don't re-read after editing. Never read lockfiles or build outputs.
- Git: `git status -s`, `git diff --stat`, `git log --oneline -n 20`.
- Delete temp files and folders you made after pushing or before finishing.
- Report completion in one sentence, then only what applies: failing tests, untested changes, file splits, skipped steps, assumptions.
- Keep code, comments, commits, issues, PRs, handoffs, and docs brief but in plain sentences.

## Commits

- Title: `<type>(<scope>): <lowercase imperative summary>`, no period. Types: `feat`, `fix`, `refactor`, `test`, `docs`, `ci`, `chore`. Scope = module (`download`, `cli`), omitted for broad changes. `(#12)` only for PR commits. Releases: `chore: release 0.2.0`.
- Body: bullets of what changed, plus a paragraph on Go bugs fixed or behavior changes.
- One commit per completed step; each builds alone and updates the docs it affects (`README.md`, `docs/CHANGES_FROM_GO.md`, `docs/NOT_TESTED.md`, this file). Attach each docs change to the commit it comes from.
- Push only when asked. Never force-push or rewrite pushed history; unpushed commits may be reorganized, and a fix is folded into the unpushed commit it fixes. Never commit secrets.
- Before pushing, check each message against its diff and drop lines that no longer match.
- Do everything a handoff asks, including PR descriptions and questions for the user.

## Releases and CI

- **Release:** push a `v*` tag. `release.yml` builds x64 and arm64 for every OS and uploads the zips plus `SHA256SUMS`. A suffixed tag (`v1.2.0-rc.1`) is a prerelease, others Latest. Workflows default to `contents: read`; only `publish` jobs get `contents: write` (build jobs run `build.rs`, proc macros, and third-party actions).
- **Nightly** (`nightly.yml`): manual, on `main`. Builds Windows x64 and Linux x64, stages a draft, then replaces the `nightly` prerelease so its date refreshes. Pick targets in `build.yml`'s list, not a matrix `exclude` (an `include` brings excluded ones back).
- Both list commits since the last `v*` tag with `.github/changelog.sh` (stable releases skip earlier release candidates) and build with `build.yml`: one zip per platform, `ytarchive_<windows|linux|macos>_<x64|arm64>.zip`, holding only the executable, each built natively (arm64 Linux on GitHub's arm64 runner). A tag sets `YTARCHIVE_VERSION` for `build.rs`, which then omits the commit; commit and date come from git.
- **CI** (`ci.yml`): pushes and PRs to `main` touching code or build/check files (add new ones to its `paths`). Tests on Windows x64 and Linux x64; macOS and arm64 build only in releases.
- **Audit** (`audit.yml`): cargo-deny (`deny.toml`). Vulnerabilities, unlisted licenses, or non-crates.io sources fail; "unmaintained" and "unsound" warn. Add new permissive licenses to the list.

## Map

Flow: `main` → `cli` → `monitor` → `run` → `prepare` → `download` → `finish`.

| Path | Does |
|---|---|
| `main.rs` | Startup checks (template, yt-dlp present), then `monitor` |
| `cli/` | clap flags (Go names), `args` rewrites `-threads`-style flags, `resolve` builds `Options` |
| `types/` | Shared types: `Options`, fragments and `FragmentUrl`, `player_response`, state, yt-dlp output |
| `monitor.rs` | One run, or the `--monitor-channel` loop |
| `run/` | One stream: `start` (streams and start sequence), `download` (paths, tasks, hand-off to `finish`) |
| `prepare/` | Input URL → formats and stream facts (extraction, direct googlevideo URLs, kept databases) |
| `input_url.rs` | Classifies the command-line URL |
| `video_info/` | Status, metadata, URLs, scheduled waits: `watch_mode` (default), `ytdlp_mode` (`--ytdlp-info`), `player/` (watch page, channel `/live`, offline), `wait` |
| `watch_page.rs` | Embedded JSON from watch and `/streams` pages |
| `ytdlp/` | Runs yt-dlp (`args`), parses its JSON, `probe` reads `X-Head-Seqnum` |
| `formats/` | Quality and codec selection |
| `live_from.rs`, `duration.rs` | `--live-from`/`--start-delay` sequence math, duration parsing |
| `session/` | Per-stream shared state: URLs, live/unavailable flags, refreshes (`periodic`: 5-hour refresh) |
| `download/` | `stream` (workers → sink), `worker` (dispatch), `fragment` (one request), `retry`, `recovery` (`--recover-private`), `sink/` (`ts` writer), `db_sink/` (SQLite; `export` streams rows over 1 MiB in parts), `state_saver` |
| `mp4_atoms.rs` | Strips `sidx`/`ftyp` so fragments concatenate |
| `finish/` | Ctrl-C choices, moves, `merge` (normal end) |
| `mux/` | ffmpeg command |
| `output/` | Final/temp paths, state files, cleanup |
| `http/`, `cookies.rs`, `ytdlp_cookies/` | HTTP client; cookies for our requests; repaired copy for yt-dlp |
| `util/` | Files (permissions, Windows retries, atomic writes), filenames, locks, sleeps |
| `log.rs`, `prompt.rs`, `interrupt.rs`, `platform.rs` | Go-style logs, stdin prompts, signals, Windows console |
| `test_http.rs` | Test HTTP server and `TestDir` |
