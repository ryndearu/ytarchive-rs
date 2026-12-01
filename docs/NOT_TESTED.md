# What isn't tested

- **`-6`** (the test machines had no IPv6).
- **Members-only streams and cookies** with a real account.
- **A stream that ends mid-download** when YouTube itself ends it.
- **Retry exhaustion against a real stream** (fragments blocked when the stream ends), only against the fake server: on a live stream the retry count resets, and on an ended stream no download starts.
- **Near-head transport error retries on a real ended stream** (tested only against the fake server).
- **`--recover-private` against a real stream going private** (only the fake server was used).
- **The 5-hour background URL refresh.**
- **Adaptive HTTP/2 windows** speeding up fragments on a high-latency link (no difference showed on a real download through run-to-run noise).
- **A channel stream found on `/streams`** being read from its watch page once: YouTube's `/streams` grid now uses `lockupViewModel` items, which aren't parsed, so every lookup falls back to `/live`.
- **`--sqlite` on a hard disk or network share**: on NVMe limited to 5 MB/s, one insert paused up to about 3.4 s.
- **Sleep/suspend during waits:** scheduled streams, `-r`, `--monitor-channel`, `--start-delay`, `--recover-private` rounds, and the 15-second extraction cooldown.
- **Windows rename and delete retries** while antivirus holds a `.state`, storage, or temp file, or keeps a deleted one in a folder being removed.
- **Closing the Windows console** stopping the download like `SIGTERM`.
- **The default consent cookie from an EU/EEA address.**
- **A Windows `-o` starting with `\` or `/`** landing on the current drive's root.
- **A Windows console without ANSI support** (colors should turn off).
