#!/usr/bin/env python3
"""Print the text on the screen of a machine running in QEMU.

    tools/read-screen.py QMP_SOCKET [SCREENSHOT.ppm]

Takes a screenshot through QEMU's QMP socket, and finds the characters of
the kernel's font (kernel/font) in it, where the kernel draws them
(kernel/src/terminal.rs). Fails if there is anything else on the screen.
"""

import os
import re
import sys
import tempfile

from qmp import Qmp, read_ppm

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FONT = os.path.join(ROOT, "kernel/font/spleen-8x16.bdf")
WIDTH, HEIGHT = 8, 16


def read_font():
    """The character that each glyph, as its rows of pixels, stands for."""
    with open(FONT, encoding="ascii") as file:
        glyphs = file.read().split("STARTCHAR ")[1:]
    font = {}
    for glyph in glyphs:
        code = int(re.search(r"^ENCODING (\d+)$", glyph, re.M)[1])
        rows = glyph.split("BITMAP\n")[1].split("ENDCHAR")[0]
        font[bytes.fromhex(rows)] = chr(code)
    return font


def read_text(width, height, pixels):
    font = read_font()
    # As in Terminal::new.
    scale = max(height // (33 * HEIGHT), 1)
    lines = []
    for top in range(0, height - HEIGHT * scale + 1, HEIGHT * scale):
        line = ""
        rows = [
            # One byte for each of the font's pixels, its red.
            pixels[y * width * 3 : (y + 1) * width * 3 : 3 * scale]
            for y in range(top, top + HEIGHT * scale, scale)
        ]
        for left in range(0, width // scale - WIDTH + 1, WIDTH):
            glyph = bytes(
                sum((row[left + x] >= 0x80) << (7 - x) for x in range(WIDTH)) for row in rows
            )
            if glyph not in font:
                sys.exit(f"not a character at line {len(lines)}, column {len(line)}")
            line += font[glyph]
        lines.append(line.rstrip())
    return lines


def main():
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    with tempfile.TemporaryDirectory() as directory:
        path = sys.argv[2] if len(sys.argv) == 3 else os.path.join(directory, "screen.ppm")
        Qmp(sys.argv[1]).call("screendump", filename=os.path.abspath(path))
        print("\n".join(read_text(*read_ppm(path))))


main()
