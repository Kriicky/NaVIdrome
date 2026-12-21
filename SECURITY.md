# Security policy

## Reporting a vulnerability

Please do not open a public issue for security problems.

Report privately using GitHub private vulnerability reporting: <https://github.com/Kriicky/NaVIdrome/security/advisories/new>.

Include what you found, how to reproduce it, and the version. Expect an acknowledgement within a few days. There is no bug bounty.

## Supported versions

Only the latest release receives fixes.

## Threat model in short

- NaVIdrome is a PengVIn mod that talks to a Navidrome server over **plain HTTP only** (no TLS support yet). Put the server on a trusted network, such as Tailscale, and do not expose it directly to the internet.
- Credentials live in `navidrome.toml`, which is git-ignored and excluded from update ZIPs. Navidrome passwords are sent as a salted MD5 token (Subsonic auth); if the server rejects salted tokens, the mod falls back to a plain `p`. Jellyfin passwords go to `AuthenticateByName` and Plex uses an `X-Plex-Token`.
- All network I/O runs in the bundled `navidrome-bridge` helper program on the host, since the game process runs in a loopback-only network namespace.
