"""Load our release ELF in the SDK's mock host, against mock servers.

The Python server (stdlib only) serves generated sine waves in every format
the decoder supports, a playlist controlled by a ``playlist-state`` file in
the working directory, cover art, and records scrobble calls. It speaks all
three backends: Subsonic XML for Navidrome, JSON for Jellyfin and Plex.
"""

import json
import os
import shutil
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

from contracts import signatures

ROOT = Path(__file__).resolve().parents[1]
SDK = ROOT.parent / "PengVIn/crates/pengvin-mod"

FORMATS = ["wav", "flac", "mp3", "ogg", "m4a", "aac"]

OK = (
    '<subsonic-response xmlns="http://subsonic.org/restapi" '
    'status="ok" version="1.16.1" type="navidrome" serverVersion="mock">'
)


def build_host(tmp):
    # Reuse the SDK's private mock table without modifying the checkout.
    src = tmp / "src"
    shutil.copytree(SDK / "src", src)
    lib = src / "lib.rs"
    anchor = "mod tests {"
    code = lib.read_text()
    if code.count(anchor) != 1:
        raise RuntimeError(f"Expected one test module in {lib}")
    lib.write_text(code.replace(anchor, anchor + '\n    include!("radio_smoke.rs");'))

    smoke = (ROOT / "tests/radio_smoke.rs.inc").read_text()
    wheel = (ROOT / "tests/wheel_mock.rs.inc").read_text()
    (src / "radio_smoke.rs").write_text(smoke.replace("// WHEEL_MOCK", wheel))
    checks = "".join(f"put(BASE+{addr}, &{list(data)});\n" for addr, data in signatures())
    (src / "checks.rs").write_text("{\n" + checks + "}")

    subprocess.run(
        ["rustc", "--edition=2024", "--test", lib, "-o", tmp / "host"],
        env=dict(os.environ, CARGO_MANIFEST_DIR=str(SDK)),
        check=True,
    )


def generate_tracks(tmp):
    ffmpeg = ["ffmpeg", "-v", "error", "-f", "lavfi", "-i"]
    cover = tmp / "cover.png"
    subprocess.run([*ffmpeg, "color=red:size=150x100", "-frames:v", "1", cover], check=True)

    for ext in FORMATS:
        # The WAV lasts long enough to check the progress bar halfway through.
        duration = 2 if ext == "wav" else 0.25
        rate = 96000 if ext == "flac" else 44100
        tone = f"sine=frequency=440:sample_rate={rate}:duration={duration}"
        command = [*ffmpeg, tone]
        if ext == "flac":
            command.extend(["-i", cover, "-map", "0:a", "-map", "1:v"])
            command.extend(["-c:v", "copy", "-disposition:v", "attached_pic", "-ac", "1"])
        else:
            command.extend(["-ac", "2"])
        subprocess.run([*command, tmp / f"tone.{ext}"], check=True)


def jf_track(index, ext):
    return {
        "Id": f"jf-{index}",
        "Name": f"{index} L'été à Liège",
        "Album": "Smoke",
        "AlbumId": "alb-1",
        "Artists": ["Smoke"],
        "AlbumArtists": ["Smoke"],
        "RunTimeTicks": 20_000_000 if ext == "wav" else 10_000_000,
        "PrimaryImageItemId": "cover-1",
        "MediaSources": [{"Container": ext.upper()}],
    }


def plex_track(index, ext):
    return {
        "ratingKey": str(index),
        "title": f"{index} L'été à Liège",
        "grandparentTitle": "Smoke",
        "parentTitle": "Smoke",
        "parentRatingKey": "55",
        "duration": 2000 if ext == "wav" else 1000,
        "thumb": f"/library/metadata/{index}/thumb",
        "Media": [{"container": ext, "Part": [{"key": f"/library/parts/{index}.{ext}"}]}],
    }


class MockServer(BaseHTTPRequestHandler):
    root: Path

    def log_message(self, *_args):
        pass

    def _send(self, body: bytes, content_type: str = "application/xml"):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _send_json(self, payload):
        self._send(json.dumps(payload).encode(), "application/json")

    def _send_empty(self, status=204):
        self.send_response(status)
        self.end_headers()

    def _record(self, label):
        with open(self.root / "scrobbles.log", "a") as log:
            log.write(f"{label} {self.path}\n")

    def _drain_body(self):
        length = int(self.headers.get("Content-Length", "0"))
        if length:
            self.rfile.read(length)

    def _state(self):
        state_file = self.root / "playlist-state"
        return state_file.read_text().strip() if state_file.exists() else "empty"

    def do_GET(self):  # noqa: N802 - stdlib name
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        query = parse_qs(parsed.query)
        state = self._state()

        # --- Navidrome (Subsonic XML) ---
        if path.endswith("/rest/ping.view"):
            self._send((OK + "</subsonic-response>").encode())
        elif path.endswith("/rest/getPlaylist.view"):
            entries = ""
            if state == "full":
                entries = (
                    '<entry id="broken" title="broken" artist="Smoke" isDir="false" '
                    'duration="1" suffix="mp3"/>'
                )
                for i, ext in enumerate(FORMATS):
                    entries += (
                        f'<entry id="{i}" title="{i} L\'été à Liège" album="Smoke" '
                        f'artist="Smoke" coverArt="cover1" isDir="false" '
                        f'duration="{2 if ext == "wav" else 1}" suffix="{ext}"/>'
                    )
            self._send(
                (OK + f'<playlist id="42" name="Smoke">{entries}</playlist>'
                      "</subsonic-response>").encode()
            )
        elif path.endswith("/rest/stream.view"):
            track_id = query.get("id", [""])[0]
            if track_id == "broken":
                self._send(b"broken", "audio/mpeg")
            elif track_id.isdigit() and int(track_id) < len(FORMATS):
                self._send((self.root / f"tone.{FORMATS[int(track_id)]}").read_bytes(),
                           "application/octet-stream")
            else:
                self.send_error(404)
        elif path.endswith("/rest/getCoverArt.view"):
            self._send((self.root / "cover.png").read_bytes(), "image/png")
        elif path.endswith(("/rest/scrobble.view", "/rest/nowPlaying.view")):
            self._record("subsonic")
            self._send((OK + "</subsonic-response>").encode())
        elif path.endswith("/rest/getPlaylists.view"):
            self._send(
                (OK + '<playlists><playlist id="42" name="Smoke"/></playlists>'
                      "</subsonic-response>").encode()
            )

        # --- Jellyfin (JSON) ---
        # Jellyfin 12 reads client identity only from the standard
        # Authorization header; reject anything else, like the real thing.
        elif path == "/System/Info":
            if not self.headers.get("Authorization", "").startswith("MediaBrowser"):
                self.send_error(401)
            else:
                self._send_json({"ServerName": "Mock Jellyfin", "Version": "12.0.0"})
        elif path == "/Users":
            self._send_json({"Items": [{"Id": "user-1", "Name": "smoke"}]})
        elif path == "/Playlists":
            self._send_json({"Items": [{"Id": "42", "Name": "Smoke"}],
                             "TotalRecordCount": 1})
        elif path == "/Playlists/42/Items":
            items = []
            if state == "full":
                items.append({
                    "Id": "jf-broken", "Name": "broken", "Album": "Smoke",
                    "AlbumId": "alb-1", "Artists": ["Smoke"], "AlbumArtists": ["Smoke"],
                    "RunTimeTicks": 10_000_000,
                    "MediaSources": [{"Container": "MP3"}],
                })
                items += [jf_track(i, ext) for i, ext in enumerate(FORMATS)]
            self._send_json({"Items": items, "TotalRecordCount": len(items),
                             "StartIndex": 0})
        elif path.startswith("/Items/") and path.endswith("/Download"):
            track_id = path.split("/")[2]
            if track_id == "jf-broken":
                self._send(b"broken", "audio/mpeg")
            elif track_id.startswith("jf-") and track_id[3:].isdigit() \
                    and int(track_id[3:]) < len(FORMATS):
                self._send((self.root / f"tone.{FORMATS[int(track_id[3:])]}").read_bytes(),
                           "application/octet-stream")
            else:
                self.send_error(404)
        elif path.startswith("/Items/") and "/Images/Primary" in path:
            self._send((self.root / "cover.png").read_bytes(), "image/png")
        elif path == "/Items":
            self._send_json({"Items": [], "TotalRecordCount": 0, "StartIndex": 0})

        # --- Plex (JSON) ---
        elif path == "/identity":
            self._send_json({"MediaContainer": {
                "friendlyName": "Mock Plex", "version": "1.0",
                "identifier": "com.plexapp.plugins.library"}})
        elif path == "/playlists":
            self._send_json({"MediaContainer": {"size": 1, "Metadata": [
                {"ratingKey": "42", "title": "Smoke", "playlistType": "audio"}]}})
        elif path == "/playlists/42/items":
            items = []
            if state == "full":
                items.append({
                    "ratingKey": "broken", "title": "broken", "grandparentTitle": "Smoke",
                    "parentTitle": "Smoke", "parentRatingKey": "55", "duration": 1000,
                    "Media": [{"container": "mp3",
                               "Part": [{"key": "/library/parts/broken.mp3"}]}],
                })
                items += [plex_track(i, ext) for i, ext in enumerate(FORMATS)]
            self._send_json({"MediaContainer": {
                "size": len(items), "totalSize": len(items), "offset": 0,
                "Metadata": items}})
        elif path.startswith("/library/sections/") and path.endswith("/all"):
            self._send_json({"MediaContainer": {
                "size": 0, "totalSize": 0, "offset": 0, "Metadata": []}})
        elif path == "/library/sections":
            self._send_json({"MediaContainer": {"Directory": [
                {"key": "1", "type": "artist", "title": "Music"}]}})
        elif path.startswith("/library/metadata/") and path.endswith("/thumb"):
            self._send((self.root / "cover.png").read_bytes(), "image/png")
        elif path.startswith("/library/metadata/"):
            track_id = path.split("/")[3]
            if track_id.isdigit() and int(track_id) < len(FORMATS):
                item = plex_track(int(track_id), FORMATS[int(track_id)])
            else:
                item = {
                    "ratingKey": track_id, "title": "broken",
                    "Media": [{"container": "mp3",
                               "Part": [{"key": "/library/parts/broken.mp3"}]}],
                }
            self._send_json({"MediaContainer": {"Metadata": [item]}})
        elif path.startswith("/library/parts/"):
            name = path.rsplit("/", 1)[-1]
            stem, _, ext = name.rpartition(".")
            if stem == "broken":
                self._send(b"broken", "audio/mpeg")
            elif stem.isdigit() and int(stem) < len(FORMATS):
                self._send((self.root / f"tone.{FORMATS[int(stem)]}").read_bytes(),
                           "application/octet-stream")
            else:
                self.send_error(404)
        else:
            self._send((OK + "</subsonic-response>").encode())

    def do_POST(self):  # noqa: N802 - stdlib name
        parsed = urlparse(self.path)
        self._drain_body()
        if parsed.path == "/Users/AuthenticateByName":
            if not self.headers.get("Authorization", "").startswith("MediaBrowser"):
                self._send_empty(401)
            else:
                self._send_json({"AccessToken": "jf-token",
                                 "User": {"Id": "user-1", "Name": "smoke"}})
        elif parsed.path in ("/Sessions/Playing", "/Sessions/Playing/Progress",
                             "/Sessions/Playing/Stopped"):
            self._record("jellyfin")
            self._send_empty()
        else:
            self._send_empty()

    def do_PUT(self):  # noqa: N802 - stdlib name
        self._drain_body()
        self._record("plex")
        self._send_empty(200)


BACKENDS = [
    ("navidrome",
     'username = "smoke"\npassword = "smoke"\n'),
    ("jellyfin",
     'backend = "jellyfin"\nusername = "smoke"\npassword = "smoke"\n'),
    ("plex",
     'backend = "plex"\ntoken = "plex-token"\n'),
]


def main():
    subprocess.run(["cargo", "build", "--release", "--locked"], cwd=ROOT, check=True)
    temp = tempfile.mkdtemp(prefix="navidrome-smoke-")
    try:
        tmp = Path(temp)
        generate_tracks(tmp)
        build_host(tmp)
        shutil.copy(ROOT / "target/release/libnavidrome.so", tmp)

        server = ThreadingHTTPServer(("127.0.0.1", 0), MockServer)
        MockServer.root = tmp
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            package = tmp / "mods" / "navidrome"
            package.mkdir(parents=True)
            for backend, auth in BACKENDS:
                print(f"smoke: {backend}")
                lines = []
                if backend != "navidrome":
                    lines.append(f'backend = "{backend}"')
                lines.append(f'server = "http://127.0.0.1:{server.server_address[1]}"')
                lines.append(auth.rstrip("\n"))
                lines.append('source = "playlist:42"')
                # The smoke test drives next/previous in server order.
                lines.append("shuffle = false")
                lines.append("poll_secs = 1")
                lines.append("scrobble = true")
                (package / "navidrome.toml").write_text("\n".join(lines) + "\n")
                (tmp / "playlist-state").write_text("empty")
                subprocess.run(["./host", "radio_smoke", "--nocapture"], cwd=tmp, check=True,
                               timeout=120)
        finally:
            server.shutdown()
    except Exception:
        print(f"smoke tmp kept at {temp}")
        raise
    shutil.rmtree(temp, ignore_errors=True)


if __name__ == "__main__":
    main()
