#!/usr/bin/env python3
"""Draw the 1024x1024 app icon: a page whose handwriting turns into typed lines as a scan beam passes.
The macOS menu bar gets a simple version in one colour.

Needs Pillow. Regenerate the icon set afterwards with Tauri's icon command:
    python3 scripts/make-icon.py src-tauri/icons/app-icon.png src-tauri/icons/menu-bar.png
    npx tauri icon src-tauri/icons/app-icon.png
    cd src-tauri/icons && rm -rf android ios Square*Logo.png StoreLogo.png 64x64.png  # desktop only
"""

import math
import sys

from PIL import Image, ImageDraw, ImageFilter

S = 4  # supersample
W = 1024 * S
img = Image.new("RGBA", (W, W), (0, 0, 0, 0))

# background tile (macOS grid: 824px tile, radius ~185)
m, r = 100 * S, 185 * S
grad = Image.new("RGBA", (W, W))
gd = ImageDraw.Draw(grad)
for y in range(W):
    t = y / W
    c = (int(30 + 10 * t), int(64 + 40 * t), int(140 + 30 * t), 255)
    gd.line([(0, y), (W, y)], fill=c)
mask = Image.new("L", (W, W), 0)
ImageDraw.Draw(mask).rounded_rectangle([m, m, W - m, W - m], r, fill=255)
img.paste(grad, (0, 0), mask)

# page with soft shadow
px0, py0, px1, py1 = 270 * S, 210 * S, 754 * S, 830 * S
shadow = Image.new("RGBA", (W, W), (0, 0, 0, 0))
ImageDraw.Draw(shadow).rounded_rectangle([px0, py0 + 14 * S, px1, py1 + 14 * S], 28 * S, fill=(0, 0, 30, 110))
shadow = shadow.filter(ImageFilter.GaussianBlur(18 * S))
img.alpha_composite(shadow)
d = ImageDraw.Draw(img)
d.rounded_rectangle([px0, py0, px1, py1], 28 * S, fill=(250, 250, 247, 255))

ink, typed = (45, 50, 70, 255), (30, 110, 200, 255)
left, right = px0 + 60 * S, px1 - 60 * S
rows = [300, 375, 450, 560, 635, 710, 770]
beam_y = 505 * S
lengths = [1.0, 0.82, 0.6, 1.0, 0.9, 0.7, 0.45]
for i, (ry, ln) in enumerate(zip(rows, lengths)):
    y = ry * S
    end = left + (right - left) * ln
    if y < beam_y:  # read: clean typed bars
        d.rounded_rectangle([left, y - 11 * S, end, y + 11 * S], 11 * S, fill=typed)
    else:  # handwriting: wobbly stroke
        pts = []
        x = left
        while x <= end:
            k = (x - left) / S
            pts.append((x, y + math.sin(k / 7 + i) * 9 * S + math.sin(k / 2.6 + i) * 3 * S))
            x += 2 * S
        d.line(pts, fill=ink, width=12 * S, joint="curve")
        for p in (pts[0], pts[-1]):
            d.ellipse([p[0] - 6 * S, p[1] - 6 * S, p[0] + 6 * S, p[1] + 6 * S], fill=ink)

# scan beam: glow + bright line, slightly wider than the page
glow = Image.new("RGBA", (W, W), (80, 220, 255, 0))
ImageDraw.Draw(glow).rectangle([px0 - 30 * S, beam_y - 26 * S, px1 + 30 * S, beam_y + 26 * S], fill=(80, 220, 255, 150))
glow = glow.filter(ImageFilter.GaussianBlur(20 * S))
img.alpha_composite(glow)
d = ImageDraw.Draw(img)
d.rounded_rectangle([px0 - 40 * S, beam_y - 7 * S, px1 + 40 * S, beam_y + 7 * S], 7 * S, fill=(120, 235, 255, 255))

img.resize((1024, 1024), Image.LANCZOS).save(sys.argv[1])

# menu bar: a black page with see-through lines and the beam, 22 points at 2x
T = 44 * 8
menu = Image.new("L", (T, T), 0)
d = ImageDraw.Draw(menu)
u = T / 22
d.rounded_rectangle([5 * u, 2 * u, 17 * u, 20 * u], 2 * u, fill=255)
d.rounded_rectangle([7.5 * u, 5 * u, 14.5 * u, 6.4 * u], 0.7 * u, fill=0)
d.rectangle([4 * u, 8.6 * u, 18 * u, 12.4 * u], fill=0)
d.rounded_rectangle([2 * u, 9.7 * u, 20 * u, 11.3 * u], 0.8 * u, fill=255)
for y, end in ((14.4, 14.5), (17, 12)):
    d.rounded_rectangle([7.5 * u, y * u, end * u, (y + 1.4) * u], 0.7 * u, fill=0)
icon = Image.new("RGBA", (44, 44), (0, 0, 0, 0))
icon.putalpha(menu.resize((44, 44), Image.LANCZOS))
icon.save(sys.argv[2])
