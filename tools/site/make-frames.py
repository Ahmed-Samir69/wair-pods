"""Cut the app's 3D device animations into still frames for the product page.

The page (docs/index.html) turns each device with the scrollbar, so it needs every frame as its own
image: an animated WebP can't be scrubbed. This keeps every 2nd frame of the 180 (a 4-degree step)
as a small WebP in docs/frames/<device>/NN.webp.

    python tools/site/make-frames.py

Needs Pillow. Run it again when the animations in crates/wair-app/assets change.
"""
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parents[2]
ASSETS = ROOT / "crates" / "wair-app" / "assets"
OUT = ROOT / "docs" / "frames"
DEVICES = {"pro3": "airpods-pro-3.webp", "anc4": "airpods-4-anc.webp", "max": "airpods-max.webp"}
STEP = 2

for name, file in DEVICES.items():
    anim = Image.open(ASSETS / file)
    dest = OUT / name
    dest.mkdir(parents=True, exist_ok=True)
    for old in dest.glob("*.webp"):
        old.unlink()
    count = 0
    for i in range(0, anim.n_frames, STEP):
        anim.seek(i)
        anim.convert("RGBA").save(dest / f"{count:02d}.webp", "WEBP", quality=82, method=6)
        count += 1
    total = sum(f.stat().st_size for f in dest.glob("*.webp"))
    print(f"{name}: {count} frames, {total // 1024} KB")
