# Changelog

All notable changes to NaVIdrome are documented here. Dev builds are
pre-releases on the way to the next main release.

## [0.3.0-dev.1] — Dev build

### Added

- **Normalization target learned from GTA radio stations.** While a stock
  station plays, the mod samples the game's own decoded audio and
  normalizes Navidrome tracks to match its level (falling back to a fixed
  level until enough stock radio has been heard).
- **Dynamic volume.** The music dips slightly while characters are
  speaking or on the phone, so dialogue stays clear. Toggleable in the
  Mod Menu (on by default).
- **Manual playlist refresh.** The Mod Menu's *Refresh playlist now*
  button refetches the queue immediately instead of waiting out the poll.
- **Normalize volume, keep playing when tuned away, and spatial audio**
  Mod Menu settings. Spatial playback routes through the host's 3D mixer
  from the car or loudest world speaker.
- `tools/list_playlists.py` is now bundled in the release ZIP.

### Changed

- The Mod Menu volume slider is gone: with per-track normalization the
  level follows the game's own radio volume (radio slider × master).
- The station registry appends itself after whatever stations are already
  unlocked instead of hard-binding a fixed slot, so it can coexist with
  another station-adding mod.
- Normalization target lowered (0.18 → 0.15 RMS) before the learned
  reference took over.

### Fixed

- A signature byte typo (`0x5c` for `0xc5`) that stopped the mod from
  initializing on the real title.
- Radio registry changes (the game moving our station or rebuilding the
  table) no longer shut the station off for good: the entry is re-adopted
  or re-installed, with our published counts kept as the baseline.

## [0.2.0]

- Jellyfin and Plex backends alongside Navidrome, with the same sources
  and scrobble rule.
- Playlist picker in the Mod Menu; shuffling by default.

## [0.1.0]

- First preview: Navidrome playlists on vehicle radios, headphones,
  phone radio, and interactive stereos.
