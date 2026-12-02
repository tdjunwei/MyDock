"""Render MyDock's app icon (assets/mydock.ico + preview PNGs).

Concept: the default wallpaper in one tile —
  * a night-blue squircle with a faint starfield,
  * the glowing crystal spire of the bridge in the middle,
  * a glowing dock below it, cyan through violet to pink, with three glass orbs on it.
Small sizes (<= 32 px) get a simplified drawing so they stay legible.

Run:  python assets/make_icon.py
"""
import os
import random

import numpy as np
from PIL import Image, ImageChops, ImageDraw, ImageFilter

HERE = os.path.dirname(os.path.abspath(__file__))
SS = 4  # supersampling factor


def squircle_mask(size, inset, n=5.0):
    """Superellipse mask (anti-aliased by supersampling)."""
    big = size * SS
    r = big / 2 - inset * SS
    c = big / 2
    ys, xs = np.mgrid[0:big, 0:big]
    dx = np.abs((xs + 0.5 - c) / r)
    dy = np.abs((ys + 0.5 - c) / r)
    inside = (dx ** n + dy ** n) <= 1.0
    m = Image.fromarray((inside * 255).astype(np.uint8), "L")
    return m.resize((size, size), Image.LANCZOS)


def stops(t, cols):
    """Colour at t (0..1, array) along evenly spaced colour stops."""
    cols = np.array(cols, dtype=np.float32)
    n = len(cols) - 1
    t = np.clip(t, 0.0, 1.0) * n
    i = np.minimum(t.astype(int), n - 1)
    f = (t - i)[..., None]
    return cols[i] * (1 - f) + cols[i + 1] * f


def glow(S, box, blur, color, strength):
    """A soft coloured light: (RGBA layer)."""
    m = Image.new("L", (S, S), 0)
    ImageDraw.Draw(m).ellipse(box, fill=255)
    m = m.filter(ImageFilter.GaussianBlur(blur))
    layer = Image.new("RGBA", (S, S), color + (0,))
    layer.putalpha(m.point(lambda v: int(v * strength)))
    return layer


def background(S, k, simple):
    """Night sky: deep blue at the top, a little lighter toward the bottom, stars."""
    ys, xs = np.mgrid[0:S, 0:S].astype(np.float32)
    t = (ys * 0.85 + xs * 0.15) / S
    rgb = stops(t, [(8, 14, 46), (16, 30, 92), (34, 46, 128)])
    img = Image.fromarray(rgb.astype(np.uint8), "RGB").convert("RGBA")
    # crystal-blue light behind the spire, iridescent light low on the right
    img = Image.alpha_composite(img, glow(S, (S * 0.18, S * 0.02, S * 0.82, S * 0.72), 90 * k, (90, 170, 255), 0.55))
    img = Image.alpha_composite(img, glow(S, (S * 0.48, S * 0.52, S * 1.15, S * 1.1), 110 * k, (236, 120, 220), 0.38))
    img = Image.alpha_composite(img, glow(S, (S * -0.2, S * 0.55, S * 0.5, S * 1.1), 110 * k, (60, 220, 230), 0.30))
    if not simple:
        rnd = random.Random(7)
        d = ImageDraw.Draw(img)
        for _ in range(70):
            x, y = rnd.uniform(0.06, 0.94) * S, rnd.uniform(0.05, 0.6) * S
            r = rnd.uniform(1.2, 3.4) * k
            a = rnd.randint(90, 220)
            d.ellipse((x - r, y - r, x + r, y + r), fill=(255, 255, 255, a))
    return img


def spire(S, k, simple):
    """The bridge's crystal: a tall faceted diamond, lit from the left, with a halo."""
    layer = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    cx = S / 2
    top, mid, bot = (130, 360, 600) if not simple else (110, 350, 600)
    half = 118 if not simple else 150
    T, L, R, B = (cx, top * k), (cx - half * k, mid * k), (cx + half * k, mid * k), (cx, bot * k)
    M = (cx, mid * k)
    # halo
    layer = Image.alpha_composite(layer, glow(S, (cx - 260 * k, top * k - 40 * k, cx + 260 * k, bot * k + 60 * k), 70 * k, (150, 215, 255), 0.75))
    d = ImageDraw.Draw(layer)
    # four facets: bright upper left, cool upper right, deep lower faces
    d.polygon([T, L, M], fill=(238, 250, 255, 255))
    d.polygon([T, M, R], fill=(150, 205, 255, 255))
    d.polygon([L, B, M], fill=(110, 170, 250, 255))
    d.polygon([M, B, R], fill=(70, 115, 230, 255))
    if not simple:
        # thin bright edges
        w = max(2, int(5 * k))
        d.line([T, L, B, R, T], fill=(255, 255, 255, 200), width=w, joint="curve")
        d.line([T, M, B], fill=(255, 255, 255, 120), width=max(1, int(3 * k)))
        d.line([L, M, R], fill=(255, 255, 255, 90), width=max(1, int(3 * k)))
        # a glint at the tip
        g = 26 * k
        d.polygon([(cx, T[1] - g), (cx + g * 0.18, T[1]), (cx, T[1] + g), (cx - g * 0.18, T[1])], fill=(255, 255, 255, 230))
        d.polygon([(cx - g, T[1]), (cx, T[1] - g * 0.18), (cx + g, T[1]), (cx, T[1] + g * 0.18)], fill=(255, 255, 255, 230))
    return layer


def dock(S, k, simple):
    """A glowing dock, cyan -> violet -> pink, with glass orbs on it."""
    layer = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    x0, x1 = (150 * k, 874 * k) if not simple else (120 * k, 904 * k)
    y0, y1 = (742 * k, 806 * k) if not simple else (700 * k, 800 * k)
    ramp = [(70, 235, 230), (120, 150, 255), (190, 120, 255), (255, 110, 190)]
    # colour ramp along the bar
    xs = np.linspace(0, 1, S, dtype=np.float32)
    row = stops(xs, ramp)
    bar = np.repeat(row[None, :, :], S, axis=0)
    bar_img = Image.fromarray(bar.astype(np.uint8), "RGB").convert("RGBA")
    # glow under and around the bar
    gm = Image.new("L", (S, S), 0)
    ImageDraw.Draw(gm).rounded_rectangle((x0, y0 - 6 * k, x1, y1 + 26 * k), (y1 - y0) / 2, fill=255)
    gm = gm.filter(ImageFilter.GaussianBlur(34 * k))
    g = bar_img.copy()
    g.putalpha(gm.point(lambda v: int(v * 0.85)))
    layer = Image.alpha_composite(layer, g)
    # the bar itself, with a white sheen on its top half
    bm = Image.new("L", (S, S), 0)
    ImageDraw.Draw(bm).rounded_rectangle((x0, y0, x1, y1), (y1 - y0) / 2, fill=255)
    b = bar_img.copy()
    b.putalpha(bm)
    layer = Image.alpha_composite(layer, b)
    sheen = Image.new("RGBA", (S, S), (255, 255, 255, 0))
    sm = Image.new("L", (S, S), 0)
    ImageDraw.Draw(sm).rounded_rectangle((x0 + 10 * k, y0 + 6 * k, x1 - 10 * k, (y0 + y1) / 2), (y1 - y0) / 4, fill=110)
    sheen.putalpha(sm)
    layer = Image.alpha_composite(layer, sheen)
    if simple:
        return layer
    # glass orbs sitting on the dock
    r = 54 * k
    for cx, tint in ((330, (90, 235, 235)), (512, (225, 235, 255)), (694, (255, 140, 205))):
        cx *= k
        cy = y0 - r + 6 * k
        # contact shadow
        layer = Image.alpha_composite(layer, glow(S, (cx - r, y0 - 10 * k, cx + r, y0 + 18 * k), 10 * k, (10, 10, 40), 0.55))
        orb = Image.new("RGBA", (S, S), (0, 0, 0, 0))
        od = ImageDraw.Draw(orb)
        od.ellipse((cx - r, cy - r, cx + r, cy + r), fill=tint + (150,))
        # inner shade toward the bottom right, highlight up left, a bright rim
        shade = glow(S, (cx - r * 0.2, cy - r * 0.1, cx + r * 1.2, cy + r * 1.3), 18 * k, (30, 40, 120), 0.45)
        om = Image.new("L", (S, S), 0)
        ImageDraw.Draw(om).ellipse((cx - r, cy - r, cx + r, cy + r), fill=255)
        shade.putalpha(ImageChops.multiply(shade.getchannel("A"), om))
        orb = Image.alpha_composite(orb, shade)
        od = ImageDraw.Draw(orb)
        od.ellipse((cx - r * 0.62, cy - r * 0.72, cx - r * 0.05, cy - r * 0.22), fill=(255, 255, 255, 170))
        od.ellipse((cx - r, cy - r, cx + r, cy + r), outline=(255, 255, 255, 200), width=max(2, int(4 * k)))
        layer = Image.alpha_composite(layer, orb)
    return layer


def render(size, simple=False):
    S = size * SS
    k = S / 1024.0  # design units are 1024
    img = background(S, k, simple)
    img = Image.alpha_composite(img, spire(S, k, simple))
    img = Image.alpha_composite(img, dock(S, k, simple))
    # frosted-glass sheen across the top of the tile
    sheen = Image.new("RGBA", (S, S), (255, 255, 255, 0))
    sm = Image.new("L", (S, S), 0)
    ImageDraw.Draw(sm).ellipse((-S * 0.3, -S * 0.75, S * 1.3, S * 0.32), fill=26)
    sheen.putalpha(sm.filter(ImageFilter.GaussianBlur(30 * k)))
    img = Image.alpha_composite(img, sheen)

    out = img.resize((size, size), Image.LANCZOS)
    # clip to the squircle, with a faint light rim for the glass edge
    m = squircle_mask(size, max(0.5, size * 0.03))
    inner = squircle_mask(size, max(1.0, size * 0.03) + max(0.6, size / 256))
    rim = Image.new("RGBA", (size, size), (190, 220, 255, 0))
    rim.putalpha(ImageChops.subtract(m, inner).point(lambda v: int(v * 0.55)))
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
