# ytarchive-rs

Archive a YouTube livestream from the start, or wait for a scheduled stream and record it as soon as it begins. A Rust port of [dreammu/ytarchive](https://github.com/dreammu/ytarchive), itself a fork of [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive).

For finished videos (VODs), use [yt-dlp](https://github.com/yt-dlp/yt-dlp) instead.

## What's different from Go ytarchive

- `--sqlite` stores fragments in a database, so a resumed download fetches only the fragments that are missing.
- `--recover-private` keeps retrying missing fragments after a stream goes private mid-recording, in the same run or a later one (see [Private streams and missing fragments](docs/USAGE.md#private-streams-and-missing-fragments)).
- The channel monitor doesn't record the same stream twice, or miss one that starts before the scheduled one.
- `--simultaneous-streams` records several of a channel's live streams at once, 3 by default (see [Recording a channel](docs/USAGE.md#recording-a-channel)).
- If YouTube changes its page, yt-dlp is asked for the stream info instead.

The full list is in [docs/CHANGES_FROM_GO.md](docs/CHANGES_FROM_GO.md); what hasn't been tested yet is in [docs/NOT_TESTED.md](docs/NOT_TESTED.md).

## Features

- Downloads live streams from the beginning (up to YouTube's 7-day seek window), or from a chosen point with `--live-from`.
- Stops after a chosen length (`--capture-duration`) or at a clock time or date (`--capture-until`).
- Downloads a stream that just ended as long as its live download still exists.
- Waits for scheduled streams: until the scheduled time (checking every hour whether it changed), or by polling.
- Watches a channel and records each new stream (`--monitor-channel`), including members-only streams with cookies.
- Parallel fragment downloads, URL refresh when fragments start failing, and a background refresh every 5 hours before URLs expire.
- Resumable downloads: interrupt with Ctrl-C, keep the state, rerun to continue.
- Muxes to mp4/mkv/m4a with ffmpeg, with optional thumbnail, metadata, and description files.
- Builds are for Windows, Linux (static), and macOS, each as x64 and arm64.

## Requirements

- [ffmpeg](https://ffmpeg.org/) to mux the final file.
- [yt-dlp](https://github.com/yt-dlp/yt-dlp), kept up to date. It extracts the download URLs. The **nightly** channel is recommended, since YouTube changes often and fixes land there first: `yt-dlp --update-to nightly`, `pip install -U --pre "yt-dlp[default]"`, or the binary from [yt-dlp-nightly-builds](https://github.com/yt-dlp/yt-dlp-nightly-builds/releases) (distro packages and Homebrew only have stable).

ytarchive looks for `ffmpeg` and `yt-dlp` next to the `ytarchive` executable first, and then on your `PATH` (on Windows, put `ffmpeg.exe` and `yt-dlp.exe` in the same folder as `ytarchive.exe`).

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
# Arch:          sudo pacman -S ffmpeg
# Debian/Ubuntu: sudo apt install ffmpeg
unzip ytarchive_linux_x64.zip   # arm64: ytarchive_linux_arm64.zip
# yt-dlp next to it; arm64: yt-dlp_linux_aarch64
curl -L -o yt-dlp https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/yt-dlp_linux
chmod +x yt-dlp
./ytarchive --help
```

### Windows

```powershell
winget install Gyan.FFmpeg yt-dlp.yt-dlp
yt-dlp --update-to nightly
# then extract ytarchive_windows_x64.zip (arm64: ytarchive_windows_arm64.zip) and, from PowerShell or cmd:
.\ytarchive.exe --help
```

While running, ytarchive keeps the PC from going to sleep when idle (macOS: with `caffeinate`; Linux: with `systemd-inhibit`, if installed). On Windows it also turns off the console's QuickEdit mode, so a stray click in the window can't pause the download. The console's previous setting is restored when ytarchive exits.

### macOS

```sh
brew install ffmpeg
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

Flag names match Go ytarchive, and Go-style single-dash long flags (`-threads 4`, `-td DIR`, `-dp`, `-fp`) are still accepted. `ytarchive --help` prints the same list. See [docs/USAGE.md](docs/USAGE.md) for quality and codec, times and durations, recording a channel, file names, output template keys, private streams, PO tokens and cookies, the proxy, and exit codes.

### General Options:
    -h, --help                          Print this help text and exit
    -V, --version                       Print the version and exit
        --monitor-channel               Continually monitor a channel URL for new streams
                                        (requires URL, and QUALITY unless --no-video)
        --simultaneous-streams [N]      Record up to N of a channel's live streams at once
                                        (3 if no N is given), also with --monitor-channel
                                        (requires URL, and QUALITY unless --no-video)
        --members-only                  Only download members-only streams (channel URLs;
                                        requires cookies)

### Waiting Options:
    -w, --wait                          Wait for a scheduled stream to start [default:
                                        ask]
    -n, --no-wait                       Do not wait for a scheduled stream to start
    -r, --retry-stream <TIME>           Time between stream status checks while waiting,
                                        in seconds or as a duration (5m) (min 15; with
                                        --monitor-channel, under 30 means 60) [default:
                                        the scheduled start time; 60 with
                                        --monitor-channel]
        --start-delay <DURATION>        Wait this long after the stream starts before
                                        capturing (min 1s) [default: none]

### Download Options:
        --live-from <WHEN>              Start from a point in the stream: duration (-30m),
                                        time string, clock time (T20:30), date and time
                                        ('2026-12-24 20:30'), or 'now' [default: the start
                                        of the stream]
        --capture-duration <DURATION>   Capture this much of the stream, then finish (min
                                        1s) [default: until the stream ends]
        --capture-until <TIME>          Record until your clock next shows this time
                                        (22:00), or until a date and time ('2026-12-31
                                        22:00'), then finish; with --capture-duration,
                                        whichever comes first
        --threads <N>                   Download threads per stream type [default: 1]
        --retry-frags <ATTEMPTS>        Attempts per fragment before refreshing URLs /
                                        giving up (0 = unlimited) [default: 10]
        --no-frag-files                 Keep out-of-order fragments in memory instead of
                                        temp files
        --sqlite                        Store fragments in a SQLite database (more robust
                                        to gaps)
        --recover-private               If the stream goes private, retry missing
                                        fragments with the URLs already in use (implies
                                        --sqlite)

### Format Selection Options:
        --codec <CODECS>                Video codec preference, e.g. vp9/h264 [default:
                                        best = av1/vp9/h264]
        --av1                           Prefer AV1 video when available (same as --codec
                                        av1)
        --vp9                           Prefer VP9 video when available (same as --codec
                                        vp9)
        --h264                          Prefer H.264 video (same as --codec h264)
        --no-video                      Only download the audio stream
        --no-audio                      Only download the video stream

### Filesystem Options:
    -o, --output <FORMAT>               Output filename template, e.g.
                                        '%(channel)s/%(upload_date)s %(title)s' [default:
                                        %(title)s-%(id)s]
        --temporary-dir <DIR>           Directory for temporary files (created if missing;
                                        also -td) [default: the output file's folder;
                                        .state files in the current folder]
        --windows-filenames             Force filenames to be Windows-compatible (default
                                        on Windows)
        --no-windows-filenames          Sanitize filenames only minimally (default on
                                        other than Windows)
        --no-path-limit                 Don't shorten titles to fit Windows' 260-character
                                        path limit (needs ffmpeg 5.1 or newer)
    -l, --lookalike-chars               Use lookalike characters in place of forbidden
                                        filename characters
        --write-description             Write the description to a separate file
        --write-thumbnail               Write the thumbnail to a separate file
    -k, --keep-ts-files                 Keep the raw .ts files after muxing
        --disable-save-state            Disable resumable download state entirely
        --file-permissions <MODE>       Permissions for created files (octal; also -fp;
                                        --sqlite databases always get 0600) [default:
                                        0644]
        --directory-permissions <MODE>  Permissions for created directories (octal; also
                                        -dp) [default: 0755]

### Post-Processing Options:
    -t, --thumbnail                     Embed the thumbnail into the final file
        --add-metadata                  Write basic metadata to the final file
        --metadata <KEY=VALUE>          Override metadata written by --add-metadata,
                                        KEY=VALUE (VALUE is a format template; empty omits
                                        the key)
        --mkv                           Mux into mkv instead of mp4 (ignored for audio
                                        only) [default: mp4]
        --separate-audio                Also save the audio as a separate file
        --ffmpeg-path <PATH>            ffmpeg executable to use [default: ffmpeg]

### Interrupt (Ctrl-C) Options:
        --merge                         Automatically merge files when the download is
                                        cancelled [default: ask]
        --no-merge                      Skip merging files when the download is cancelled
        --save                          Keep downloaded files on cancel if not merging
                                        [default: ask]
        --no-save                       Delete downloaded files on cancel if not merging
        --save-state                    Leave files for resuming later on cancel, if not
                                        saving files [default: ask]
        --no-save-state                 Do not leave files for resuming later on cancel

### Extraction Options:
    -c, --cookies <FILE>                Netscape-format cookies file (needed for
                                        members-only streams)
        --ytdlp-path <PATH>             yt-dlp executable used for URL extraction
                                        [default: yt-dlp]
        --ytdlp-opts <OPTIONS>          Extra arguments for yt-dlp, e.g. '--extractor-args
                                        youtube:player_client=web'
        --ytdlp-info                    Let yt-dlp extract stream info; ytarchive only
                                        downloads fragments

### Network Options:
    -4, --ipv4                          Force IPv4
    -6, --ipv6                          Force IPv6
        --proxy <URL>                   Proxy URL (http, https, socks5, or socks5h)

### Verbosity Options:
    -q, --quiet                         Print nothing except prompts
        --error                         Print only errors
        --warn                          Print warnings and errors (default)
    -v, --verbose                       Verbose output
        --debug                         Debug output
        --trace                         Trace output
        --newline                       Print progress on new lines instead of updating
                                        one line

### Quality and codec

`QUALITY` is a `/`-separated list, most wanted first, such as `1080p60/720p/best`; `max1080p` is the best quality up to 1080p, and `audio_only` records only the audio. `--codec` takes a list the same way, e.g. `vp9/h264`. See [Quality and codec](docs/USAGE.md#quality-and-codec) for every value and the fallbacks.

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

## Credits

- [Kethsar/ytarchive](https://github.com/Kethsar/ytarchive): the original ytarchive. This port follows its design, flags, and file formats.
- [dreammu/ytarchive](https://github.com/dreammu/ytarchive): the fork this port is based on (yt-dlp extraction, background URL refresh, fragment retry logic, `--ytdlp-info`).
- [CanOfSocks/livestream_dl](https://github.com/CanOfSocks/livestream_dl): the ideas behind `--sqlite` storage, resuming by re-fetching only gaps, and `--recover-private`.