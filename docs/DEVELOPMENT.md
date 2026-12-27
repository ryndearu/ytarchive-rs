# Development notes

Rules for single parts. `AGENTS.md` says which section to read when; add new ones here, not there.

## Downloads and storage

- Give up a live fragment only while others download or YouTube still serves newer ones (`oldest::served_after`), while the stream is held at `MEMORY_LIMIT`, or once a `--capture-duration` download started its last fragment. Without any of these, a download can wait forever.
- Check whether a fragment is still served with a one-byte GET (`Range: bytes=0-0`): YouTube answers HEAD with 200 for any.
- State may lag the data, never lead it: save it only after its fragment is stored.
- Never merge a download that returned an error: merging moves data away from its state. `run/download.rs` treats every `download_stream` error as a storage error.
- Never delete `.ts` files on ffmpeg's exit code 0 alone: it stops at bad data without an error, so `finish/merge.rs` also compares sizes (`cut_short`).
- Move a database together with its `-wal` file, which can hold fragments even after a normal close (`skip_last_checkpoint`).
- Renaming the SQLite `urls`/`meta` tables or keys needs handling for old databases, which `--recover-private` reads later.

## Running and prompts

- Several recordings can run at once: spawn tasks with `log::spawn_for_stream`, `log::spawn_in_set`, or `log::spawn_blocking`, or log lines lose the stream's ID. Clippy misses `JoinSet::spawn_local`, which needs `log::for_stream`.
- Keep panic unwinding: download code catches panicked workers, and `ConsoleGuard` restores the Windows console.
- Never pass yt-dlp `--extractor-args`: a later `youtube:` set replaces the user's whole set (PO tokens, `player_client`).
- `console::get_user_input` returns `""` for an empty line and for closed stdin. Where an empty answer means "go ahead", tell them apart and treat closed stdin as "no".

## Platforms and builds

- File names go through `util::sterilize_filename`, plus `util::portable_file_name` with `--windows-filenames`. A suffix longer than `.f{itag}.frag{seq}.ts` needs a bigger `SUFFIX_ROOM`.
- On Windows, find programs by name only as `.exe` (`util::find_executable`): a `.cmd` or `.bat` on `PATH` could be anyone's.
- `rust-toolchain.toml` pins the oldest supported Rust; releases and nightlies use the version in `build.yml`. Raise the oldest only if needed, in its own commit, with `rust-version` in `Cargo.toml` and README's "Building from source".
- TLS: rustls with `ring` and the OS certificate store, no OpenSSL. rustls 0.23.48+ deprecates `ring::default_provider()`; `http.rs` silences that.
- `.cargo/config.toml` builds SQLite without JSON, full-text search, and R-tree; remove the flag there before using one.

## Test tricks

- Failing fragments on a real stream: a `--ytdlp-path` wrapper rewrites googlevideo URLs to a local forwarding server (`http://127.0.0.1:PORT/HOST/…`).
- Moving the wall clock without root (Linux): `LD_PRELOAD` a shim over `clock_gettime(CLOCK_REALTIME)`.
- Windows: a scripted Ctrl-C may never arrive; send Ctrl-Break, or call `SetConsoleCtrlHandler(NULL, FALSE)` in the launcher.

## Releases and CI

- Release: update the Firefox version in `http.rs` (`USER_AGENT`) and `docs/CHANGES_FROM_GO.md`, then push a `v*` tag (suffixed = prerelease). The tag sets `YTARCHIVE_VERSION`, so `build.rs` omits the commit.
- Workflows default to `contents: read`; only `publish` jobs get `contents: write`.
- `nightly.yml`: manual, Windows x64 and Linux x64. It deletes the old nightly before publishing, so a failed publish leaves none. Pick targets in `build.yml`'s list, not a matrix `exclude` (an `include` brings excluded ones back).
- `ci.yml`: add new build or check files to its `paths`.
- `audit.yml`: add new permissive licenses to `deny.toml`.

## Performance

Add what you measure, also when it didn't help.

- Benchmarks (keep short): a `--ytdlp-path` wrapper whose URLs (`...&noclen=1&itag=N`) point to a local fake server, a no-op `--ffmpeg-path`, `--threads` (not `-t`). The server needs `TCP_NODELAY` if it writes headers and body separately, and chunked bodies: YouTube sends no `Content-Length` for whole fragments.
- Fragment servers speak only HTTP/1.1, so HTTP/2 settings don't affect downloads.
- Keep Tokio `current_thread` (less CPU and memory, same speed), the default allocator (mimalloc used 2–4× the memory), unboxed rarely awaited futures, `opt-level = "s"` (SQLite too), and `bytes()` for bodies without a size.
- No `sync_all` in `util::write_atomic`: saves get 20× slower, and resume no safer.
- Keep WAL: `journal_mode = TRUNCATE` writes 30% less, but was about 70% slower on a simulated SD card.
- Measure on a slow disk before changing `wal_autocheckpoint`; larger values make single inserts pause longer.
- No larger SQLite pages (16 and 64 KiB: no faster, slower for 64 KB fragments).
- No index on `segments` (resume no faster, inserts 7% slower).
