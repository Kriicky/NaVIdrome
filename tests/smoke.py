"""Load our release ELF in the SDK's mock host, against a mock Subsonic server.

The Python server (stdlib only) serves generated sine waves in every format
the decoder supports, a playlist controlled by a ``playlist-state`` file in
the working directory, cover art, and records scrobble calls.
"""

import os
import shutil
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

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


class MockSubsonic(BaseHTTPRequestHandler):
    root: Path

    def log_message(self, *_args):
        pass

    def _send(self, body: bytes, content_type: str = "application/xml"):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):  # noqa: N802 - stdlib name
        parsed = urlparse(self.path)
        query = parse_qs(parsed.query)
        state_file = self.root / "playlist-state"
        state = state_file.read_text().strip() if state_file.exists() else "empty"

        if parsed.path.endswith("/rest/ping.view"):
            self._send((OK + "</subsonic-response>").encode())
        elif parsed.path.endswith("/rest/getPlaylist.view"):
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
        elif parsed.path.endswith("/rest/stream.view"):
            track_id = query.get("id", [""])[0]
            if track_id == "broken":
                self._send(b"broken", "audio/mpeg")
            elif track_id.isdigit() and int(track_id) < len(FORMATS):
                self._send((self.root / f"tone.{FORMATS[int(track_id)]}").read_bytes(),
                           "application/octet-stream")
            else:
                self.send_error(404)
        elif parsed.path.endswith("/rest/getCoverArt.view"):
            self._send((self.root / "cover.png").read_bytes(), "image/png")
        elif parsed.path.endswith(("/rest/scrobble.view", "/rest/nowPlaying.view")):
            with open(self.root / "scrobbles.log", "a") as log:
                log.write(f"{parsed.path} {parsed.query}\n")
            self._send((OK + "</subsonic-response>").encode())
        elif parsed.path.endswith("/rest/getPlaylists.view"):
            self._send(
                (OK + '<playlists><playlist id="42" name="Smoke"/></playlists>'
                      "</subsonic-response>").encode()
            )
        else:
            self._send((OK + "</subsonic-response>").encode())


def main():
    subprocess.run(["cargo", "build", "--release", "--locked"], cwd=ROOT, check=True)
    temp = tempfile.mkdtemp(prefix="navidrome-smoke-")
    try:
        tmp = Path(temp)
        generate_tracks(tmp)
        build_host(tmp)
        shutil.copy(ROOT / "target/release/libnavidrome.so", tmp)

        server = ThreadingHTTPServer(("127.0.0.1", 0), MockSubsonic)
        MockSubsonic.root = tmp
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            package = tmp / "mods" / "navidrome"
            package.mkdir(parents=True)
            (package / "navidrome.toml").write_text(
                f'server = "http://127.0.0.1:{server.server_address[1]}"\n'
                'username = "smoke"\n'
                'password = "smoke"\n'
                'source = "playlist:42"\n'
                # The smoke test drives next/previous in server order.
                "shuffle = false\n"
                "poll_secs = 1\n"
                "scrobble = true\n"
            )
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
