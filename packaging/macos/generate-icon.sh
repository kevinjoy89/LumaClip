#!/usr/bin/env bash
set -euo pipefail

output_path="${1:-}"
if [[ -z "$output_path" ]]; then
  echo "用法：packaging/macos/generate-icon.sh <output.icns>" >&2
  exit 2
fi

command -v python3 >/dev/null 2>&1 || {
  echo "缺少生成 macOS 图标所需的命令：python3" >&2
  exit 1
}

mkdir -p "$(dirname "$output_path")"

python3 - "$output_path" <<'PY'
import math
import struct
import sys
import zlib

OUT_PATH = sys.argv[1]


def clamp(v, lo=0.0, hi=1.0):
    if v < lo:
        return lo
    if v > hi:
        return hi
    return v


def smoothstep(edge0, edge1, x):
    t = clamp((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)


def rounded_rect_sdf(px, py, cx, cy, hw, hh, r):
    qx = abs(px - cx) - (hw - r)
    qy = abs(py - cy) - (hh - r)
    ox = qx if qx > 0.0 else 0.0
    oy = qy if qy > 0.0 else 0.0
    return math.hypot(ox, oy) + min(max(qx, qy), 0.0) - r


def blend(dst, sr, sg, sb, sa):
    if sa <= 0.0:
        return dst
    dr, dg, db, da = dst
    out_a = sa + da * (1.0 - sa)
    if out_a <= 0.0:
        return (0.0, 0.0, 0.0, 0.0)
    inv_a = 1.0 - sa
    return (
        (sr * sa + dr * da * inv_a) / out_a,
        (sg * sa + dg * da * inv_a) / out_a,
        (sb * sa + db * da * inv_a) / out_a,
        out_a,
    )


def render_rgba(size):
    """Render LumaClip icon at arbitrary square resolution using normalized 1024-unit SDF."""
    scale = 1024.0 / size
    buf = bytearray(size * size * 4)
    for y in range(size):
        py = (y + 0.5) * scale
        ny = y / (size - 1) if size > 1 else 0.0
        row_off = y * size * 4
        for x in range(size):
            px = (x + 0.5) * scale
            nx = x / (size - 1) if size > 1 else 0.0

            d_tile = rounded_rect_sdf(px, py, 512.0, 512.0, 412.0, 412.0, 185.0)
            if d_tile > scale * 1.2:
                continue

            aa = scale
            a_tile = clamp(0.5 - d_tile / aa)
            grad = clamp(0.65 * ny + 0.35 * nx)
            bg_r = 26.0 + grad * 22.0 + (1.0 - ny) * 32.0
            bg_g = 32.0 + grad * 34.0 + (1.0 - nx) * 28.0
            bg_b = 76.0 + (1.0 - ny) * 145.0 + nx * 64.0

            dx_h = (px - 340.0) / 520.0
            dy_h = (py - 260.0) / 480.0
            glow = max(0.0, 1.0 - (dx_h * dx_h + dy_h * dy_h))
            glow = glow * glow * 0.42
            bg_r = bg_r * (1.0 - glow) + 124.0 * glow
            bg_g = bg_g * (1.0 - glow) + 150.0 * glow
            bg_b = bg_b * (1.0 - glow) + 255.0 * glow

            color = (bg_r, bg_g, bg_b, a_tile)

            if -10.0 < d_tile < aa:
                rim = smoothstep(-10.0, -2.5, d_tile) * (1.0 - smoothstep(-1.0, aa, d_tile))
                color = blend(color, 185.0, 200.0, 255.0, rim * 0.28 * a_tile)

            # Back layered sheet
            if 360.0 <= px <= 760.0 and 310.0 <= py <= 770.0:
                d_back = rounded_rect_sdf(px, py, 558.0, 540.0, 182.0, 214.0, 46.0)
                if d_back < aa:
                    color = blend(color, 210.0, 224.0, 255.0, clamp(0.5 - d_back / aa) * 0.24 * a_tile)

            # Front clipboard sheet
            if 275.0 <= px <= 700.0 and 290.0 <= py <= 785.0:
                d_board = rounded_rect_sdf(px, py, 488.0, 536.0, 198.0, 232.0, 50.0)
                if d_board < aa:
                    card_t = clamp((py - 304.0) / 464.0)
                    color = blend(
                        color,
                        248.0 - card_t * 14.0,
                        250.0 - card_t * 10.0,
                        255.0 - card_t * 2.0,
                        clamp(0.5 - d_board / aa) * 0.96 * a_tile,
                    )

            # Clipboard top clip
            if 380.0 <= px <= 596.0 and 240.0 <= py <= 350.0:
                d_clip = rounded_rect_sdf(px, py, 488.0, 294.0, 96.0, 42.0, 26.0)
                if d_clip < aa:
                    color = blend(color, 91.0, 108.0, 255.0, clamp(0.5 - d_clip / aa) * a_tile)
                d_dot = math.hypot(px - 488.0, py - 294.0) - 12.0
                if d_dot < aa:
                    color = blend(color, 236.0, 241.0, 255.0, clamp(0.5 - d_dot / aa) * a_tile)

            # Content lines
            if 335.0 <= px <= 645.0 and 400.0 <= py <= 640.0:
                d_l1 = rounded_rect_sdf(px, py, 468.0, 434.0, 118.0, 22.0, 22.0)
                if d_l1 < aa:
                    color = blend(color, 91.0, 108.0, 255.0, clamp(0.5 - d_l1 / aa) * 0.95 * a_tile)
                d_l2 = rounded_rect_sdf(px, py, 488.0, 520.0, 138.0, 20.0, 20.0)
                if d_l2 < aa:
                    color = blend(color, 135.0, 148.0, 196.0, clamp(0.5 - d_l2 / aa) * 0.55 * a_tile)
                d_l3 = rounded_rect_sdf(px, py, 444.0, 604.0, 94.0, 20.0, 20.0)
                if d_l3 < aa:
                    color = blend(color, 135.0, 148.0, 196.0, clamp(0.5 - d_l3 / aa) * 0.40 * a_tile)

            # Luminous 4-point sparkle badge
            if 585.0 <= px <= 775.0 and 565.0 <= py <= 755.0:
                sx = px - 680.0
                sy = py - 660.0
                d_badge = math.hypot(sx, sy) - 82.0
                if d_badge < aa:
                    color = blend(color, 91.0, 108.0, 255.0, clamp(0.5 - d_badge / aa) * a_tile)
                ax = abs(sx)
                ay = abs(sy)
                if ax + ay < 58.0:
                    star_val = math.sqrt(ax) + math.sqrt(ay) - math.sqrt(48.0)
                    if star_val < 0.25:
                        color = blend(color, 255.0, 255.0, 255.0, clamp((0.25 - star_val) * 3.2) * a_tile)

            idx = row_off + x * 4
            buf[idx] = int(clamp(color[0] / 255.0) * 255.0 + 0.5)
            buf[idx + 1] = int(clamp(color[1] / 255.0) * 255.0 + 0.5)
            buf[idx + 2] = int(clamp(color[2] / 255.0) * 255.0 + 0.5)
            buf[idx + 3] = int(clamp(color[3]) * 255.0 + 0.5)
    return buf


def png_chunk(chunk_type, data):
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)


def encode_png(size, rgba):
    stride = size * 4
    raw = bytearray()
    for y in range(size):
        raw.append(0)
        start = y * stride
        raw.extend(rgba[start:start + stride])
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=6)
    return b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", ihdr) + png_chunk(b"IDAT", idat) + png_chunk(b"IEND", b"")


# Pack PNG-based Apple ICNS entries directly for byte-for-byte reproducibility.
# Reuse identical PNG bytes across matching pixel dimensions (e.g. 32px for icp5/ic11).
png_cache = {}
def get_png(px):
    if px not in png_cache:
        png_cache[px] = encode_png(px, render_rgba(px))
    return png_cache[px]

entries = [
    (b"icp4", 16),
    (b"icp5", 32),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic07", 128),
    (b"ic13", 256),
    (b"ic08", 256),
    (b"ic14", 512),
    (b"ic09", 512),
    (b"ic10", 1024),
]

body = bytearray()
for ostype, px in entries:
    png = get_png(px)
    body.extend(ostype)
    body.extend(struct.pack(">I", 8 + len(png)))
    body.extend(png)

icns = b"icns" + struct.pack(">I", 8 + len(body)) + bytes(body)
with open(OUT_PATH, "wb") as f:
    f.write(icns)
PY
