# Changelog

All notable changes to NaVIdrome are documented here. Dev builds are
pre-releases on the way to the next main release.

## [0.3.2-dev.1] — Dev build

### Changed

- **Normalization measures gated RMS.** Each track is now measured in
  100 ms windows, dropping quiet intros and verses (absolute and
  relative gates) instead of letting them dilute the level, and the
  boost range is widened to 6×. A soft clip in the transport takes over
  above 0.90, so a lone transient no longer drags the whole track down.
- **The learned normalization target pools energy** over heard stock
  stations (decaying with a 30 s half-life) instead of averaging
  per-buffer RMS values, which over-weighted short quiet buffers and
  depended on Opus packet size. The pool floor is raised to RMS 0.04 so
  engine rumble and room tone do not drag the target down over a long
  session.
- **Spatial voices lowpass with distance.** The host's spatial filter
  is now driven from the listener–source distance (16 kHz at the 2 m
  reference, down to ~1.2 kHz at the 40 m cutoff), so distant cars and
  speakers sound muffled like air absorption instead of just quieter.
- **Level diagnostics in the mod log.** Each track logs the
  normalization target and gain it was measured with, and a `level:`
  line every 30 s reports the target, duck factor, raw game-audio
  level and applied gain.

### Fixed

- **Stepping out of a vehicle with the engine still running keeps the
  radio on.** The unseated receiver now reports the last car as a
  powered `UnseatedCar` state instead of dropping to the personal
  receiver, so playback no longer pauses (or goes silent under
  continuous playback) when you get out. Spatial sourcing follows the
  same rule and no longer forgets the car on a transient native query
  failure.
- **The first track of a session no longer locks into flat stereo.**
  The pump loop used to start playback before the first script tick
  reported spatial/source state; the first start now waits briefly for
  it (falling back to flat after a second), and logs when spatial is
  enabled but no source position is available.
- **Dynamic volume no longer sits ducked all session.** The duck
  threshold was 0.075, below the 0.09–0.15 level of ordinary gameplay
  ambience and engine audio, so the music spent 90%+ of a session at
  0.55×. It is now 0.15, in dialogue/phone territory, so ducking
  engages when someone is actually talking.

## [0.3.1]

### Changed

- Controller binding now follows desktop-radio: D-pad Left is tested on
  the current reading, so pressing Left and X/B together in a single
  poll registers instead of being missed. The RT/LT seek capture keeps
  its "don't steal a pre-held trigger" behavior.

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
  from the car or loudest world speaker, staying attached as the car
  moves and after stepping out.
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

### Added

- **Jellyfin and Plex backends** alongside Navidrome, selected with the
  `backend` key in `navidrome.toml`. All six sources (`playlist:`,
  `playlist-name:`, `starred`, `random`, `genre:`, `all`) and the same
  scrobble rule work on every backend.
- **Token-only auth** for Plex (`X-Plex-Token`); Navidrome and Jellyfin
  accept either username + password or a `token`.

### Fixed

- Jellyfin 12 disables legacy authorization: the client identity is now
  sent in the `Authorization: MediaBrowser …` header, with the legacy
  `X-Emby-*` forms kept for older servers.

## [0.1.0]

### Added

- First preview: a PengVIn radio mod (fork of PengVIn's custom-radio
  example) fed by a Navidrome server instead of a local folder, playing
  on vehicle radios, headphones, phone radio, and interactive stereos.
- **Sources:** `playlist:<id>`, `playlist-name:<name>`, `starred`,
  `random`, `genre:<name>`, and `all`. Playlists are re-polled so edits
  sync, and shuffle is on by default.
- **Scrobbling** at 50% of the track or 4 minutes, so plays count on
  the server.
- **Mod Menu source picker**, populated from the server at startup; the
  `source` in `navidrome.toml` sets the initial pick.
- Tracks stream in their **original format** (no transcode) and are
  cached locally; cover art comes from the server.
- Plain HTTP only, suited to a server on Tailscale.
- `tools/list_playlists.py` helper to list server playlists and IDs.
- Auth negotiated at startup: salted MD5 first, plain password fallback.

### Fixed

- The station re-installs when the game rebuilds the radio registry,
  and retries instead of stopping on transient registry mismatches.

### Notes

- All network I/O goes through a host-side `navidrome-bridge` helper,
  because the game process runs in a loopback-only network namespace.
