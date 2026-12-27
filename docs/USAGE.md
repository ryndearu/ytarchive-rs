# Usage

Details beyond the [README](../README.md).

## Quality and codec

`QUALITY` is a `/`-separated list, most wanted first: `audio_only`, `144p`, `240p`, `360p`, `480p`, `720p`, `720p60`, `1080p`, `1080p60`, `1440p`, `1440p60`, `2160p`, `2160p60`, `best`. The first one the stream offers wins. `1080p` also matches 1080p60 if that's the only 1080p. `max1080p` (or another height, like `max720p`) is the best quality up to that height. If the stream offers none of them, the nearest one to the first is used without asking: the same height at another frame rate, else the next lower, else the next higher one.

`--codec` is a `/`-separated list of `av1` (or `av01`), `vp9` (`vp09`), `h264` (`h.264`, `avc`, `avc1`), or `best` (`any`, = `av1/vp9/h264`). Codecs are tried in the order listed, so `vp9/best` tries VP9 first, then AV1 and H.264. Unlisted codecs are a fallback when none of the listed ones are offered. Without the option, `best` is used and the codec is never asked for.

`best` quality and a codec combine: the highest quality is picked first, then the codec at that quality, falling back to other codecs there.

## Times and durations

Durations accept units (`1d8h10m`, `90s`) or time strings (`01:30:00`). `--live-from` also accepts negative durations (`-30m`), `now`, the last time your clock showed a time (`T20:30`; without the `T` it means 20 minutes and 30 seconds), and a date and time up to 7 days ago (`2026-12-24 20:30`). On a stream that hasn't started, only `now` works; use `--start-delay` to start later. `--capture-until` takes a clock time (`22:00`, `22:00:30`), which is tomorrow's if it has passed today, or a date and time (`2026-12-31 22:00`; not with `--monitor-channel`); it's ignored for a stream that has ended. Together with `--capture-duration`, whichever comes first ends the recording. With `--monitor-channel` or `--simultaneous-streams`, `-30m` records a stream that hasn't been live that long from its beginning.

## Recording a channel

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

## File names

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

## Output template keys

`-o` accepts `%(key)s` placeholders: `id`, `title`, `channel_id`, `channel`, `upload_date`, `start_date`, `publish_date`, `year`, `month`, `day`, `start_time`, `hours`, `minutes`, `seconds`, `start_utc` (`2026-11-07T01:02:03Z`), `quality` (`1080p60`, `audio_only`), `codec` (`av1`, `vp9`, `h264`; `aac` for audio only), `url`. `description` is accepted but expands to nothing in file names. yt-dlp's other forms, such as `%(title).50s`, aren't supported: they stay in the name as they are, with a warning. Other dates and times are in your PC's time zone, like the log (Go used UTC), and `upload_date` is the day the stream started.

## Private streams and missing fragments

By default, a stream that goes private mid-recording ends the download. With `--recover-private`, ytarchive keeps trying:

- The URLs it already has usually keep working until they expire, about 6 hours after issue. Every missing fragment is retried with every URL used (starting with the one that last worked), in rounds 5 minutes apart, until all are recovered, the URLs expire, or an hour passes with nothing recovered. A round ends early once 20 fragments in a row are refused. Ctrl-C stops it as usual. This is best effort: YouTube often refuses the URLs right away once a stream is private.
- It turns on `--sqlite`, since recovered fragments arrive out of order. Fragments go to `{name}.f{itag}.sqlite` in the temporary folder and are put in order at the end, so the download needs about as much extra space as the stream until it's muxed.
- Fragments still missing at the end: the file is merged anyway and the missing sequence numbers are listed, as ranges with their times since the stream started (`500-1939 (41:40-2:41:40)`). If the URLs haven't expired, the temporary folder (the database also holds the stream info and URLs) and `.state` files are kept, and ytarchive says until when they're usable.
- To retry, rerun the command with `--recover-private` and the video's URL (not the channel's). It needs the state files, so the two can't be combined with `--disable-save-state`. If the stream can still be looked up, the download resumes with fresh URLs; otherwise it uses the info and URLs saved in the database. The new file gets a `-1` suffix. A retry that recovers nothing after an earlier run already merged everything makes no new file and exits 1; the temporary folder is removed once the URLs have expired. If the earlier run never merged (it was stopped, or it or ffmpeg failed), its file is gone (moved, deleted, or another name or format asked for), or you choose to merge after Ctrl-C, the retry merges what it has. Delete the temporary folder to stop retrying.
- A download always resumes in the storage it started with. Adding `--recover-private` when resuming a non-`--sqlite` download keeps its `.ts` data, but that download continues without recovery.

## PO tokens and cookies

yt-dlp does the extraction, so pass PO tokens to it with `--ytdlp-opts`, e.g. `--ytdlp-opts "--extractor-args youtube:po_token=..."`. yt-dlp doesn't merge `youtube:` extractor args: these replace any from your yt-dlp config, so repeat the ones you need. Cookies (`-c cookies.txt`, Netscape format) are used by yt-dlp and by ytarchive's own requests to the watch, `/live`, and `/streams` pages.

yt-dlp gets the cookies file itself, so it can save refreshed cookies back. The file must start with `# Netscape HTTP Cookie File`, or yt-dlp refuses it. Several ytarchive programs can use the same file; they take turns running yt-dlp. JSON cookie exports aren't supported. If YouTube doesn't accept the cookies as a login, a warning says so at the first check (not with `--ytdlp-info`).

## Proxy

Without `--proxy`, the proxy environment variables (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`) are used. The proxy configured in the Windows or macOS system settings is not.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Recorded and muxed, also after Ctrl-C and choosing to merge |
| 1 | Nothing was recorded, saving or muxing it failed, or Ctrl-C at a question before recording |
| 2 | Stopped with Ctrl-C without merging, or a mistake in the options or the URL |
| 130 | Stopped with a second Ctrl-C |
| 143 | Stopped by SIGTERM, or by closing the window on Windows |
| other | ffmpeg's own exit code (128 plus the signal if one killed it) |

With several streams it's the highest code. `--monitor-channel` runs until it's stopped, and a stream that failed earlier doesn't change its code.
