"""Build the installer with only the named package files and dependency notices."""

import json
import os
import subprocess
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
NAME = "navidrome"
ARCHIVE = ROOT.parent / "navidrome-linux-x86_64.zip"


def add_notices(bundle, packages):
    licenses = f"{NAME}/licenses"
    notices = []
    seen = set()
    for package in packages:
        dep = package["name"]
        if dep == NAME:
            continue
        version = package["version"]
        notices.append(f"{dep} {version}  {package['license']}")
        folder = Path(package["manifest_path"]).parent
        directory = dep if dep not in seen else f"{dep}-{version}"
        seen.add(dep)
        for path in sorted(folder.iterdir()):
            if path.name.startswith(("LICENSE", "COPYRIGHT", "NOTICE")) and path.is_file():
                bundle.write(path, f"{licenses}/{directory}/{path.name}")

    bundle.write(ROOT.parent / "PengVIn/LICENSE", f"{licenses}/pengvin-mod/GPL-3.0.txt")
    bundle.write(ROOT / "licenses/MPL-2.0.txt", f"{licenses}/symphonia/MPL-2.0.txt")
    bundle.writestr(f"{licenses}/dependencies.txt", "\n".join(notices) + "\n")


def build(archive):
    # Remap build-machine paths so release binaries don't embed the
    # absolute cargo registry locations in panic messages.
    env = {**os.environ, "RUSTFLAGS": (
        f"--remap-path-prefix={Path.home()}=/build "
        f"--remap-path-prefix={Path.home()}/.cargo=/cargo"
    )}
    subprocess.run(["cargo", "build", "--release", "--locked"], cwd=ROOT, check=True, env=env)
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1"], cwd=ROOT
    )
    meta = json.loads(metadata)
    target = Path(meta["target_directory"]) / "release"
    library = target / "libnavidrome.so"
    bridge = target / "navidrome-bridge"

    # Replace the previous installer only after the new ZIP closes successfully.
    staged = archive.with_suffix(".zip.tmp")
    with zipfile.ZipFile(
        staged, "w", compression=zipfile.ZIP_DEFLATED, strict_timestamps=False
    ) as bundle:
        for path in [ROOT / "mod.toml", ROOT / "README.md", ROOT / "navidrome.example.toml", library, bridge]:
            bundle.write(path, f"{NAME}/{path.name}")
        # The playlist helper ships in the archive too, so the README's
        # `python3 tools/list_playlists.py` works from an extracted release.
        bundle.write(ROOT / "tools" / "list_playlists.py", f"{NAME}/tools/list_playlists.py")
        add_notices(bundle, meta["packages"])
    staged.replace(archive)


if __name__ == "__main__":
    build(ARCHIVE)
    print(ARCHIVE)
