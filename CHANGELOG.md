# Changelog

All notable changes are documented here. Format based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow [SemVer](https://semver.org).

## [1.2.1]

### Fixed
- The battery indicator got stuck on the last recorded percentage after a device was
  disconnected ([#12]). Windows keeps the last battery value of a paired Bluetooth Classic
  device that is switched off, and the "connected" device query could still return it. A level
  is now only shown while the device itself confirms it is connected, both before and after the
  reading is taken.
- A Bluetooth query or read that never answered (for example a GATT read racing a
  disconnection) could leave the refresh marked as in progress forever, so the overlay never
  updated again. Every wait now gives up after a timeout inside a 20 s refresh budget, and a
  refresh that is still stuck after 60 s is abandoned so polling can recover.

## [1.2.0]

### Added
- **Show devices** submenu: untick a device to hide it from the overlay, tooltip and notifications.
  Hidden devices stay listed (even when disconnected) so they can be shown again.
- **Low battery at** submenu: pick the low-battery threshold (10, 15, 20, 25 or 30 %; default 20 %).
- **Low battery notifications** menu option to turn the Windows notification on or off.
- New registry values `Threshold`, `Notify` and `Hidden` store these choices.

### Fixed
- The overlay could still cover the leftmost tray icons (e.g. the `^` hidden-icons chevron)
  after upgrading: an old `Right` saved while the tray was narrower became a negative gap.
  The gap is now never negative, and dropping the overlay onto the tray snaps it back to the edge.
- Changing display scale, resolution, primary monitor or taskbar size left the overlay with the
  old font size and height. The app now restarts itself within a second when any of these change.

### Changed
- `Gap` is now saved at 96 DPI (scaled to the current DPI on load), so the chosen spacing
  survives scale changes.

## [1.1.2]

### Fixed
- The overlay stayed in place when the notification area grew (e.g. a Windows Update icon
  appeared) and ended up covered by the tray icons. It is now anchored to the tray's left edge
  and follows it within a second as icons appear or disappear ([#7]).
- `app.manifest` still reported version 1.1.0.

### Changed
- The saved position is now the distance to the notification area (`Gap` in the registry)
  instead of an absolute X (`Right`). An existing `Right` value is converted automatically.
- Bug report form: new *What should have happened?* field, `--list` instructions for
  PowerShell and Git Bash, clearer *Taskbar and display setup* field.
- New `issue-triage` workflow: issues without an assignee or a label get `needs-triage`.

## [1.1.1]

### Fixed
- *Start with Windows* silently stopped working after the executable was moved, renamed or
  replaced (e.g. upgrading from 1.0.0's `BatteryMonitor.exe`): the startup entry kept pointing
  to the old file. The app now re-points the entry to itself every time it starts, so opening
  the new version once is enough — no need to untick and tick the option again.

### Changed
- Dependency updates: `windows-registry` 0.100, GitHub Actions `checkout` v7,
  `upload-artifact` v7, `attest-build-provenance` v4.

## [1.1.0]

### Added
- Windows notification when a device drops to 20 % or below (once per device, re-armed after it charges or reconnects).
- Menu and tooltip in English or Spanish, following the Windows display language (previously Spanish only).
- Live light/dark theme switching, no restart needed.
- Release builds published automatically with a portable ZIP, `SHA256SUMS.txt` and build provenance attestation.

### Fixed
- Two identical devices on the same protocol (e.g. two "Xbox Wireless Controller") were merged into one.
- `--list` printed nothing when run directly from a terminal (without `| more`).

### Changed
- The executable is now `WirelessBatteryMonitor.exe` (was `BatteryMonitor.exe`).
  **Upgrading from 1.0.0 with *Start with Windows* on:** exit the old version, delete it,
  start the new one and tick *Start with Windows* again so the entry points to the new file.

## [1.0.0]

- First public release.

[1.2.1]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/releases/tag/1.2.1
[1.2.0]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/releases/tag/1.2.0
[1.1.2]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/releases/tag/1.1.2
[1.1.1]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/releases/tag/1.1.1
[#12]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/issues/12
[#7]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/issues/7
[1.1.0]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/releases/tag/1.1.0
[1.0.0]: https://github.com/PabloGonSan8/windows-wireless-battery-monitor/releases/tag/1.0.0
