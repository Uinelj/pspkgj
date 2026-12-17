#!/usr/bin/env python3
"""Build a pkgp offline icon pack from a NoPayStation PSP_GAMES.tsv.

Fetches PSN store cover art on a PC (where modern HTTPS/TLS is available),
downsamples each image to pkgp's 14x14 `.thumb` cache format, and writes
`icons/<TITLEID>.thumb`. Copy the resulting `icons/` directory to
`ms0:/PSP/GAME/pkgp/icons/` (or `ef0:` on a PSP Go).

Requires Pillow: pip install pillow

Usage:
    python3 tools/make_icon_pack.py PSP_GAMES.tsv -o icons
    python3 tools/make_icon_pack.py PSP_GAMES.tsv -o icons --limit 50
"""

import argparse
import csv
import os
import sys
import time
import urllib.request
from typing import Optional

try:
    from PIL import Image
except ImportError:
    print("This script needs Pillow: pip install pillow", file=sys.stderr)
    raise

THUMB_SIZE = 14
THUMB_BYTES = THUMB_SIZE * THUMB_SIZE * 4


def canonical_id(title_id: str) -> str:
    # Matches pkgp's icon path normalization (NPEZ-00044 -> NPEZ00044).
    out = []
    for ch in title_id[:32]:
        if ch.isascii() and ch.isalnum():
            out.append(ch.upper())
        elif ch == "-":
            continue
        else:
            out.append("_")
    return "".join(out) or "GAME"


def store_url(row: dict) -> Optional[str]:
    content = (row.get("Content ID") or "").strip()
    if not content:
        return None
    region_text = (row.get("Region") or "").strip().upper()
    name = row.get("Name") or ""
    prefix = content[:6].upper()
    if region_text in ("ASIA", "AS"):
        language, country = "zh", "HK"
        if "CHN" in name:
            country = "CN"
        elif prefix == "HP0507":
            language, country = "ko", "KR"
        elif prefix == "HP2005":
            language = "en"
    elif region_text in ("JP", "JPN", "JAPAN"):
        language, country = "ja", "JP"
    elif region_text in ("EU", "EUR", "EUROPE"):
        language, country = "en", "GB"
    else:
        language, country = "en", "US"
    return (
        "https://store.playstation.com/store/api/chihiro/00_09_000/"
        f"container/{country}/{language}/19/{content}/{int(time.time() * 1000)}/image?w=248"
    )


def make_thumb(image: Image.Image) -> bytes:
    rgba = image.convert("RGBA")
    width, height = rgba.size
    src = rgba.load()
    pixels = bytearray(THUMB_BYTES)
    for dy in range(THUMB_SIZE):
        y0 = dy * height // THUMB_SIZE
        y1 = max(y0 + 1, ((dy + 1) * height + THUMB_SIZE - 1) // THUMB_SIZE)
        y1 = min(y1, height)
        for dx in range(THUMB_SIZE):
            x0 = dx * width // THUMB_SIZE
            x1 = max(x0 + 1, ((dx + 1) * width + THUMB_SIZE - 1) // THUMB_SIZE)
            x1 = min(x1, width)
            r = g = b = a = count = 0
            for sy in range(y0, y1):
                for sx in range(x0, x1):
                    pr, pg, pb, pa = src[sx, sy]
                    r += pr * pa
                    g += pg * pa
                    b += pb * pa
                    a += pa
                    count += 1
            off = (dy * THUMB_SIZE + dx) * 4
            if a:
                pixels[off] = r // a
                pixels[off + 1] = g // a
                pixels[off + 2] = b // a
            if count:
                pixels[off + 3] = a // count
    # pkgp .thumb header: magic PKGT, width, height, version, reserved.
    return b"PKGT" + bytes((THUMB_SIZE, THUMB_SIZE, 1, 0)) + bytes(pixels)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tsv", help="NoPayStation PSP_GAMES.tsv")
    parser.add_argument("-o", "--output", default="icons", help="output directory")
    parser.add_argument("--limit", type=int, default=0, help="only process first N rows")
    parser.add_argument("--timeout", type=float, default=20.0)
    parser.add_argument("--delay", type=float, default=0.1, help="delay between requests")
    args = parser.parse_args()

    os.makedirs(args.output, exist_ok=True)
    with open(args.tsv, "r", encoding="utf-8-sig", newline="") as fh:
        rows = list(csv.DictReader(fh, delimiter="\t"))

    written = skipped = failed = 0
    for row in rows:
        if args.limit and written + failed >= args.limit:
            break
        title_id = (row.get("Title ID") or "").strip()
        url = store_url(row)
        if not title_id or not url:
            skipped += 1
            continue
        cid = canonical_id(title_id)
        target = os.path.join(args.output, cid + ".thumb")
        if os.path.exists(target):
            skipped += 1
            continue
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0 pkgp-icon-pack/1.0"})
            with urllib.request.urlopen(req, timeout=args.timeout) as resp:
                data = resp.read(2 * 1024 * 1024)
                if "image" not in (resp.headers.get("Content-Type") or "").lower():
                    raise ValueError("response is not an image")
            from io import BytesIO
            with Image.open(BytesIO(data)) as image:
                image.load()
                thumb = make_thumb(image)
            tmp = target + ".tmp"
            with open(tmp, "wb") as out:
                out.write(thumb)
            os.replace(tmp, target)
            written += 1
            print(f"ok {title_id} ({len(data)} bytes image)")
            if args.delay:
                time.sleep(args.delay)
        except Exception as exc:
            failed += 1
            print(f"skip {title_id}: {exc}", file=sys.stderr)
    print(f"done: {written} written, {skipped} skipped, {failed} failed -> {args.output}")
    return 0 if written or not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
