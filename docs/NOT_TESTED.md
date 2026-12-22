# What isn't tested

- **Members-only streams and cookies** with a real account.
- **`--sqlite` on a hard disk or network share**: on NVMe limited to 5 MB/s, one insert paused up to about 3.4 s.
- **Sleep/suspend during the 15-second extraction cooldown.**
- **The default consent cookie from an EU/EEA address.**
- **Several recordings at once with `--simultaneous-streams`:** for over 7 hours, and when YouTube ends one of them (it isn't recorded again).
- **A recording over 7 hours:** it goes on without gaps after the first URLs expire (about 6 hours).
