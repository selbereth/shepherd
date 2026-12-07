"""Draw the extension icons: a white shepherd's crook (staff with a curled hook) on a green shield.

Standard library only. The crook is a polyline (staff plus an arc sampled into short
segments), drawn with rounded ends by distance-to-segment. Icons 16 and 32 use a thicker
stroke so the hook stays readable at small sizes. The 128px icon has 96px art inside
transparent padding, as the Chrome Web Store image guidelines ask.
"""
import math, struct, zlib
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "extension" / "icons"
SHIELD = [(.5, 0), (1, .17), (.96, .58), (.78, .83), (.5, 1), (.22, .83), (.04, .58), (0, .17)]

# Crook geometry in shield units (0..1, y down). A straight staff at x = cx - CURL_R runs from
# STAFF_BOTTOM up to the curl's left point (180 degrees). The curl is an arc of constant radius
# CURL_R centred at (cx, CURL_CY): it goes over the top, down the right side, and stops
# SWEEP radians in, just below the right side, so the tip is open and well clear of the staff.
# cx is chosen so the whole crook's bounding box is centred on x = 0.5.
CURL_R, CURL_CY = .14, .33
STAFF_BOTTOM = .74
SWEEP = math.radians(205)
ARC_STEPS = 48


def crook_points():
    """Centreline from the staff's bottom, up to the staff's top, then round the curl."""
    raw = [(-CURL_R, STAFF_BOTTOM)]
    for i in range(ARC_STEPS + 1):
        f = i / ARC_STEPS
        t = math.pi + SWEEP * f
        raw.append((CURL_R * math.cos(t), CURL_CY + CURL_R * math.sin(t)))
    xs = [x for x, _ in raw]
    shift = .5 - (min(xs) + max(xs)) / 2
    return [(x + shift, y) for x, y in raw]


def crook_segments():
    pts = crook_points()
    return list(zip(pts, pts[1:]))


CROOK = crook_segments()


def stroke(size):
    """Half-width of the crook stroke in shield units, thicker at 16 and 32."""
    return {16: .055, 32: .055}.get(size, .038)


def inside(x, y):
    hit = False
    for (x1, y1), (x2, y2) in zip(SHIELD, SHIELD[1:] + SHIELD[:1]):
        if (y1 > y) != (y2 > y) and x < x1 + (y - y1) * (x2 - x1) / (y2 - y1):
            hit = not hit
    return hit


def near_crook(x, y, r):
    for (ax, ay), (bx, by) in CROOK:
        dx, dy = bx - ax, by - ay
        t = max(0, min(1, ((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)))
        if (x - ax - t * dx) ** 2 + (y - ay - t * dy) ** 2 < r * r:
            return True
    return False


def png(size):
    pad = size / 8 if size >= 128 else 0  # store spec: 96px art inside 128px
    art, s, rows = size - 2 * pad, 4, b""
    r = stroke(size)
    for py in range(size):
        rows += b"\0"
        for px in range(size):
            n = white = 0
            for i in range(s * s):
                x = (px + (i % s + .5) / s - pad) / art
                y = (py + (i // s + .5) / s - pad) / art
                if inside(x, y):
                    n += 1
                    white += near_crook(x, y, r)
            w = white / n if n else 0
            rgb = [round(c + (255 - c) * w) for c in (30, 125, 80)]
            rows += bytes(rgb + [round(255 * n / (s * s))])
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


OUT.mkdir(parents=True, exist_ok=True)
for size in (16, 32, 48, 128):
    (OUT / f"{size}.png").write_bytes(png(size))
