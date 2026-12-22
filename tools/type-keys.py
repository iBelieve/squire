#!/usr/bin/env python3
"""Type on the keyboard of a machine running in QEMU.

    tools/type-keys.py QMP_SOCKET TEXT

Presses the keys of a US keyboard for TEXT (ASCII, with \\n for Enter and \\b
for Backspace), one after the other, through QEMU's QMP socket.
"""

import json
import socket
import sys
import time

# QEMU's names for the keys that are not letters or digits, by what they
# type alone and with Shift.
KEYS = {
    " \0": "spc", "\n\0": "ret", "\b\0": "backspace", "-_": "minus", "=+": "equal", "[{": "bracket_left",
    "]}": "bracket_right", ";:": "semicolon", "'\"": "apostrophe", "`~": "grave_accent", "\\|": "backslash",
    ",<": "comma", ".>": "dot", "/?": "slash",
}  # fmt: skip
# How long a key is down, and then up, in seconds.
HOLD = 0.02


def keys(char):
    """The keys to press at once for `char`."""
    if char in ")!@#$%^&*(":
        return ["shift", str(")!@#$%^&*(".index(char))]
    for both, name in KEYS.items():
        if char in both:
            return [name] if char == both[0] else ["shift", name]
    if not (char.isascii() and char.isalnum()):
        sys.exit(f"no key for {char!r}")
    return ["shift", char.lower()] if char.isupper() else [char]


def main(qmp_socket, text):
    with socket.socket(socket.AF_UNIX) as qmp:
        qmp.settimeout(30)
        qmp.connect(qmp_socket)
        replies = qmp.makefile("rw")
        json.loads(replies.readline())  # the greeting

        def call(command, **arguments):
            replies.write(json.dumps({"execute": command, "arguments": arguments}) + "\n")
            replies.flush()
            # Events can come before the reply.
            while "return" not in (reply := json.loads(replies.readline())):
                if "error" in reply:
                    sys.exit(f"QEMU refused {command}: {reply['error']['desc']}")

        call("qmp_capabilities")
        for char in text:
            pressed = [{"type": "qcode", "data": key} for key in keys(char)]
            call("send-key", keys=pressed, **{"hold-time": int(HOLD * 1000)})
            time.sleep(HOLD * 2)


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2].encode().decode("unicode_escape"))
