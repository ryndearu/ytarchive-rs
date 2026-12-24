# What isn't tested

- **Members-only streams and cookies** with a real account (which must not get the "signed out" warning).
- **Sleep/suspend during the 15-second extraction cooldown.**
- **The default consent cookie from an EU/EEA address.**
- **YouTube ending one of several recordings with `--simultaneous-streams`** (it isn't recorded again).
- **A real recording over 7 hours**, also with `--simultaneous-streams`: URLs that expire (after about 6 hours) were only simulated.
