#!/usr/bin/env python3
"""List your Navidrome playlists (and starred / random sanity counts).

Usage:
    NAVIDROME_SERVER=http://192.168.1.10:4533 \\
    NAVIDROME_USER=you NAVIDROME_PASSWORD=secret \\
        python3 tools/list_playlists.py

Or pass --server / --user / --password. Stdlib only.
"""

import argparse
import hashlib
import os
import secrets
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET


def auth_params(user, password, token=None):
    salt = secrets.token_hex(8)
    params = {"u": user, "v": "1.16.1", "c": "list-playlists", "f": "xml", "s": salt}
    if token:
        params["t"] = token
    elif password:
        params["p"] = hashlib.md5((password + salt).encode()).hexdigest()
    return params


def get(server, endpoint, user, password, token, extra=None, plain=False):
    if plain:
        params = {"u": user, "v": "1.16.1", "c": "list-playlists", "f": "xml",
                  "p": password or ""}
    else:
        params = auth_params(user, password, token)
    params.update(extra or {})
    url = f"{server.rstrip('/')}/rest/{endpoint}.view?{urllib.parse.urlencode(params)}"
    with urllib.request.urlopen(url, timeout=10) as response:
        root = ET.fromstring(response.read())
    if root.get("status") == "failed":
        error = root.find(".//{*}error")
        message = error.get('message') if error is not None else '?'
        if not plain and message == "Wrong username or password" and password:
            print("Salted MD5 auth rejected; falling back to plain password auth.")
            return get(server, endpoint, user, password, token, extra, plain=True)
        raise SystemExit(f"{endpoint}: {message}")
    return root


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--server", default=os.environ.get("NAVIDROME_SERVER",
                                                           "http://192.168.1.10:4533"))
    parser.add_argument("--user", default=os.environ.get("NAVIDROME_USER"))
    parser.add_argument("--password", default=os.environ.get("NAVIDROME_PASSWORD"))
    parser.add_argument("--token", default=os.environ.get("NAVIDROME_TOKEN"))
    args = parser.parse_args()
    if not args.user or not (args.password or args.token):
        parser.error("need --user plus --password or --token (env: NAVIDROME_USER / "
                     "NAVIDROME_PASSWORD / NAVIDROME_TOKEN)")

    ping = get(args.server, "ping", args.user, args.password, args.token)
    print(f"Connected: {ping.get('serverVersion')} (API {ping.get('version')})")
    root = get(args.server, "getPlaylists", args.user, args.password, args.token)
    playlists = root.findall(".//{*}playlist")
    if not playlists:
        print("No playlists.")
    for playlist in playlists:
        print(f"  {playlist.get('id'):>10}  {playlist.get('name')}  "
              f"({playlist.get('songCount', '?')} songs)")
    starred = get(args.server, "getStarred", args.user, args.password, args.token)
    print(f"Starred songs: {len(starred.findall('.//{*}child'))}")
    print('Tip: set source = "playlist:<id>" or "playlist-name:<name>" '
          "in navidrome.toml.")


if __name__ == "__main__":
    main()
