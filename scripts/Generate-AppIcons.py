"""Generates the geometric BlueCaster Hi-Fi master logo PNG and multi-resolution
Windows .ico files with zero text or trademarked emblems.

Writes strictly inside the repository root (parent of `scripts/`):
  - assets/bluetooth_hifi_logo.png (256x256)
  - assets/bluetooth_hifi.ico      (16, 20, 24, 32, 48, 64, 128, 256 px)
  - app/resources/app.ico          (embedded EXE & tray resource 101)
"""

from __future__ import annotations

import math
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

REPO_ROOT = Path(__file__).resolve().parent.parent
OUT_LOGO = REPO_ROOT / "assets" / "bluetooth_hifi_logo.png"
OUT_ICO = REPO_ROOT / "assets" / "bluetooth_hifi.ico"
OUT_APP_ICO = REPO_ROOT / "app" / "resources" / "app.ico"

ICO_SIZES = [(16, 16), (20, 20), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * max(0.0, min(1.0, t))


def lerp_rgb(c1: tuple[int, int, int], c2: tuple[int, int, int], t: float) -> tuple[int, int, int]:
    return (
        int(round(lerp(c1[0], c2[0], t))),
        int(round(lerp(c1[1], c2[1], t))),
        int(round(lerp(c1[2], c2[2], t))),
    )


def rounded_rect_mask(size: int, pad: int, radius: int) -> Image.Image:
    mask = Image.new("L", (size, size), 0)
    d = ImageDraw.Draw(mask)
    d.rounded_rectangle([pad, pad, size - pad - 1, size - pad - 1], radius=radius, fill=255)
    return mask


def draw_thick_arc(
    draw: ImageDraw.ImageDraw,
    cx: float,
    cy: float,
    radius: float,
    width: float,
    start_deg: float,
    end_deg: float,
    color: tuple[int, int, int, int],
) -> None:
    bbox = [cx - radius, cy - radius, cx + radius, cy + radius]
    draw.arc(bbox, start=start_deg, end=end_deg, fill=color, width=int(round(width)))
    # Smooth round end-caps for clean downsampling at 16px-32px
    r_mid = radius - width * 0.5
    cap_r = width * 0.5
    for deg in (start_deg, end_deg):
        rad = math.radians(deg)
        px = cx + r_mid * math.cos(rad)
        py = cy + r_mid * math.sin(rad)
        draw.ellipse([px - cap_r, py - cap_r, px + cap_r, py + cap_r], fill=color)


def render_master(master_px: int = 1024) -> Image.Image:
    # Dark cool slate rounded-square tile (#1A2332 -> #101620)
    tile = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    bg_grad = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    px = bg_grad.load()
    top_left = (28, 39, 56)
    bot_right = (16, 22, 32)
    denom = float(max(1, 2 * (master_px - 1)))
    for y in range(master_px):
        for x in range(master_px):
            t = (x + y) / denom
            r, g, b = lerp_rgb(top_left, bot_right, t)
            px[x, y] = (r, g, b, 255)

    pad = 56
    radius = 224
    mask = rounded_rect_mask(master_px, pad, radius)
    tile.paste(bg_grad, (0, 0), mask)

    # Subtle cyan/blue ambient backdrop glow inside tile
    glow = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow)
    cx = cy = master_px * 0.5
    gd.ellipse([cx - 320, cy - 300, cx + 320, cy + 300], fill=(0, 120, 215, 70))
    gd.ellipse([cx - 190, cy - 190, cx + 190, cy + 190], fill=(56, 189, 248, 85))
    glow = glow.filter(ImageFilter.GaussianBlur(radius=72))
    glow_clipped = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    glow_clipped.paste(glow, (0, 0), mask)
    tile = Image.alpha_composite(tile, glow_clipped)

    # Crisp 1px/12px inner specular border around rounded tile
    border_layer = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    bd = ImageDraw.Draw(border_layer)
    bd.rounded_rectangle(
        [pad + 6, pad + 6, master_px - pad - 7, master_px - pad - 7],
        radius=radius - 6,
        outline=(125, 211, 252, 48),
        width=12,
    )
    tile = Image.alpha_composite(tile, border_layer)

    # Acoustic wave emblem glow halo
    wave_glow = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    wgd = ImageDraw.Draw(wave_glow)
    core_r = 76
    wgd.ellipse([cx - core_r, cy - core_r, cx + core_r, cy + core_r], fill=(56, 189, 248, 170))
    for rad, span in ((198, 42), (318, 48)):
        draw_thick_arc(wgd, cx, cy, rad, 54, -span, span, (56, 189, 248, 150))
        draw_thick_arc(wgd, cx, cy, rad, 54, 180 - span, 180 + span, (0, 120, 215, 150))
    wave_glow = wave_glow.filter(ImageFilter.GaussianBlur(radius=22))
    tile = Image.alpha_composite(tile, wave_glow)

    # Sharp foreground geometric acoustic wave mark (zero text, zero runes)
    fg = Image.new("RGBA", (master_px, master_px), (0, 0, 0, 0))
    fgd = ImageDraw.Draw(fg)
    # Central bright sky-blue capsule dot
    dot_r = 68
    fgd.ellipse([cx - dot_r, cy - dot_r, cx + dot_r, cy + dot_r], fill=(224, 242, 254, 255))
    inner_r = 48
    fgd.ellipse([cx - inner_r, cy - inner_r, cx + inner_r, cy + inner_r], fill=(56, 189, 248, 255))

    # Inner symmetric acoustic arcs (#38BDF8 sky blue)
    draw_thick_arc(fgd, cx, cy, 198, 50, -40, 40, (56, 189, 248, 255))
    draw_thick_arc(fgd, cx, cy, 198, 50, 140, 220, (56, 189, 248, 255))

    # Outer symmetric acoustic arcs (#0078D7 Fluent blue)
    draw_thick_arc(fgd, cx, cy, 318, 48, -46, 46, (29, 155, 240, 255))
    draw_thick_arc(fgd, cx, cy, 318, 48, 134, 226, (29, 155, 240, 255))

    tile = Image.alpha_composite(tile, fg)
    return tile.resize((256, 256), Image.Resampling.LANCZOS)


def main() -> None:
    OUT_LOGO.parent.mkdir(parents=True, exist_ok=True)
    OUT_APP_ICO.parent.mkdir(parents=True, exist_ok=True)

    logo = render_master(1024)
    logo.save(OUT_LOGO, format="PNG")
    # Save multi-resolution ICO with high-quality LANCZOS downscales from the 256px logo
    frames = [logo.resize(sz, Image.Resampling.LANCZOS) for sz in ICO_SIZES]
    frames[-1].save(OUT_ICO, format="ICO", append_images=frames[:-1])
    frames[-1].save(OUT_APP_ICO, format="ICO", append_images=frames[:-1])

    print(f"Generated {OUT_LOGO} ({OUT_LOGO.stat().st_size} bytes)")
    print(f"Generated {OUT_ICO} ({OUT_ICO.stat().st_size} bytes)")
    print(f"Generated {OUT_APP_ICO} ({OUT_APP_ICO.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
