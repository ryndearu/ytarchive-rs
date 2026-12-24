# ytarchive-rs

Archive a YouTube livestream from the start, or wait for a scheduled stream and record it as soon as it begins. A Rust port of [dreammu/ytarchive](https://github.com/dreammu/ytarchive), itself a fork of [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive).

For finished videos (VODs), use [yt-dlp](https://github.com/yt-dlp/yt-dlp) instead.

## What's different from Go ytarchive

- `--sqlite` stores fragments in a database, so a resumed download fetches only the fragments that are missing.
- `--recover-private` keeps retrying missing fragments after a stream goes private mid-recording, in the same run or a later one (see [Private streams and missing fragments](#private-streams-and-missing-fragments)).
- The channel monitor doesn't record the same stream twice. It keeps checking `/live` so it doesn't miss a stream that starts before the scheduled one, and looks for the next stream while the last one is muxed.
- `--simultaneous-streams` records several of a channel's live streams at once, 3 by default (see [Recording a channel](#recording-a-channel)).
- If YouTube changes its page, yt-dlp is asked for the stream info instead.

The full list is in [docs/CHANGES_FROM_GO.md](docs/CHANGES_FROM_GO.md); what hasn't been tested yet is in [docs/NOT_TESTED.md](docs/NOT_TESTED.md).

## Features

- Downloads live streams from the beginning (up to YouTube's 7-day seek window), or from a chosen point with `--live-from`.
- Stops after a chosen length (`--capture-duration`) or at a clock time or date (`--capture-until`).
- Downloads a stream that just ended as long as its live download still exists.
- Waits for scheduled streams: until the scheduled time (checking every hour whether it changed), or by polling.
- Watches a channel and records each new stream (`--monitor-channel`), including members-only streams with cookies.
- Records several of a channel's live streams at once (`--simultaneous-streams`).
- Parallel fragment downloads, URL refresh when fragments start failing, and a background refresh every 5 hours before URLs expire.
- Resumable downloads: interrupt with Ctrl-C, keep the state, rerun to continue.
- Muxes to mp4/mkv/m4a with ffmpeg, with optional thumbnail, metadata, and description files.
- Builds are for Windows, Linux (static), and macOS, each as x64 and arm64.

## Requirements

- [ffmpeg](https://ffmpeg.org/) to mux the final file.
- [yt-dlp](https://github.com/yt-dlp/yt-dlp), kept up to date. It extracts the download URLs. The **nightly** channel is recommended, since YouTube changes often and fixes land there first: `yt-dlp --update-to nightly`, `pip install -U --pre "yt-dlp[default]"`, or the binary from [yt-dlp-nightly-builds](https://github.com/yt-dlp/yt-dlp-nightly-builds/releases) (distro packages and Homebrew only have stable).
- A JavaScript runtime for yt-dlp's YouTube support: [deno](https://deno.com/) by default. If you only have node, add `--ytdlp-opts "--js-runtimes node"`.

ytarchive looks for `ffmpeg` and `yt-dlp` next to the `ytarchive` executable first, and then on your `PATH`, but never in the current folder (on Windows, put `ffmpeg.exe` and `yt-dlp.exe` in the same folder as `ytarchive.exe`).

## Installing

Download the zip for your platform (Windows, Linux, or macOS; x64 or arm64) from the [releases page](../../releases), extract it, and run `ytarchive` (`ytarchive.exe` on Windows) from a terminal. Each zip holds just the executable:

| Platform | x64 | arm64 |
| --- | --- | --- |
| Windows | [`ytarchive_windows_x64.zip`](https://github.com/ryndearu/ytarchive-rs/releases/latest/download/ytarchive_windows_x64.zip) | [`ytarchive_windows_arm64.zip`](https://github.com/ryndearu/ytarchive-rs/releases/latest/download/ytarchive_windows_arm64.zip) |
| Linux | [`ytarchive_linux_x64.zip`](https://github.com/ryndearu/ytarchive-rs/releases/latest/download/ytarchive_linux_x64.zip) | [`ytarchive_linux_arm64.zip`](https://github.com/ryndearu/ytarchive-rs/releases/latest/download/ytarchive_linux_arm64.zip) |
| macOS | [`ytarchive_macos_x64.zip`](https://github.com/ryndearu/ytarchive-rs/releases/latest/download/ytarchive_macos_x64.zip) (Intel) | [`ytarchive_macos_arm64.zip`](https://github.com/ryndearu/ytarchive-rs/releases/latest/download/ytarchive_macos_arm64.zip) (Apple Silicon) |

Nightly builds, with the newest changes: [Windows x64](https://github.com/ryndearu/ytarchive-rs/releases/download/nightly/ytarchive_windows_x64.zip), [Linux x64](https://github.com/ryndearu/ytarchive-rs/releases/download/nightly/ytarchive_linux_x64.zip).

### Linux

```sh
# Arch:          sudo pacman -S ffmpeg deno
# Debian/Ubuntu: sudo apt install ffmpeg, then install deno from its website
unzip ytarchive_linux_x64.zip   # arm64: ytarchive_linux_arm64.zip
# yt-dlp next to it; arm64: yt-dlp_linux_aarch64
curl -L -o yt-dlp https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/yt-dlp_linux
chmod +x yt-dlp
./ytarchive --help
```

### Windows

```powershell
winget install Gyan.FFmpeg yt-dlp.yt-dlp DenoLand.Deno
yt-dlp --update-to nightly
# then extract ytarchive_windows_x64.zip (arm64: ytarchive_windows_arm64.zip) and, from PowerShell or cmd:
.\ytarchive.exe --help
```

While running, ytarchive keeps the PC from going to sleep when idle (macOS: with `caffeinate`; Linux: with `systemd-inhibit`, if installed). On Windows it also turns off the console's QuickEdit mode, so a stray click in the window can't pause the download. The console's previous setting is restored when ytarchive exits.

### macOS

```sh
brew install ffmpeg deno
unzip ytarchive_macos_arm64.zip   # Intel: ytarchive_macos_x64.zip
xattr -d com.apple.quarantine ytarchive   # unsigned binary
# yt-dlp next to it
curl -L -o yt-dlp https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/yt-dlp_macos
chmod +x yt-dlp
./ytarchive --help
```

### Building from source

Needs Rust 1.89 or newer (the project is developed with 1.89, which rustup installs; the released programs are built with 1.101) and a C compiler (for SQLite and the TLS library; on Windows, the Visual Studio Build Tools that rustup asks for):

```sh
cargo build --release
# binary: target/release/ytarchive (ytarchive.exe on Windows)
```

## Usage and options

    ytarchive [OPTIONS] [URL] [QUALITY]

`URL` can be a watch URL (`youtube.com/watch?v=`, `youtu.be/`, `/live/ID`, `/shorts/ID`, `/embed/ID`), or a channel URL (`/@name`, `/channel/ID`, `/c/name`, `/user/name`, `/embed/live_stream?channel=ID`; its `/live` page is used). YouTube URLs work without `https://`, and so do just `@name` (in quotes in PowerShell) or a video ID (use the full URL for an ID that starts with `-`). `QUALITY` is a slash-delimited preference list such as `1080p60/720p/best`. Either one is prompted for if omitted.

Flag names match Go ytarchive, and Go-style single-dash long flags (`-threads 4`, `-td DIR`, `-dp`, `-fp`) are still accepted. `ytarchive --help` prints the same list.

### General Options:
    -h, --help                  Print this help text and exit
    -V, --version               Print the version and exit
        --monitor-channel       Continually monitor a channel URL for new streams (requires URL, and QUALITY unless --no-video)
        --simultaneous-streams [N]
                                Record up to N of a channel's live streams at once (3 if no N is given), also with --monitor-channel (requires URL, and QUALITY unless --no-video)
        --members-only          Only download members-only streams (channel URLs; requires cookies)

### Waiting Options:
    -w, --wait                    Wait for a scheduled stream to start [default: ask]
    -n, --no-wait                 Do not wait for a scheduled stream to start
    -r, --retry-stream <TIME>     Time between stream status checks while waiting, in seconds or as a duration (5m) (min 15; with --monitor-channel, under 30 means 60) [default: the scheduled start time; 60 with --monitor-channel]
        --start-delay <DURATION>  Wait this long after the stream starts before capturing (min 1s) [default: none]

### Download Options:
        --live-from <WHEN>             Start from a point in the stream: duration (-30m), time string, clock time (T20:30), date and time ('2026-12-24 20:30'), or 'now' [default: the start of the stream]
        --capture-duration <DURATION>  Capture this much of the stream, then finish (min 1s) [default: until the stream ends]
        --capture-until <TIME>         Record until your clock next shows this time (22:00), or until a date and time ('2026-12-31 22:00'), then finish; with --capture-duration, whichever comes first
        --threads <N>                  Download threads per stream type [default: 1]
        --retry-frags <ATTEMPTS>       Attempts per fragment before refreshing URLs / giving up (0 = unlimited) [default: 10]
        --no-frag-files                Keep out-of-order fragments in memory instead of temp files
        --sqlite                       Store fragments in a SQLite database (more robust to gaps)
        --recover-private              If the stream goes private, retry missing fragments with the URLs already in use (implies --sqlite)

### Format Selection Options:
        --codec <CODECS>  Video codec preference, e.g. vp9/h264 [default: best = av1/vp9/h264]
        --av1             Prefer AV1 video when available (same as --codec av1)
        --vp9             Prefer VP9 video when available (same as --codec vp9)
        --h264            Prefer H.264 video (same as --codec h264)
        --no-video        Only download the audio stream
        --no-audio        Only download the video stream

### Filesystem Options:
    -o, --output <FORMAT>               Output filename template, e.g. '%(channel)s/%(upload_date)s %(title)s' [default: %(title)s-%(id)s]
        --temporary-dir <DIR>           Directory for temporary files (created if missing; also -td) [default: the output file's folder; .state files in the current folder]
        --windows-filenames             Force filenames to be Windows-compatible (default on Windows)
        --no-windows-filenames          Sanitize filenames only minimally (default on other than Windows)
        --no-path-limit                 Don't shorten titles to fit Windows' 260-character path limit (needs ffmpeg 5.1 or newer)
    -l, --lookalike-chars               Use lookalike characters in place of forbidden filename characters
        --write-description             Write the description to a separate file
        --write-thumbnail               Write the thumbnail to a separate file
    -k, --keep-ts-files                 Keep the raw .ts files after muxing
        --disable-save-state            Disable resumable download state entirely
        --file-permissions <MODE>       Permissions for created files (octal; also -fp; --sqlite databases always get 0600) [default: 0644]
        --directory-permissions <MODE>  Permissions for created directories (octal; also -dp) [default: 0755]

### Post-Processing Options:
    -t, --thumbnail             Embed the thumbnail into the final file
        --add-metadata          Write basic metadata to the final file
        --metadata <KEY=VALUE>  Override metadata written by --add-metadata, KEY=VALUE (VALUE is a format template; empty omits the key)
        --mkv                   Mux into mkv instead of mp4 (ignored for audio only) [default: mp4]
        --separate-audio        Also save the audio as a separate file
        --ffmpeg-path <PATH>    ffmpeg executable to use [default: ffmpeg]

### Interrupt (Ctrl-C) Options:
        --merge          Automatically merge files when the download is cancelled [default: ask]
        --no-merge       Skip merging files when the download is cancelled
        --save           Keep downloaded files on cancel if not merging [default: ask]
        --no-save        Delete downloaded files on cancel if not merging
        --save-state     Leave files for resuming later on cancel, if not saving files [default: ask]
        --no-save-state  Do not leave files for resuming later on cancel

### Extraction Options:
    -c, --cookies <FILE>        Netscape-format cookies file (needed for members-only streams)
        --ytdlp-path <PATH>     yt-dlp executable used for URL extraction [default: yt-dlp]
        --ytdlp-opts <OPTIONS>  Extra arguments for yt-dlp, e.g. '--extractor-args youtube:player_client=web'
        --ytdlp-info            Let yt-dlp extract stream info; ytarchive only downloads fragments

### Network Options:
    -4, --ipv4         Force IPv4
    -6, --ipv6         Force IPv6
        --proxy <URL>  Proxy URL (http, https, socks5, or socks5h)

### Verbosity Options:
    -q, --quiet    Print nothing except prompts
        --error    Print only errors
        --warn     Print warnings and errors (default)
    -v, --verbose  Verbose output
        --debug    Debug output
        --trace    Trace output
        --newline  Print progress on new lines instead of updating one line

Durations accept units (`1d8h10m`, `90s`) or time strings (`01:30:00`). `--live-from` also accepts negative durations (`-30m`), `now`, the last time your clock showed a time (`T20:30`; without the `T` it means 20 minutes and 30 seconds), and a date and time up to 7 days ago (`2026-12-24 20:30`). On a stream that hasn't started, only `now` works; use `--start-delay` to start later. `--capture-until` takes a clock time (`22:00`, `22:00:30`), which is tomorrow's if it has passed today, or a date and time (`2026-12-31 22:00`; not with `--monitor-channel`); it's ignored for a stream that has ended. Together with `--capture-duration`, whichever comes first ends the recording. With `--monitor-channel` or `--simultaneous-streams`, `-30m` records a stream that hasn't been live that long from its beginning.

Without `--proxy`, the proxy environment variables (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`) are used. The proxy configured in the Windows or macOS system settings is not.

### Quality and codec

`QUALITY` is a `/`-separated list, most wanted first: `audio_only`, `144p`, `240p`, `360p`, `480p`, `720p`, `720p60`, `1080p`, `1080p60`, `1440p`, `1440p60`, `2160p`, `2160p60`, `best`. The first one the stream offers wins. `1080p` also matches 1080p60 if that's the only 1080p. `max1080p` (or another height, like `max720p`) is the best quality up to that height. If the stream offers none of them, the nearest one to the first is used without asking: the same height at another frame rate, else the next lower, else the next higher one.

`--codec` is a `/`-separated list of `av1` (or `av01`), `vp9` (`vp09`), `h264` (`h.264`, `avc`, `avc1`), or `best` (`any`, = `av1/vp9/h264`). Codecs are tried in the order listed, so `vp9/best` tries VP9 first, then AV1 and H.264. Unlisted codecs are a fallback when none of the listed ones are offered. Without the option, `best` is used and the codec is never asked for.

`best` quality and a codec combine: the highest quality is picked first, then the codec at that quality, falling back to other codecs there.

### Examples

```sh
# Record a stream from the beginning in the best quality (and best codec)
ytarchive https://www.youtube.com/watch?v=VIDEO_ID best

# Wait for a scheduled stream, 4 threads, embed thumbnail, add metadata
ytarchive -w --threads 4 -t --add-metadata URL 1080p60/best

# The best quality up to 1080p
ytarchive URL max1080p

# 1080p in VP9, falling back to H.264
ytarchive --codec vp9/h264 URL 1080p

# Best quality, but in H.264 (plays everywhere)
ytarchive --codec h264 URL best

# Only the last 30 minutes, then 10 more minutes of the stream
ytarchive --live-from -30m --capture-duration 40m URL best

# From when your clock last showed 20:30
ytarchive --live-from T20:30 URL best

# The rest of the stream until 22:00
ytarchive --live-from now --capture-until 22:00 URL best

# Keep recording a channel's streams, checking every 2 minutes
ytarchive --monitor-channel -r 2m -o '%(channel)s/%(upload_date)s %(title)s' https://www.youtube.com/@channel 1080p/best
```

On Windows, use double quotes instead of single quotes around templates, e.g. `-o "%(channel)s/%(title)s"`. In cmd (not PowerShell), write `%` as `%%` inside batch files.

### File names

- `--windows-filenames` (default on Windows) replaces characters Windows forbids (`<>:"/\|?*`, control characters), renames reserved names (`CON`, `NUL`, …) in folders too, and shortens titles so every file stays within the 260-character path limit. Use it on Linux/macOS for files headed to Windows.
- `--no-path-limit` keeps full titles. ffmpeg 5.1 and newer can write such paths; older versions and other tools may need Windows' `LongPathsEnabled` setting.
- `--no-windows-filenames` (default on Linux and macOS) only replaces path separators. On Windows, a title with `?` or `:` can't be saved, and ytarchive stops without merging.
- Resume state (`{id}.f{itag}.state`) goes to `--temporary-dir`, or the current folder. Resume from the same folder; a different `-o` still finds it by video ID.
- One ytarchive at a time can record a stream in a folder (`{id}.f{itag}.lock` marks it). To record it twice, use another folder or `--temporary-dir`.
- Data that can't be continued is kept as `{name}.f{itag}.ts.old` (or `.sqlite.old` with `--sqlite`) in the temporary folder. Delete it yourself when done.
- If data can't be stored (full disk, failed `--sqlite` export), ytarchive exits 1 without merging and keeps everything. Run the same command again to continue.
- If the muxed file is much smaller than what was downloaded, ffmpeg stopped early: ytarchive exits 1 and keeps the `.ts` files.
- If ffmpeg fails or is missing, the `.ts` files stay in the output folder too. To mux them yourself: `ffmpeg -i NAME.f140.ts -i NAME.f299.ts -c copy NAME.mp4` (the number after `f` differs by format).
- Nothing is overwritten: if a file of a recording already exists, all its files are named `{name}-1`, then `{name}-2`, and so on.

### Output template keys

`-o` accepts `%(key)s` placeholders: `id`, `title`, `channel_id`, `channel`, `upload_date`, `start_date`, `publish_date`, `year`, `month`, `day`, `start_time`, `hours`, `minutes`, `seconds`, `start_utc` (`2026-11-07T01:02:03Z`), `quality` (`1080p60`, `audio_only`), `codec` (`av1`, `vp9`, `h264`; `aac` for audio only), `url`. `description` is accepted but expands to nothing in file names. yt-dlp's other forms, such as `%(title).50s`, aren't supported: they stay in the name as they are, with a warning. Other dates and times are in your PC's time zone, like the log (Go used UTC), and `upload_date` is the day the stream started.

### Recording a channel

| With a channel URL and | It records |
| --- | --- |
| neither option | one live stream, then exits |
| `--simultaneous-streams` | the streams that are live now, up to 3 (or N, as in `--simultaneous-streams 5`), then exits |
| `--monitor-channel` | one stream after another, until Ctrl-C |
| both | every stream, up to 3 (or N) at the same time, until Ctrl-C |

A video URL records only that stream; run ytarchive once per video to record several.

`--simultaneous-streams` also counts and records 24/7 streams on the channel's `/streams` tab (the first page, about 30 entries); mind the bandwidth and disk space. While several streams record, log lines start with the stream's ID, and the progress line shows their sum. After Ctrl-C, each question starts with the ID of its stream too.

With `--monitor-channel`:

- Ctrl-C stops every recording and merges it (unless `--no-merge` is given).
- One stream at a time means that a stream that ends before the recorded one is missed, and a 24/7 stream keeps it from recording any other. With `--simultaneous-streams`, it keeps checking while it records and starts one new stream per check (`-r`, every 60 seconds by default). While the most allowed (3, or N) are recording, it looks for more only once one ends. It doesn't wait for that one to be muxed.
- A stream that fails is tried once more, then every 30 minutes while it's live. One that has no formats yet, as just after its start, is tried again a few checks later.
- A channel that doesn't exist (a mistyped name) ends it with exit code 1 (not with `--ytdlp-info`).
- If the channel can't be checked several times in a row (YouTube asks for a sign-in, the network is down), the checks slow down to one every 10 minutes until one works.
- Recorded streams are remembered until it exits. After a restart, one that's still live is recorded again.
- `--ytdlp-info` finds only the stream that the channel's `/live` page shows, so it can't be combined with `--simultaneous-streams`.

### Private streams and missing fragments

By default, a stream that goes private mid-recording ends the download. With `--recover-private`, ytarchive keeps trying:

- The URLs it already has usually keep working until they expire, about 6 hours after issue. Every missing fragment is retried with every URL used (starting with the one that last worked), in rounds 5 minutes apart, until all are recovered, the URLs expire, or an hour passes with nothing recovered. A round ends early once 20 fragments in a row are refused. Ctrl-C stops it as usual. This is best effort: YouTube often refuses the URLs right away once a stream is private.
- It turns on `--sqlite`, since recovered fragments arrive out of order. Fragments go to `{name}.f{itag}.sqlite` in the temporary folder and export in order at the end, so the download needs about as much extra space as the stream while it runs. The database is deleted before muxing.
- Fragments still missing at the end: the file is merged anyway and the missing sequence numbers are listed, as ranges with their times since the stream started (`500-1939 (41:40-2:41:40)`). If the URLs haven't expired, the temporary folder (the database also holds the stream info and URLs) and `.state` files are kept, and ytarchive says until when they're usable.
- To retry, rerun the command with `--recover-private` and the video's URL (not the channel's). It needs the state files, so the two can't be combined with `--disable-save-state`. If the stream can still be looked up, the download resumes with fresh URLs; otherwise it uses the info and URLs saved in the database. The new file gets a `-1` suffix. A retry that recovers nothing after an earlier run already merged everything makes no new file and exits 1; the temporary folder is removed once the URLs have expired. If the earlier run never merged (it was stopped, or it or ffmpeg failed), its file is gone (moved, deleted, or another name or format asked for), or you choose to merge after Ctrl-C, the retry merges what it has. Delete the temporary folder to stop retrying.
- A download always resumes in the storage it started with. Adding `--recover-private` when resuming a non-`--sqlite` download keeps its `.ts` data, but that download continues without recovery.

### PO tokens and cookies

yt-dlp does the extraction, so pass PO tokens to it with `--ytdlp-opts`, e.g. `--ytdlp-opts "--extractor-args youtube:po_token=..."`. yt-dlp doesn't merge `youtube:` extractor args: these replace any from your yt-dlp config, so repeat the ones you need. Cookies (`-c cookies.txt`, Netscape format) are used by yt-dlp and by ytarchive's own requests to the watch, `/live`, and `/streams` pages.

yt-dlp gets the cookies file itself, so it can save refreshed cookies back. The file must start with `# Netscape HTTP Cookie File`, or yt-dlp refuses it. Several ytarchive programs can use the same file; they take turns running yt-dlp. JSON cookie exports aren't supported. If YouTube doesn't accept the cookies as a login, a warning says so at the first check (not with `--ytdlp-info`).

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Recorded and muxed, also after Ctrl-C and choosing to merge |
| 1 | Nothing was recorded, saving or muxing it failed, or Ctrl-C at a question before recording |
| 2 | Stopped with Ctrl-C without merging, or a mistake in the options or the URL |
| 130 | Stopped with a second Ctrl-C |
| 143 | Stopped by SIGTERM, or by closing the window on Windows |
| other | ffmpeg's own exit code (128 plus the signal if one killed it) |

With several streams it's the highest code. `--monitor-channel` runs until it's stopped, and a stream that failed earlier doesn't change its code.

## Credits

- [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive): the original ytarchive. This port follows its design, flags, and file formats.
- [dreammu/ytarchive](https://github.com/dreammu/ytarchive): the fork this port is based on (yt-dlp extraction, background URL refresh, fragment retry logic, `--ytdlp-info`).
- [CanOfSocks/livestream_dl](https://github.com/CanOfSocks/livestream_dl): the ideas behind `--sqlite` storage, resuming by re-fetching only gaps, and `--recover-private`.