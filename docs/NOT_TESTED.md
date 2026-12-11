# What isn't tested

- **`-6`** (the test machines had no IPv6).
- **Members-only streams and cookies** with a real account.
- **A stream that ends mid-download** when YouTube itself ends it.
- **Retry exhaustion on a real stream** (fake server only): a live stream resets the count, and an ended one starts no download.
- **Near-head transport error retries on a real ended stream** (fake server only).
- **`--recover-private` on a real stream going private** (fake server only).
- **The 5-hour background URL refresh.**
- **`--sqlite` on a hard disk or network share**: on NVMe limited to 5 MB/s, one insert paused up to about 3.4 s.
- **Sleep/suspend during waits:** scheduled streams, `-r`, `--monitor-channel`, `--start-delay`, `--recover-private` rounds, and the 15-second extraction cooldown.
- **The default consent cookie from an EU/EEA address.**
