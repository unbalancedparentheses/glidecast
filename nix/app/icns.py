# An .icns from PNGs: icns.py OUT DIR, DIR holding icon_<pixels>.png for 16 … 1024.
# The format is a header and (type, length, PNG) entries; every type below takes a PNG.
import os
import struct
import sys

out, d = sys.argv[1], sys.argv[2]
types = [
    ("icp4", 16), ("icp5", 32), ("icp6", 64), ("ic07", 128), ("ic08", 256),
    ("ic09", 512), ("ic10", 1024), ("ic11", 32), ("ic12", 64), ("ic13", 256),
    ("ic14", 512),
]
body = b""
for t, px in types:
    png = open(os.path.join(d, f"icon_{px}.png"), "rb").read()
    body += t.encode() + struct.pack(">I", 8 + len(png)) + png
open(out, "wb").write(b"icns" + struct.pack(">I", 8 + len(body)) + body)
