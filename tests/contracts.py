"""Use PengVIn's station example for a temporary mocked title, never for distribution."""

import re
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2] / "PengVIn/mods/spotify-radio/src"

SITES = (
    0x4B40, 0x4D9DAB0, 0x4F97130, 0x1984410, 0x242ECB0,
    0x4C08390, 0x5335960, 0x19843C9, 0x12AC20, 0x530D3F2,
    0x530D61D, 0x530D5E0, 0x4FFE10,
    # Radio/master volume slider sites, from the ytmusic-radio signatures.
    0x53A58C0, 0x615B9E0, 0x57F9A25,
)

# The volume-slider sites are not in the spotify-radio example; keep their
# byte strings here so the mock title carries them too.
EXTRA = {
    0x53A58C0: bytes([
        0x89, 0xc8, 0x48, 0x8d, 0x15, 0xcb, 0x05, 0xb7, 0x04, 0x8b, 0x04, 0x82,
        0xc4, 0xe1, 0xfa, 0x2a, 0xc0, 0xc5, 0xfa, 0x59, 0x05, 0x07, 0x61, 0xdb,
        0x00, 0x8b, 0x05, 0xcd, 0x05, 0xb7, 0x04, 0xc4, 0xe1, 0xf2, 0x2a, 0xc8,
        0xc5, 0xfa, 0x59, 0xc1, 0xc3,
    ]),
    0x615B9E0: bytes([0x0b, 0xd7, 0x23, 0x3c]),
    0x57F9A25: bytes([
        0x8b, 0x42, 0x34, 0x48, 0x89, 0xd6, 0x89, 0x05, 0x63, 0xc4, 0x71, 0x04,
        0xc4, 0xe3, 0x79, 0x04, 0x42, 0x38, 0x27, 0xc5, 0xf8, 0x11, 0x05, 0x58,
        0xc4, 0x71, 0x04, 0x8b, 0x42, 0x30, 0x89, 0x05, 0x63, 0xc4, 0x71, 0x04,
    ]),
}


def parse(values):
    return bytes(int(v.strip(), 0) for v in values.split(",") if v.strip())


def section(filename, start, end):
    code = (SOURCE / filename).read_text()
    return code.split(start, 1)[1].split(end, 1)[0]


def signatures():
    entries = {}
    for code in [
        section("title.rs", "pub const SIGNATURES", "impl Title"),
        section("metadata.rs", "pub fn validate", "pub fn stage"),
    ]:
        for address, values in re.findall(r"\(\s*(0x[\da-f]+),\s*&\[([^\]]+)\]", code):
            entries.setdefault(int(address, 0), parse(values))
    entries[0x4FFE10] = parse(section("station_label.rs", "SIGNATURE: &[u8] = &[", "]"))
    entries.update(EXTRA)
    for address in SITES:
        yield address, entries[address]


def checksum(data):
    value = 0xcbf29ce484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    return value


if __name__ == "__main__":
    for address, data in signatures():
        print(f"    ({address:#x}, {len(data)}, {checksum(data):#018x}),")
