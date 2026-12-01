"""Render MyDock's app icon (assets/mydock.ico + preview PNGs).

Concept: the three things MyDock is about, in one tile —
  * an indigo → magenta wallpaper-like gradient (squircle tile),
  * the dynamic island (black pill with artwork + level bars) at the top,
  * a liquid-glass dock with app tiles at the bottom.
Small sizes (<= 32 px) get a simplified drawing so they stay legible.

Run:  python assets/make_icon.py
"""
import math
import os

from PIL import Image, ImageDraw, ImageFilter, ImageChops

HERE = os.path.dirname(os.path.abspath(__file__))
SS = 4  # supersampling factor


def lerp(a, b, t):
    return tuple(int(round(a[i] + (b[i] - a[i]) * t)) for i in range(len(a)))


def squircle_mask(size, inset, n=5.0):
    """Superellipse mask (anti-aliased by supersampling)."""
    big = size * SS
    m = Image.new("L", (big, big), 0)
    px = m.load()
    r = big / 2 - inset * SS
    c = big / 2
    for y in range(big):
        dy = abs((y + 0.5 - c) / r)
        if dy >= 1:
            continue
        # |x|^n + |y|^n <= 1  ->  |x| <= (1 - |y|^n)^(1/n)
        half = (1 - dy ** n) ** (1 / n) * r
        x0, x1 = int(c - half), int(c + half)
        for x in range(max(0, x0), min(big, x1 + 1)):
            px[x, y] = 255
    return m.resize((size, size), Image.LANCZOS)


def gradient(size):
    """Diagonal indigo -> violet -> magenta, with a soft highlight top-left."""
    img = Image.new("RGB", (size, size))
    px = img.load()
    a, b, c = (74, 58, 255), (150, 55, 245), (255, 64, 150)
    for y in range(size):
        for x in range(size):
            t = (x * 0.45 + y * 0.75) / (size * 1.2)
            col = lerp(a, b, t / 0.5) if t < 0.5 else lerp(b, c, (t - 0.5) / 0.5)
            px[x, y] = col
    glow = Image.new("L", (size, size), 0)
    ImageDraw.Draw(glow).ellipse((-size * 0.25, -size * 0.35, size * 0.75, size * 0.55), fill=120)
    glow = glow.filter(ImageFilter.GaussianBlur(size * 0.12))
    white = Image.new("RGB", (size, size), (255, 255, 255))
    img = Image.composite(white, img, glow.point(lambda v: int(v * 0.45)))
    # A soft "sun" glow low in the frame (wallpaper feel).
    sun = Image.new("L", (size, size), 0)
    ImageDraw.Draw(sun).ellipse((size * 0.18, size * 0.42, size * 0.82, size * 1.06), fill=255)
    sun = sun.filter(ImageFilter.GaussianBlur(size * 0.10))
    pink = Image.new("RGB", (size, size), (255, 150, 210))
    img = Image.composite(pink, img, sun.point(lambda v: int(v * 0.35)))
    return img


def rounded(draw, box, r, **kw):
    draw.rounded_rectangle(box, r, **kw)


def render(size, simple=False):
    S = size * SS
    k = S / 1024.0  # design units are 1024
    base = gradient(S).convert("RGBA")
    layer = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)

    # ---- dock (liquid glass): blurred background + white wash + rim
    if simple:
        dock = (int(150 * k), int(640 * k), int(874 * k), int(830 * k))
        dr = int(80 * k)
    else:
        dock = (int(140 * k), int(632 * k), int(884 * k), int(836 * k))
        dr = int(76 * k)
    blurred = base.filter(ImageFilter.GaussianBlur(28 * k)).point(lambda v: min(255, int(v * 1.12)))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle(dock, dr, fill=255)
    # shadow under the dock
    sh = Image.new("L", (S, S), 0)
    ImageDraw.Draw(sh).rounded_rectangle((dock[0], dock[1] + int(18 * k), dock[2], dock[3] + int(18 * k)), dr, fill=110)
    sh = sh.filter(ImageFilter.GaussianBlur(26 * k))
    base = Image.composite(Image.new("RGBA", (S, S), (40, 10, 70, 255)), base, sh)
    base = Image.composite(blurred, base, mask)
    wash = Image.new("RGBA", (S, S), (255, 255, 255, 0))
    ImageDraw.Draw(wash).rounded_rectangle(dock, dr, fill=(255, 255, 255, 52))
    base = Image.alpha_composite(base, wash)
    # top sheen
    sheen = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    sd = ImageDraw.Draw(sheen)
    h = dock[3] - dock[1]
    for i in range(int(h * 0.55)):
        a = int(70 * (1 - i / (h * 0.55)) ** 1.6)
        sd.line((dock[0], dock[1] + i, dock[2], dock[1] + i), fill=(255, 255, 255, a))
    sheen_mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(sheen_mask).rounded_rectangle(dock, dr, fill=255)
    base = Image.alpha_composite(base, Image.composite(sheen, Image.new("RGBA", (S, S), (0, 0, 0, 0)), sheen_mask))
    # rim
    d.rounded_rectangle(dock, dr, outline=(255, 255, 255, 150), width=max(2, int(6 * k)))

    # ---- app tiles on the dock
    if simple:
        for i, col in enumerate([(70, 220, 255), (255, 200, 70), (255, 255, 255)]):
            cx = int((330 + i * 182) * k)
            cy = int(735 * k)
            r = int(46 * k)
            d.ellipse((cx - r, cy - r, cx + r, cy + r), fill=col + (255,))
    else:
        tiles = [
            ((64, 200, 255), (30, 120, 255)),
            ((255, 214, 90), (255, 150, 40)),
            ((255, 255, 255), (220, 228, 255)),
            ((110, 245, 170), (30, 190, 120)),
        ]
        t = int(116 * k)
        gap = int(36 * k)
        total = 4 * t + 3 * gap
        x0 = (S - total) // 2
        y0 = int(668 * k)
        for i, (c1, c2) in enumerate(tiles):
            x = x0 + i * (t + gap)
            tile = Image.new("RGBA", (t, t), (0, 0, 0, 0))
            tp = tile.load()
            for yy in range(t):
                col = lerp(c1, c2, yy / t)
                for xx in range(t):
                    tp[xx, yy] = col + (255,)
            tm = Image.new("L", (t, t), 0)
            ImageDraw.Draw(tm).rounded_rectangle((0, 0, t - 1, t - 1), int(34 * k), fill=255)
            # tile shadow
            ts = Image.new("L", (S, S), 0)
            ImageDraw.Draw(ts).rounded_rectangle((x, y0 + int(8 * k), x + t, y0 + t + int(8 * k)), int(34 * k), fill=90)
            ts = ts.filter(ImageFilter.GaussianBlur(10 * k))
            base = Image.composite(Image.new("RGBA", (S, S), (30, 10, 60, 255)), base, ts)
            base.paste(tile, (x, y0), tm)
            # small glyph-ish highlight
            hl = Image.new("RGBA", (S, S), (0, 0, 0, 0))
            ImageDraw.Draw(hl).rounded_rectangle((x + int(10 * k), y0 + int(8 * k), x + t - int(10 * k), y0 + int(40 * k)), int(18 * k), fill=(255, 255, 255, 60))
            base = Image.alpha_composite(base, hl)
        # running indicator under the second tile
        cx = x0 + (t + gap) + t // 2
        d.rounded_rectangle((cx - int(22 * k), int(800 * k), cx + int(22 * k), int(812 * k)), int(6 * k), fill=(255, 255, 255, 235))

    # ---- dynamic island
    if simple:
        isl = (int(300 * k), int(176 * k), int(724 * k), int(300 * k))
    else:
        isl = (int(296 * k), int(170 * k), int(728 * k), int(282 * k))
    ir = (isl[3] - isl[1]) // 2
    ish = Image.new("L", (S, S), 0)
    ImageDraw.Draw(ish).rounded_rectangle((isl[0], isl[1] + int(14 * k), isl[2], isl[3] + int(14 * k)), ir, fill=120)
    ish = ish.filter(ImageFilter.GaussianBlur(22 * k))
    base = Image.composite(Image.new("RGBA", (S, S), (25, 5, 50, 255)), base, ish)
    d.rounded_rectangle(isl, ir, fill=(12, 10, 18, 255), outline=(255, 255, 255, 40), width=max(1, int(3 * k)))
    if not simple:
        # artwork square
        a = int(68 * k)
        ax, ay = isl[0] + int(24 * k), (isl[1] + isl[3]) // 2 - a // 2
        art = Image.new("RGBA", (a, a))
        ap = art.load()
        for yy in range(a):
            for xx in range(a):
                ap[xx, yy] = lerp((255, 120, 190), (110, 90, 255), (xx + yy) / (2 * a)) + (255,)
        am = Image.new("L", (a, a), 0)
        ImageDraw.Draw(am).rounded_rectangle((0, 0, a - 1, a - 1), int(18 * k), fill=255)
        layer.paste(art, (ax, ay), am)
        # level bars
        heights = [0.45, 0.85, 1.0, 0.7, 0.5]
        bw, bg = int(12 * k), int(9 * k)
        bx = isl[2] - int(30 * k) - 5 * bw - 4 * bg
        cy = (isl[1] + isl[3]) // 2
        for i, hh in enumerate(heights):
            hpx = int(54 * k * hh)
            x = bx + i * (bw + bg)
            d.rounded_rectangle((x, cy - hpx // 2, x + bw, cy + hpx // 2), bw // 2, fill=(255, 170, 220, 255))

    out = Image.alpha_composite(base, layer)
    # clip to the squircle (with a faint inner rim for depth)
    mask = squircle_mask(S // SS * SS, 26 * k, 5.0) if False else None
    out = out.resize((size, size), Image.LANCZOS)
    m = squircle_mask(size, max(0.5, size * 0.03))
    rim = Image.new("RGBA", (size, size), (255, 255, 255, 0))
    inner = squircle_mask(size, max(1.0, size * 0.03) + max(0.6, size / 256))
    edge = ImageChops.subtract(m, inner)
    rim.putalpha(edge.point(lambda v: int(v * 0.35)))
    out = Image.alpha_composite(out, rim)
    out.putalpha(ImageChops.multiply(out.getchannel("A"), m))
    return out


def main():
    sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
    images = {s: render(s, simple=s <= 32) for s in sizes}
    big = render(1024)
    big.save(os.path.join(HERE, "mydock_1024.png"))
    images[256].save(os.path.join(HERE, "mydock_256.png"))
    images[256].save(
        os.path.join(HERE, "mydock.ico"),
        format="ICO",
        sizes=[(s, s) for s in sizes],
        append_images=[images[s] for s in sizes if s != 256],
    )
    # preview sheet on light and dark backgrounds
    sheet = Image.new("RGBA", (1460, 640), (245, 245, 247, 255))
    dark = Image.new("RGBA", (1460, 320), (24, 24, 28, 255))
    sheet.paste(dark, (0, 320))
    x = 20
    for s in [256, 128, 64, 48, 32, 24, 16]:
        for row, top in ((0, 32), (1, 352)):
            sheet.alpha_composite(images[s], (x, top + (256 - s) // 2))
        x += s + 30
    sheet.save(os.path.join(HERE, "icon_preview.png"))
    print("ok")


if __name__ == "__main__":
    main()
