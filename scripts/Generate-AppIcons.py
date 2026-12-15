"""Generates the Bluetooth Hi-Fi master logo PNG and multi-resolution Windows .ico
(16, 20, 24, 32, 48, 256 px) from <workspace>/assets/bluetooth_hifi_logo.png
(or an optional raw source artwork path), with a procedural fallback renderer if no
source PNG exists yet.
"""
import io
import math
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageEnhance, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
ASSETS_DIR = ROOT / "assets"
LOGO_PNG = ASSETS_DIR / "bluetooth_hifi_logo.png"
ASSETS_ICO = ASSETS_DIR / "bluetooth_hifi.ico"
CORE_ICO = ROOT / "repo" / "app" / "resources" / "app.ico"

SIZES = [16, 20, 24, 32, 48, 256]


def crop_nano_banana_squircle(src_path: Path, out_size: int = 512) -> Image.Image:
    """Extracts the glowing dark rounded-square glass tile from the 1024x1024
    Nano Banana logo with smooth supersampled transparent corners."""
    raw = Image.open(src_path).convert("RGBA")
    w, h = raw.size
    # If already RGBA with transparent corners, normalize to square directly
    alpha_extrema = raw.getchannel("A").getextrema()
    if alpha_extrema[0] < 240:
        return raw.resize((out_size, out_size), Image.LANCZOS)

    # Detect outer glass rim along center axes (fallback to measured 122..890 bounds)
    px = raw.load()
    mid_y, mid_x = h // 2, w // 2
    left = next((x for x in range(w // 2) if sum(px[x, mid_y][:3]) > 210), int(w * 0.119))
    right = next((x for x in range(w - 1, w // 2, -1) if sum(px[x, mid_y][:3]) > 210), int(w * 0.869))
    top = next((y for y in range(h // 2) if sum(px[mid_x, y][:3]) > 210), int(h * 0.128))
    bot = next((y for y in range(h - 1, h // 2, -1) if sum(px[mid_x, y][:3]) > 210), int(h * 0.868))

    # Centered square bounding the glass tile cleanly
    cx = (left + right) / 2.0
    cy = (top + bot) / 2.0
    side = max(right - left, bot - top) + 4
    half = side / 2.0
    box = (
        max(0, int(round(cx - half))),
        max(0, int(round(cy - half))),
        min(w, int(round(cx + half))),
        min(h, int(round(cy + half))),
    )
    cropped = raw.crop(box).resize((out_size, out_size), Image.LANCZOS)

    # Smooth 4x supersampled rounded-square alpha mask matching the glass squircle rim
    ss = 4
    n = out_size * ss
    pad = int(round(n * 0.015))
    radius = int(round((n - 2 * pad) * 0.195))
    mask_hi = Image.new("L", (n, n), 0)
    ImageDraw.Draw(mask_hi).rounded_rectangle(
        [pad, pad, n - 1 - pad, n - 1 - pad], radius=radius, fill=255
    )
    mask = mask_hi.resize((out_size, out_size), Image.LANCZOS)

    out = Image.new("RGBA", (out_size, out_size), (0, 0, 0, 0))
    out.paste(cropped, (0, 0), mask)
    return out


def procedural_fallback_logo(out_size: int = 512) -> Image.Image:
    """Fallback dark rounded-square glowing wave emblem if logo PNG is missing."""
    n = out_size
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    pad = int(n * 0.03)
    rad = int(n * 0.20)
    d.rounded_rectangle([pad, pad, n - pad, n - pad], radius=rad, fill=(22, 29, 41, 255), outline=(120, 134, 152, 230), width=max(2, n // 128))
    # Glowing amber -> cyan -> violet infinity wave ribbon
    pts = []
    for i in range(180):
        t = (i / 179.0) * 2.0 * math.pi
        denom = 1.0 + math.sin(t) ** 2
        x = n * (0.5 + 0.30 * math.cos(t) / denom)
        y = n * (0.43 + 0.26 * math.sin(t) * math.cos(t) / denom)
        pts.append((x, y))
    for i in range(len(pts) - 1):
        frac = i / float(len(pts))
        if frac < 0.5:
            u = frac * 2.0
            col = (int(245 + (60 - 245) * u), int(185 + (210 - 185) * u), int(75 + (255 - 75) * u), 255)
        else:
            u = (frac - 0.5) * 2.0
            col = (int(60 + (165 - 60) * u), int(210 + (115 - 210) * u), int(255 + (245 - 255) * u), 255)
        d.line([pts[i], pts[i + 1]], fill=col, width=max(6, n // 24))
    return img


def render_size(master: Image.Image, size: int) -> Image.Image:
    """Produces a crisp RGBA icon at `size` x `size` tuned for Windows DPI."""
    if size <= 24:
        # Gently brighten & sharpen small tray sizes so the glowing wave + LDAC stays vivid
        boosted = ImageEnhance.Color(master).enhance(1.18)
        boosted = ImageEnhance.Contrast(boosted).enhance(1.12)
        small = boosted.resize((size, size), Image.LANCZOS)
        return small.filter(ImageFilter.UnsharpMask(radius=0.7, percent=85, threshold=2))
    img = master.resize((size, size), Image.LANCZOS)
    if size < 256:
        img = img.filter(ImageFilter.UnsharpMask(radius=0.8, percent=55, threshold=2))
    return img


def png_bytes(im: Image.Image) -> bytes:
    buf = io.BytesIO()
    im.save(buf, "PNG", optimize=True)
    return buf.getvalue()


def write_ico(path: Path, images: dict[int, Image.Image]) -> None:
    blobs = [(s, png_bytes(images[s])) for s in SIZES]
    out = bytearray(struct.pack("<HHH", 0, 1, len(blobs)))
    off = 6 + 16 * len(blobs)
    for s, blob in blobs:
        dim = 0 if s >= 256 else s
        out += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(blob), off)
        off += len(blob)
    for _, blob in blobs:
        out += blob
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(bytes(out))


def main() -> None:
    ASSETS_DIR.mkdir(parents=True, exist_ok=True)
    raw_arg = Path(sys.argv[1]) if len(sys.argv) > 1 else None
    if raw_arg and raw_arg.is_file():
        master = crop_nano_banana_squircle(raw_arg, 512)
        master.save(LOGO_PNG, "PNG", optimize=True)
        print(f"[OK] Saved processed 512x512 logo PNG to {LOGO_PNG}")
    elif LOGO_PNG.is_file():
        master = crop_nano_banana_squircle(LOGO_PNG, 512)
        master.save(LOGO_PNG, "PNG", optimize=True)
        print(f"[OK] Loaded logo PNG from {LOGO_PNG}")
    else:
        master = procedural_fallback_logo(512)
        master.save(LOGO_PNG, "PNG", optimize=True)
        print(f"[OK] Generated fallback logo PNG at {LOGO_PNG}")

    images = {s: render_size(master, s) for s in SIZES}
    write_ico(ASSETS_ICO, images)
    write_ico(CORE_ICO, images)
    print(f"[OK] Wrote multi-resolution ICO ({SIZES}) to {ASSETS_ICO} and {CORE_ICO}")


if __name__ == "__main__":
    main()
