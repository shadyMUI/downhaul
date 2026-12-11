"""Build the desktop icons of Downhaul from one square source image.

Usage: python scripts/make_icons.py <source-image>

Writes src-tauri/icons/{32x32,128x128,128x128@2x,icon}.png and icon.ico.
"""

import sys
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ICONS = ROOT / "src-tauri" / "icons"


def square(image: Image.Image) -> Image.Image:
    # Tauri needs RGBA PNGs, also on Android.
    image = image.convert("RGBA")
    width, height = image.size
    side = min(width, height)
    left = (width - side) // 2
    top = (height - side) // 2
    return image.crop((left, top, left + side, top + side))


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    source = Image.open(sys.argv[1])
    image = square(source)
    ICONS.mkdir(parents=True, exist_ok=True)

    for size, name in [
        (32, "32x32.png"),
        (128, "128x128.png"),
        (256, "128x128@2x.png"),
        (512, "icon.png"),
    ]:
        image.resize((size, size), Image.LANCZOS).save(ICONS / name)

    image.save(
        ICONS / "icon.ico",
        sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )
    print(f"icons written to {ICONS}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
