<p align="center">
  <img src="header.jpeg" alt="NaVIdrome" width="100%" />
</p>

## NaVIdrome for PengVIn

NaVIdrome adds a radio station fed by a [Navidrome](https://www.navidrome.org),
[Jellyfin](https://jellyfin.org) or [Plex](https://www.plex.tv) server
instead of a local folder. This Linux x86-64 build targets GTA VI
1.0.2.1 and PengVIn mod ABI 1.4 (currently `0.3.2-dev.1`). It needs no
separate VISE install or external audio player, and talks plain HTTP —
ideal for a server on Tailscale.

It is a fork of [pengvin-custom-radio](https://github.com/Atitla/pengvin-custom-radio):
the station registration, wheel, receiver detection and Symphonia decode
pipeline are the starting point, adapted from PengVIn's spotify-radio
example. The folder scanner is replaced by a server client (Subsonic for
Navidrome, JSON for Jellyfin and Plex), tracks are downloaded into a local
cache in their original format, and playback scrobbles back to the server.
Later work — the append-at-unlocked station install, learned normalization
targets, dynamic volume and spatial playback — builds on
[ytmusic-radio](https://git.gtahub.st/pengvin-community/pengvin-community-mods/src/branch/main/ytmusic-radio)
and [desktop-radio](https://github.com/Moosky73/desktop-radio).

Note: Jellyfin and Plex have Minimal testing and may encounter issues with AUTH and or bugs.
(see Issue #1) if you do have any problems please make a post on issues and ill try and fix
it ASAP.

## Install

1. Close the game. Find your mods folder in **PengVIn Launcher → Mods**.
2. Extract the ZIP directly there. You should see `navidrome/mod.toml`,
   `navidrome/libnavidrome.so` and `navidrome/navidrome.example.toml`.
3. Copy the example to `navidrome/navidrome.toml` and fill in your server,
   username and password. Find playlist IDs with:

   ```sh
   python3 navidrome/tools/list_playlists.py   # included in the release ZIP
   ```

   Pick `backend = "navidrome"`, `"jellyfin"` or `"plex"` and set the matching
   credentials: a username plus password or token for Navidrome/Jellyfin, or
   just `token = "your X-Plex-Token"` for Plex. The config file is *not*
   overwritten by update ZIPs.
4. Enable **NaVIdrome** in the launcher and start the game normally. Turn on
   a vehicle radio, headphones, or an in-world radio and select **NaVIdrome**
   at the end of the station list.

NaVIdrome appends itself after whatever stations are already unlocked, so
it can coexist with another station-adding mod (the wheel picks its own
tile by append order). If another mod already occupies a slot, NaVIdrome
lands just after it rather than hard-binding a fixed index.

PengVIn's game process runs in a loopback-only network namespace, so all
network I/O goes through the bundled `navidrome-bridge` helper program,
started on the host via the programs API (`network = true` in `mod.toml`)
and talking to the mod over pipes. If the helper cannot start, the mod
falls back to direct HTTP (e.g. in the mock-host smoke test).

## Sources

Pick the queue in **PengVIn → Mods → NaVIdrome → Playlist**: every playlist
on the server (by name, resolved on each poll) plus Starred, Random and
All, or "From navidrome.toml" to use the file verbatim. Changing it takes
wakes the poll, so the new queue loads right away; the choice is
remembered between sessions, and newly created playlists appear after a
restart. The `source` in `navidrome.toml` sets the initial pick. The queue
is re-fetched every `poll_secs` (default 60s), so playlist edits sync
without a restart; the Mod Menu's **Refresh playlist now** button refetches
immediately instead of waiting out the poll.

| Source | Meaning |
| --- | --- |
| `playlist:<id>` | One playlist by ID (stable if renamed) |
| `playlist-name:<name>` | One playlist, resolved by name each poll |
| `starred` | Starred songs (Navidrome), favorites (Jellyfin), loved (Plex) |
| `random` | Shuffled random songs; reshuffles every 20 polls |
| `genre:<name>` | Songs by genre |
| `all` | Whole music library (album by album on Navidrome, max 200 albums; max 5000 tracks on Jellyfin/Plex) |

Playlists play shuffled by default (`shuffle = true` in `navidrome.toml`); other sources play in server order. All sources loop. Next/previous skip in either
direction, and bad or unreachable tracks are skipped and retried on the
next poll.

## Scrobbling

With `scrobble = true` (default) the mod reports the track when it starts
and once half the track has played, or four minutes in, whichever comes
first — the usual Subsonic rule. Navidrome gets `nowPlaying` + `scrobble`,
Jellyfin gets `Sessions/Playing` + `Sessions/Playing/Progress`, and Plex
gets `/:/timeline` + `/:/scrobble`. Scrobbles land in the server's play
history (and in plugins that read it, e.g. navidrome-wrapped).

## Audio

Tracks are fetched in their **original format** (no transcoding) —
`stream.view` for Navidrome, `/Items/{id}/Download` for Jellyfin, and the
media part's `key` for Plex — and cached under the mod's data directory
(`navidrome-cache/`). Cached tracks play instantly on repeat visits; delete
that folder to clear the cache. Supported codecs are the same as the
reference mod: MP3, FLAC, PCM WAV, Ogg Vorbis, AAC and AAC in M4A.
Cover art comes from `getCoverArt` (Navidrome), primary images (Jellyfin)
or the track's `thumb` (Plex).

**Normalize volume** (Mod Menu, on by default) measures each cached track
once when it starts and scales it toward a common loudness, so a quiet
recording and a loud one sit at the same level. The measurement uses
gated RMS over 100 ms windows, so quiet intros and verses do not dilute
the level, and a soft clip handles lone transients instead of crushing
the whole track to protect them. The target level is learned from the
GTA radio stations themselves: while a stock station plays, the mod
pools the game's own decoded audio energy and normalizes your tracks to
match it (falling back to a fixed level until enough stock radio has
been heard). With normalization on, NaVIdrome follows the game's radio
volume slider (radio × master) instead of having its own volume
control.

**Dynamic volume** (Mod Menu, on by default) dips the music slightly
while characters are speaking or on the phone, so dialogue stays clear.

**Keep playing when tuned away** (Mod Menu, on by default) keeps advancing
through the queue silently while another station is tuned in, so tuning
back lands on a different song.

**Spatial audio** (Mod Menu, off by default) routes playback through the
host's 3D mixer from the car's or speaker's position, with the player as
the listener — the music fades and pans as you walk away instead of staying
flat stereo. Stepping out of a vehicle with the engine still running keeps
the radio selected and sourced from the car (with or without spatial
audio on). It is experimental and falls back to flat stereo when no
source position is available; the host mixer also folds stereo down to
mono for spatial voices.

## Controls

The keyboard shortcuts come from the reference mod; the controller binding
follows [desktop-radio](https://github.com/Moosky73/desktop-radio):

- **Ctrl + Left / Right** for previous / next song.
- On Xbox, hold **D-pad Left** and tap **X** for previous or **B** for next
  (pressing both together in a single poll works too). Hold **D-pad Left**
  and squeeze **RT** to fast-forward or **LT** to rewind.
- Under **Pause → Settings → PengVIn → Mods**, toggle D-pad shortcuts,
  gameplay notifications, normalization, dynamic volume, keep-playing-when-
  tuned-away and spatial audio, and use **Refresh playlist now** to refetch
  the queue immediately. There is no volume slider: normalized tracks
  follow the game's own radio volume.

## Build from source

Use Linux x86-64, Rust with Cargo (tested with 1.100), Python 3 and
FFmpeg for the smoke test. Place a PengVIn source checkout beside this
repository, with its SDK at `../PengVIn/crates/pengvin-mod`. The tested
revision is `bd66bedcb0c35edd55cee7e90a3a0a9e207dce47`. The smoke test
runs the release ELF in the SDK's mock host against Python mock servers
speaking Subsonic (Navidrome), Jellyfin JSON and Plex JSON, serving
generated sine-wave tracks.

```sh
cargo test --locked
python3 tests/smoke.py
python3 package.py
```

The installer archive is written to `../navidrome-linux-x86_64.zip`.

## Credits

NaVIdrome stands on work by the following people and projects:

- **[Atitla](https://github.com/Atitla)** — author of
  [pengvin-custom-radio](https://github.com/Atitla/pengvin-custom-radio),
  the PengVIn fork this mod started from.
- **[kunaiss](https://github.com/kunaiss)** — author of the
  [original GTA6 Custom Radio project](https://github.com/kunaiss/GTA-6-Custom-Radio-Station),
  which inspired Atitla's fork.
- **The PengVIn project** — the Rust mod SDK and its spotify-radio
  example (`mods/spotify-radio`), whose station registration, wheel,
  label and receiver-detection code NaVIdrome's `src/station/` is adapted
  from.
- **[pengvin-community](https://git.gtahub.st/pengvin-community/pengvin-community-mods)**
  — the ytmusic-radio mod, the model for the append-at-unlocked station
  registry and the game's own volume sliders.
- **[Moosky73](https://github.com/Moosky73)** — author of
  [desktop-radio](https://github.com/Moosky73/desktop-radio), the reference
  for the controller binding and the loudness-matching approach.
- **Crates:** Symphonia for decoding, Rubato for sample-rate conversion,
  image for cover art, and libc — with no other dependencies (the MD5,
  HTTP and JSON handling are hand-rolled).
- **Servers:** the [Subsonic API](https://www.subsonic.org/pages/api) as
  implemented by [Navidrome](https://www.navidrome.org), plus the
  [Jellyfin](https://jellyfin.org) and [Plex](https://www.plex.tv) APIs.

The Rust mod is licensed under GPL-3.0-or-later. The ZIP includes
dependency notices and the GPL text in `licenses/pengvin-mod/`. It contains
no game files or music.

Portwatch id: portwatch-verify-jk7vp94nyywu
