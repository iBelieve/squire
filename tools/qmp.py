#!/usr/bin/env python3
"""Drive QEMU through its QMP socket, for tools/qemu-test.sh and
tools/pi-test.sh.

    tools/qmp.py SOCKET key QCODE              press and release a key
    tools/qmp.py SOCKET type TEXT              press and release the keys of
                                               TEXT: lower-case letters,
                                               digits and spaces
    tools/qmp.py SOCKET click X Y              move the tablet to (X, Y), then
                                               press and release the left
                                               button
    tools/qmp.py SOCKET drag X0 Y0 X1 Y1       move the tablet to (X0, Y0),
                                               press the left button, move to
                                               (X1, Y1), release
    tools/qmp.py SOCKET screendump FILE [DEVICE]
                                               save the screen (of the
                                               display device with the id
                                               DEVICE) as a PPM
    tools/qmp.py SOCKET powerdown              press the power button
    tools/qmp.py SOCKET status                 print what state the machine is
                                               in, such as running or shutdown
    tools/qmp.py pixel FILE X Y                print the colour at (X, Y) of a
                                               PPM, as rrggbb
    tools/qmp.py dark FILE X Y W H             print how many pixels of the
                                               W by H rectangle at (X, Y) of a
                                               PPM are dark (text, say)

Positions are in pixels of a 1280x800 screen (QEMU's GPU's size), or of
the size in SQUIRE_SCREEN (WIDTHxHEIGHT). QEMU's tablet has its own range,
0 to 32767, which the input driver scales to 0 to 65535 (value * 65535 /
32767), and the compositor to the screen (that * (size - 1) / 65535),
each rounded down.
"""

import json
import os
import socket
import sys
import time


class Qmp:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(30)
        self.sock.connect(path)
        self.file = self.sock.makefile("rw")
        self.read()  # the greeting
        self.call("qmp_capabilities")

    def read(self):
        while True:
            line = self.file.readline()
            if not line:
                raise SystemExit("QEMU closed its QMP socket")
            message = json.loads(line)
            if "event" not in message:
                return message

    def call(self, command, **arguments):
        self.file.write(json.dumps({"execute": command, "arguments": arguments}) + "\n")
        self.file.flush()
        reply = self.read()
        if "error" in reply:
            raise SystemExit(f"QMP {command}: {reply['error']}")
        return reply.get("return")

    def events(self, *events):
        self.call("input-send-event", events=list(events))
        # Let the guest take each group on its own.
        time.sleep(0.2)


SCREEN = tuple(int(n) for n in os.environ.get("SQUIRE_SCREEN", "1280x800").split("x"))


def guest(value, size):
    """Where the guest puts the tablet value `value` on the screen."""
    return value * 65535 // 32767 * (size - 1) // 65535


def scale(pixel, size):
    """The smallest tablet value the guest scales to `pixel` (or past it,
    if none is exactly there)."""
    pixel = int(pixel)
    value = max(0, pixel * 32767 // (size - 1) - 2)
    while value < 32767 and guest(value, size) < pixel:
        value += 1
    return value


def abs_move(x, y):
    return [
        {"type": "abs", "data": {"axis": "x", "value": scale(x, SCREEN[0])}},
        {"type": "abs", "data": {"axis": "y", "value": scale(y, SCREEN[1])}},
    ]


def button(down):
    return {"type": "btn", "data": {"down": down, "button": "left"}}


def key(qcode, down):
    return {"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": qcode}}}


def read_ppm(path):
    """A PPM's width, height and pixels, 3 bytes each."""
    with open(path, "rb") as f:
        data = f.read()
    # P6, then width, height and the largest value, then the bytes.
    fields = []
    at = 0
    while len(fields) < 4:
        while data[at : at + 1].isspace():
            at += 1
        if data[at : at + 1] == b"#":
            at = data.index(b"\n", at)
            continue
        end = at
        while not data[end : end + 1].isspace():
            end += 1
        fields.append(data[at:end])
        at = end
    if fields[0] != b"P6" or fields[3] != b"255":
        raise SystemExit(f"{path} is not an 8-bit PPM")
    return int(fields[1]), int(fields[2]), data[at + 1 :]


def pixel(path, x, y):
    width, height, pixels = read_ppm(path)
    px, py = int(x), int(y)
    if not (0 <= px < width and 0 <= py < height):
        raise SystemExit(f"({px}, {py}) is not on the {width}x{height} screen")
    start = 3 * (py * width + px)
    return pixels[start : start + 3].hex()


def dark(path, x, y, w, h):
    width, height, pixels = read_ppm(path)
    count = 0
    for py in range(int(y), min(height, int(y) + int(h))):
        for px in range(int(x), min(width, int(x) + int(w))):
            start = 3 * (py * width + px)
            if max(pixels[start : start + 3]) < 0x80:
                count += 1
    return count


def main(args):
    if len(args) == 4 and args[0] == "pixel":
        print(pixel(*args[1:]))
        return
    if len(args) == 6 and args[0] == "dark":
        print(dark(*args[1:]))
        return
    if len(args) < 2:
        raise SystemExit(__doc__)
    qmp = Qmp(args[0])
    command, rest = args[1], args[2:]
    if command == "key" and len(rest) == 1:
        qmp.events(key(rest[0], True))
        qmp.events(key(rest[0], False))
    elif command == "type" and len(rest) == 1:
        for c in rest[0]:
            qcode = "spc" if c == " " else c
            qmp.events(key(qcode, True))
            qmp.events(key(qcode, False))
    elif command == "click" and len(rest) == 2:
        qmp.events(*abs_move(*rest))
        qmp.events(button(True))
        qmp.events(button(False))
    elif command == "drag" and len(rest) == 4:
        x0, y0, x1, y1 = rest
        qmp.events(*abs_move(x0, y0))
        qmp.events(button(True))
        qmp.events(*abs_move(x1, y1))
        qmp.events(button(False))
    elif command == "screendump" and len(rest) in (1, 2):
        device = {"device": rest[1]} if len(rest) == 2 else {}
        qmp.call("screendump", filename=rest[0], **device)
    elif command == "powerdown" and not rest:
        qmp.call("system_powerdown")
    elif command == "status" and not rest:
        print(qmp.call("query-status")["status"])
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
