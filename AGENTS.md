# AGENTS.md

Rust port of [dreammu/ytarchive](https://github.com/dreammu/ytarchive) (fork of [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive)), a YouTube livestream archiver: yt-dlp extracts URLs, ytarchive downloads fragments, ffmpeg muxes. `--sqlite` and `--recover-private` come from [CanOfSocks/livestream_dl](https://github.com/CanOfSocks/livestream_dl).

## Read first

Before working on one of these, read its section in `docs/DEVELOPMENT.md` (`grep -n '^## '`), or recordings can be lost.

| Working on | Section |
|---|---|
| `download/`, `finish/`, state files, SQLite | Downloads and storage |
| `run/`, signals, prompts, yt-dlp arguments | Running and prompts |
| File names, Windows, TLS, Rust version, SQLite build | Platforms and builds |
| Failing fragments, clock changes, Ctrl-C on Windows | Test tricks |
| Releases, workflows, `deny.toml` | Releases and CI |
| Speed, memory, benchmarks | Performance (most ideas were tried) |

## Porting

- Match dreammu/ytarchive by default: flags, defaults, file names, state format, log messages.
- Fix Go bugs, don't copy them. Log every difference in `docs/CHANGES_FROM_GO.md` (Go did X, the port does Y).
- Don't port dead code (InnerTube, ytcfg, SAPISIDHASH, DASH, UMP); list it there under "Not ported".
- Reference copy (gitignored): `git clone https://github.com/dreammu/ytarchive refs/dreammu-ytarchive`.

## Code

- Must build and pass tests on Windows, Linux, and macOS (x64, arm64). No Unix assumptions, tests included (`/tmp`, `sh`, unescaped paths in JSON); gate platform code with `#[cfg(...)]`.
- Blocking work (files, SQLite) goes in `spawn_blocking`, or it stalls every download. For single lookups: `util::exists`, `util::resolve_program`, `util::apply_mode_async`.
- Print only through `log` and `printer` (`println!` can panic or hang). Call `printer::flush_async` before a prompt or a program that prints.
- One primary module per file; split files over 500 lines only while editing them. Leave untouched files alone unless asked.
- Shared types live in `src/types/`; update them before the feature using them.
- No clippy warnings. Silence false positives with a narrow `#[expect(..., reason = "...")]`, never a crate-wide `allow`.
- Outside tests, no `unwrap()`/`expect()`, `panic!`, `unreachable!`, `todo!`, `dbg!`, unchecked indexing, or `let _ =` on a `Result`. `clippy.toml` lists functions with a replacement here. Use `util::lock` for mutexes, `util::apply_mode` for permissions that may fail.
- No `unsafe` unless truly necessary, with a `// SAFETY:` comment per block.
- `cargo add`/`cargo remove`, never edit `Cargo.lock`. Newest release within the major (`0.x` counts as major); new majors only when asked.
- Clear names. Imports at file top, grouped `std`, external, `crate::`. Clone/shadow before `async move`. Delete unused code, deps, and tests.
- Comment only a non-obvious why (especially Go differences) or a hidden contract (what `None` means). No summaries or section headers.
- Until shown to a person, times stay in UTC (then `util::to_local`) and paths `OsString`/`PathBuf` (then `to_string_lossy`).

## Testing

Before pushing, run separately (clippy is the typecheck; no `cargo check`):

```sh
cargo fmt
cargo test -q --profile fast
cargo clippy -q --all-targets --profile fast -- -D warnings
```

- While working: `cargo test -q --profile fast <name>` after each change, clippy after related ones, the full suite only for broad ones. Reuse passing checks while inputs are unchanged. Rerun only a failed target, once, without `-q`.
- Run a baseline only if a failure may predate your change; report it.
- Local binary: `cargo build --profile fast` (`target/fast/`).
- Test only downloads, storage, muxing, and what fails silently or is hard to trigger (quality and start selection, file names, yt-dlp output and errors, watch pages, cookies, invalid options). Check the rest with a real run.
- Bug fixes need no new test if types, existing tests, or a real run cover them. For another input, add a case to a table-driven test (named in each assert).
- Unit tests stay inline if the file fits in 500 lines; otherwise the module is a folder with a `tests.rs`.
- Helpers: `test_http.rs` (HTTP servers, temp dirs), `download/tests/` (fake googlevideo server).
- Download or mux changes also need a real run of at most 15 seconds, in the background, checked with ffprobe: `--live-from now --capture-duration 15s -o '/tmp/x/%(id)s' URL QUALITY`.
- `docs/NOT_TESTED.md` lists what isn't verified (never CI jobs); delete a line once verified.

## Working in the repo

- Grep before Read when the path is unknown; use offset/limit; don't re-read after Edit. Cap output with `| head` or `| tail`. Never read lockfiles, dependency dirs, or build outputs.
- Git: `git status -s`, `git diff --stat`, `git log --oneline -n 20`.
- Delete temp files after pushing or before finishing.
- Report completion in 1 sentence, then only non-empty lists: failing tests, untested changes, file splits, skipped steps, assumptions.
- Keep everything you write brief and plain: code, comments, commits, docs, handoffs.

## Commits

- Title: `<type>(<scope>): <lowercase imperative summary>`, no period. Types: `feat`, `fix`, `refactor`, `test`, `docs`, `ci`, `chore`. Scope is the module, omitted for broad changes. `(#12)` only for PR commits. Releases: `chore: release 0.2.0`.
- Body: bullets of what changed, then a paragraph on Go bugs fixed or behavior changes. Check it against the diff before pushing.
- One commit per completed step. Each builds alone and carries the docs it affects.
- Push only when asked. Never commit secrets, force-push, or rewrite pushed history. Fold a fix into the unpushed commit it fixes.
- Do everything a handoff asks, including PR descriptions and questions for the user.

## Map

Flow: `main` → `cli` → `run` → `prepare` → `download` → `finish`. Not obvious from the names:

| Path | Does |
|---|---|
| `main.rs` | Checks before any network work (template, programs, qualities, cookies) |
| `cli/` | `args` rewrites `-threads`-style flags; `resolve` builds `Options` |
| `run/` | `mod` (one run, or `--simultaneous-streams`; start sequence), `monitor` (`--monitor-channel`), `download` (paths, tasks, hand-off to `finish`) |
| `prepare` | Input URL → formats and stream facts (extraction, kept databases) |
| `video_info/` | `watch_mode` (default), `ytdlp_mode` (`--ytdlp-info`, or an unreadable watch page), `player` (watch page), `wait` (scheduled streams), `channel` (channel `/live`) |
| `watch_page` | Embedded JSON from watch and `/streams` pages |
| `ytdlp/` | `mod` (extraction and its retries, probes `X-Head-Seqnum`), `process` (runs yt-dlp), `parse` (its JSON), `failure` (its errors) |
| `live_from` | Start sequence math; duration and clock time parsing |
| `session` | Per-stream shared state: URLs, live/unavailable flags, refreshes |
| `stream_meta` | Filename-template values and file metadata |
| `download/` | `stream` (workers → sink), `worker` (dispatch), `fragment` (one request and its retries), `oldest` (which fragments are still served), `recovery` (`--recover-private`), `sink/` (`.ts` writer), `db_sink` (SQLite) |
| `finish/` | Ctrl-C choices, moves, `merge` (normal end) |
| `mux` | ffmpeg command; pipes a database to it |
| `output` | Final/temp paths, state files, cleanup |
| `cookies` | Cookies for our requests, and the lock for running yt-dlp |
| `printer`, `console` | The printing thread; console setup, keeping the PC awake, stdin prompts |
