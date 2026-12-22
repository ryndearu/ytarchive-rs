# What isn't tested

- **`-6`** (the test machines had no IPv6).
- **Members-only streams and cookies** with a real account.
- **A stream that ends mid-download** when YouTube itself ends it.
- **A real stream that YouTube serves for less than 7 days** (fake server only): the recording starts at the oldest fragment still served.
- **Retry exhaustion on a real stream** (fake server only): a live stream resets the count, and an ended one starts no download.
- **A dropped connection on the last fragments of an ended stream:** they're tried again.
- **`--recover-private` on a real stream going private** (fake server only).
- **`--sqlite` on a hard disk or network share**: on NVMe limited to 5 MB/s, one insert paused up to about 3.4 s.
- **Sleep/suspend during waits:** scheduled streams, `-r`, `--monitor-channel`, `--start-delay`, `--recover-private` rounds, and the 15-second extraction cooldown.
- **Slower channel checks when YouTube keeps failing:** the wait stops growing at 10 minutes, and `Retry-After` is followed.
- **The default consent cookie from an EU/EEA address.**
- **Several recordings at once with `--simultaneous-streams`:** for over 7 hours, and when YouTube ends one of them (it isn't recorded again).
- **A recording over 7 hours:** it goes on without gaps after the first URLs expire (about 6 hours).
- **Staying awake on macOS and Linux:** the PC doesn't go to sleep while recording (`pmset -g assertions` or `systemd-inhibit --list` shows it), also after a first Ctrl-C, and can sleep again once ytarchive exits or is killed.
- **Local time on Linux and macOS:** log lines and "Stream started at time" show the system's time zone, not UTC.
