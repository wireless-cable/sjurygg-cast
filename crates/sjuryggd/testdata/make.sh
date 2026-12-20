#!/bin/sh
# Makes the test images of this folder (image_file and grid_heic in src/sessions.rs) in the folder $1 (default: this
# folder). It needs ImageMagick 7, libheif heif-enc with an AV1 encoder, ffmpeg with libx265, and python3 with Pillow.
# land.jpg, land.tiff, rot6.jpg and bomb.tiff come out byte for byte the same. land.avif, portrait.heic, large.png,
# large.webp and tile5008.hevc show the same pictures, but their bytes change with the encoder versions.
set -eu
out="${1:-$(dirname "$0")}"
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

# 300 × 200, red at the top to blue at the bottom, a white block at the top left. 16 bits for the 12-bit AVIF.
magick -size 300x200 gradient:red-blue -fill white -draw 'rectangle 0,0 60,40' -depth 16 "$t/land.png"
magick "$t/land.png" -depth 8 -quality 50 "$out/land.jpg"
magick "$t/land.png" -compress zip "$out/land.tiff"
heif-enc --avif -b 12 -o "$out/land.avif" "$t/land.png" > /dev/null

# land.jpg with an EXIF APP1 segment after SOI: one IFD entry, Orientation (0x0112) = 6.
printf 'Exif\000\000II*\000\010\000\000\000\001\000\022\001\003\000\001\000\000\000\006\000\000\000\000\000\000\000' \
    > "$t/exif"
{
    head -c 2 "$out/land.jpg"
    printf '\377\341\000\042'
    cat "$t/exif"
    tail -c +3 "$out/land.jpg"
} > "$out/rot6.jpg"

# 1500 × 1000 blue with a white block at the top left, in 512 × 512 tiles, irot 90° clockwise.
magick -size 1500x1000 xc:blue -fill white -draw 'rectangle 0,0 299,199' "$t/portrait.png"
heif-enc --cut-tiles 512 --rotate-cw 90 -o "$out/portrait.heic" "$t/portrait.png" > /dev/null

# 2400 × 1600: the left half red, the right half a hidden green that is fully transparent. Both files have EXIF data: a
# description and a GPS position.
python3 -I -c '
import sys
from PIL import Image
exif = Image.Exif()
exif[0x010E] = "exif-marker"
exif[0x8825] = {1: "N", 2: (1.0, 2.0, 3.0)}
im = Image.new("RGBA", (2400, 1600), (0, 255, 0, 0))
im.paste((255, 0, 0, 255), (0, 0, 1200, 1600))
im.save(sys.argv[1] + "/large.png", optimize=True, exif=exif)
im.save(sys.argv[1] + "/large.webp", lossless=True, exact=True, exif=exif)
' "$out"

# A TIFF header that says 16000 × 16000, 8-bit gray, one strip at offset 122, and 16 bytes of data.
python3 -I -c '
import struct, sys
tags = [(256, 4, 16000), (257, 4, 16000), (258, 3, 8), (259, 3, 1), (262, 3, 1), (273, 4, 122), (277, 3, 1),
        (278, 4, 16000), (279, 4, 16)]
ifd = struct.pack("<H", len(tags))
for tag, kind, value in tags:
    ifd += struct.pack("<HHI", tag, kind, 1) + (struct.pack("<HH", value, 0) if kind == 3 else struct.pack("<I", value))
sys.stdout.buffer.write(b"II*\0" + struct.pack("<I", 8) + ifd + b"\0" * 4 + b"\0" * 16)
' > "$out/bomb.tiff"

# One 5008 × 5008 gray HEVC picture (Annex B).
ffmpeg -nostdin -loglevel error -y -f lavfi -i color=gray:s=5008x5008 -frames:v 1 -c:v libx265 \
    -x265-params log-level=error -f hevc "$out/tile5008.hevc"
