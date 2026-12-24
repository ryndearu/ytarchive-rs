# What isn't tested

- **Members-only streams and cookies** with a real account (which must not get the "signed out" warning).
- **`--sqlite` on a hard disk or network share**: on NVMe limited to 5 MB/s, one insert paused up to about 3.4 s.
- **A stream over 10 minutes late** (checked every 60 seconds from then on).
- **A break in the stream at the `--capture-until` time** (it should end about 3 minutes later, with one fragment reported missing).
- **Sleep/suspend during the 15-second extraction cooldown.**
- **The default consent cookie from an EU/EEA address.**
- **YouTube ending one of several recordings with `--simultaneous-streams`** (it isn't recorded again).
- **A real recording over 7 hours**, also with `--simultaneous-streams`: URLs that expire (after about 6 hours) were only simulated.
