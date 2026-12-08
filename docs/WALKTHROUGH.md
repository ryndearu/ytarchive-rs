# Optimization Walkthrough

Summary of the optimization and compaction series on top of `69b04df` (Linux x64, Rust `opt-level = 3`, LTO fat, stripped; `#![forbid(unsafe_code)]`, panic unwinding, and `rustls` + `ring` TLS preserved).

## Changes by Area

1. **Dependencies & Shared Types** (`bdffaa1`..`52ac0b2`, `7715996`): Switched Tokio from `rt-multi-thread` to `current_thread`; trimmed `chrono` and `clap` (omitted ANSI help colors and typo suggestions); replaced Windows `enable-ansi-support` with `winapi-util`; bumped `serde_json` to `1.0.157` (RUSTSEC-2026-0649, RUSTSEC-2026-0650); boxed `Error::Sqlite` and `InputUrl::GoogleVideo`; replaced `Vec<VideoCodec>` with `Option<[VideoCodec; 3]>`; reused one `FormatInfo` sample map at startup; added `FragmentMime` and cached `FragmentUrl` referer headers.
2. **Hot Paths & Storage** (`b315a29`..`b6cc0f1`): Static HTTP/2 flow-control windows (2 MiB stream / 8 MiB conn / 64 KiB frame); filtered expired and non-YouTube/Google cookies; 60 ms TTY progress throttling; `--no-check-formats` / `--no-playlist` for yt-dlp; raw-byte watch-page JSON scanning, single-pass `ytdlp_cookies`, and `normalize_args` fast path; bare `File` Linux `copy_file_range` and zero-alloc `StateSaver`; lock-free `AtomicU64` `max_seq`, `Arc<FragmentUrl>`, lazy retry progress, and fixed recovery worker pool; batched `TsSink` writes on `std::fs::File` with zero-copy inline MP4 atom stripping; `SQLITE_OPEN_NO_MUTEX`, `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` on final export, concurrent 2-stream exports, `meta WITHOUT ROWID`, and `journal_size_limit = 8 MiB`; direct-from-temp muxing with fallback move on failed/missing/cancelled `ffmpeg`; `-nostats` under `--quiet`; dropped `tokio` `fs` (moved `io-util` to dev-dependencies).
3. **Production Deduplication** (`b349045`..`8430b21`): Collapsed 1-field `player_response` wrappers via macro + `FirstOnly<T>` + `Copy` badge enums; unified channel/offline polling via `PollTimer` and `wait_channel_step`; moved metadata/format maps by value; merged double-pass filename formatting into `format_filename_with_budget`; precomputed `OutputPlan::owns_temp_dir` and gated Unix-only `ensure_dir` walks; eliminated per-item allocations in `formats` and `http` proxy redaction.
4. **Test Consolidation** (`811c51b`..`1bc98db`): Added `TestDir` RAII guard, keep-alive HTTP/1.1 with stack buffer in `src/test_http.rs`, and shared `OnceLock<Http>` client; consolidated 21 redundant test functions into table-driven loops and removed a duplicate SQLite rename test (`157` tests in `2.64s` vs `178` in `2.92s`).

### File Splits (all edited files <= 400 lines; max file is 392 lines)

- `src/download/db_sink/kept.rs` split from `src/download/db_sink/mod.rs`
- `src/download/sink/files.rs` split from `src/download/sink/mod.rs`
- `src/finish/direct.rs` split from `src/finish/mod.rs`
- `src/ytdlp/probe.rs` split from `src/ytdlp/mod.rs`
- `src/video_info/watch_mode.rs` split from `src/video_info/mod.rs`
- `src/download/tests/retry/{mod,near_head}.rs` flattened into `src/download/tests/retry.rs`

## Before vs After Benchmarks (`69b04df` vs optimized tree, both `opt-level = 3`)

### Binary Size & Startup

| Metric | Before (`69b04df`) | After | Change |
| --- | ---: | ---: | ---: |
| Release binary (raw, stripped) | 7,986,432 B (7.62 MiB) | 7,861,248 B (7.50 MiB) | -1.6% (-125 KiB) |
| Release `.zip` (DEFLATE-9) | 3,809,845 B (3.63 MiB) | 3,764,837 B (3.59 MiB) | -1.2% (-45 KiB) |
| ELF `.text` / `.data` / `.bss` | 7,848,615 / 130,584 / 3,192 B | 7,725,299 / 128,576 / 5,512 B | -123 KiB `.text` |
| Cargo dependency graph | 276 crates | 267 crates | -9 crates |
| Cold start (`--version`, median of 7) | 2.29 ms (3.22 ms CPU, 4.91 MiB RSS) | 1.25 ms (0.96 ms CPU, 5.55 MiB RSS) | 1.83x faster (-70% CPU) |

Size-optimized profile measurements on the same code: `opt-level = "s"` produces 5,476,736 B (5.22 MiB, -31.4%); `opt-level = "z"` produces 5,252,608 B (5.01 MiB, -34.2%, 2.48 MiB `.zip`) within ~1% of `opt-level = 3` on most I/O workloads. `[profile.release]` keeps default `opt-level = 3` for peak throughput.

### Throughput, True Peak RSS, & CPU

Measured against an identical local HTTP/1.1 keep-alive server (median of 3 runs via a minimal C `wait4` harness for true per-process Peak RSS; single-stream = 400 x 256 KiB = 100 MiB, dual-stream = 50 MiB audio + 50 MiB video, cross-device mux = ~24.9 MiB real `h264`+`aac` fMP4 from tmpfs `-td` to ext4):

| Workload | Before Wall | After Wall | Speedup | Before RSS | After RSS | RSS | Before CPU | After CPU | CPU |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Single 100 MiB (`-t 1 --no-frag-files`) | 188.1 ms (532 MiB/s) | 147.0 ms (680 MiB/s) | 1.28x | 12.1 MiB | 9.0 MiB | -25.6% | 285.6 ms | 180.4 ms | -36.8% |
| Single 100 MiB (`-t 4 --no-frag-files`) | 123.4 ms (811 MiB/s) | 122.3 ms (817 MiB/s) | 1.01x | 21.1 MiB | 11.7 MiB | -44.5% | 359.4 ms | 161.1 ms | -55.2% |
| Single 100 MiB (`-t 4`, default `--frag-files`) | 208.9 ms (479 MiB/s) | 154.0 ms (649 MiB/s) | 1.36x | 15.8 MiB | 13.4 MiB | -15.2% | 468.3 ms | 286.8 ms | -38.8% |
| Single 100 MiB (`-t 4 --sqlite`) | 290.6 ms (344 MiB/s) | 269.2 ms (371 MiB/s) | 1.08x | 24.0 MiB | 19.2 MiB | -20.0% | 550.3 ms | 428.9 ms | -22.1% |
| Dual 100 MiB (`-t 4 --no-frag-files`) | 264.0 ms | 108.4 ms | 2.44x | 72.3 MiB | 32.2 MiB | -55.5% | 313.3 ms | 182.5 ms | -41.7% |
| Dual 100 MiB (`-t 4 --sqlite`) | 231.9 ms | 202.2 ms | 1.15x | 33.9 MiB | 26.3 MiB | -22.4% | 690.9 ms | 487.3 ms | -29.5% |
| Cross-device mux (`-td` tmpfs -> ext4, TS) | 646.7 ms | 629.7 ms | 1.03x | 58.3 MiB | 59.0 MiB | +1.2% | 242.6 ms | 192.6 ms | -20.6% |
| Cross-device mux (`-td` tmpfs -> ext4, SQLite) | 652.3 ms | 649.1 ms | 1.00x | 59.1 MiB | 58.6 MiB | -0.8% | 270.2 ms | 256.1 ms | -5.2% |

On small 25 MiB captures, `ffmpeg` dominates mux wall time (~550 ms) and child RSS (~58 MiB). On multi-GiB recordings with `-td` on tmpfs/SSD and output on HDD/NAS, direct-from-temp muxing eliminates 100% of the intermediate `.ts` copy to the final drive.

## Real-World Feature Parity Verification

All 8 end-to-end suites matched 100% side-by-side against live YouTube (`@LofiGirl/live`), `yt-dlp`, `ffmpeg`, and `ffprobe`:

1. **`--help` CLI surface**: 77/77 flags identical.
2. **Default MP4 + `--threads 2` + `--add-metadata` + `--thumbnail` + `--write-thumbnail` + `--write-description` + `--windows-filenames` + `-o '%(channel)s/%(title)s [%(id)s]'` + cross-device `-td`**: identical directory/files, streams (`aac`, `h264`, `mjpeg` attached pic), 8 MP4 tags, and clean temp dir.
3. **`--sqlite --threads 2 --mkv --separate-audio --keep-ts-files --codec h264`**: identical `.mkv`, `.m4a`, `.f*.ts`, codecs, and clean temp dir.
4. **`--ytdlp-info --no-frag-files --write-mux-file --no-audio`**: identical `.f*.ts` and byte-for-byte identical `.ffmpeg.txt`.
5. **`audio_only` + Go-style single-dash flags (`-live-from`, `-capture-duration`, `-quiet`, `-newline`, `-t`, `-td`, `-o`)**: identical `.m4a` with attached thumbnail, 0 bytes stderr, clean temp dir.
6. **Error handling (VOD `dQw4w9WgXcQ` & unavailable `aaaaaaaaaaa`)**: identical exit code `1` and error reporting.
7. **Real `SIGTERM` mid-download + resume (DirectTs `--no-frag-files` & `--sqlite --recover-private`, 15s capture)**: both exited `143` keeping 2 `.state` files and temp dir, then resumed to valid 15.0s `audio`+`video` `.mp4` with clean temp dir.
8. **Unit & lint checks**: `cargo fmt` clean, `cargo test -q` (`157 passed; 0 failed; 3 ignored`), `cargo clippy -q --all-targets -- -D warnings` clean.
