#!/usr/bin/env python3
"""Tests of tools/pi-boot-server.py, without a Raspberry Pi: files loaded
from it on this computer, with lost and repeated packets.

    pi-boot-server-test.py
"""

import importlib.util
import os
import pathlib
import socket
import struct
import sys
import tempfile
import threading
import unittest

# Leave no __pycache__ in tools.
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "server", pathlib.Path(__file__).with_name("pi-boot-server.py"))
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)
server.log = lambda text: None


class Loading(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = pathlib.Path(temporary.name) / "boot"
        (self.folder / "overlays").mkdir(parents=True)
        (self.folder.parent / "secret").write_bytes(b"secret")
        listener = server.listen(0)
        self.port = listener.getsockname()[1]
        threading.Thread(target=server.serve, args=(listener, self.folder),
                         daemon=True).start()

    def load(self, name, options=b"", lose=()):
        """Load a file as the board does: its bytes and the options that the
        server agreed to, or the error. Does not acknowledge the packets
        numbered in `lose` until they come again."""
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.settimeout(5)
            sock.sendto(b"\0\1" + name + b"\0octet\0" + options, ("127.0.0.1", self.port))
            data, agreed, expected, count, block_size = b"", b"", 1, 0, 512
            while True:
                packet, sender = sock.recvfrom(4096)
                count += 1
                if count in lose:
                    continue
                kind, number = struct.unpack("!HH", packet[:4])
                if kind == server.ERROR:
                    return number
                if kind == server.OPTIONS:
                    agreed, number = packet[2:], 0
                    fields = agreed.split(b"\0")
                    if b"blksize" in fields:
                        block_size = int(fields[fields.index(b"blksize") + 1])
                elif number == expected % 65536:
                    data += packet[4:]
                    expected += 1
                sock.sendto(struct.pack("!HH", server.ACKNOWLEDGE, number), sender)
                if kind == server.DATA and len(packet) - 4 < block_size:
                    return data, agreed

    def test_sizes_around_a_block(self):
        for size in (0, 1, 511, 512, 513, 1024):
            content = os.urandom(size)
            (self.folder / "file").write_bytes(content)
            self.assertEqual(self.load(b"file"), (content, b""))

    def test_options(self):
        content = os.urandom(5000)
        (self.folder / "overlays/a.dtbo").write_bytes(content)
        self.assertEqual(self.load(b"overlays/a.dtbo", b"tsize\x000\0BLKSIZE\x001024\0"),
                         (content, b"tsize\x005000\0blksize\x001024\0"))
        self.assertEqual(self.load(b"/overlays/a.dtbo", b"blksize\x009000\0odd\x001\0"),
                         (content, b"blksize\x001468\0"))

    def test_lost_packets_come_again(self):
        content = os.urandom(2000)
        (self.folder / "file").write_bytes(content)
        self.assertEqual(self.load(b"file", b"blksize\x00512\0", lose=(1, 3, 6))[0], content)

    def test_more_blocks_than_fit_in_16_bits(self):
        content = os.urandom(70000 * 8)
        (self.folder / "file").write_bytes(content)
        self.assertEqual(self.load(b"file", b"blksize\x008\0")[0], content)

    def test_only_files_in_the_folder(self):
        for name in (b"missing", b"overlays", b"", b"../secret", b"/../secret", b"overlays/../../secret",
                     b"1234abcd/start4.elf", b"\xff"):
            self.assertEqual(self.load(name), 1, name)


if __name__ == "__main__":
    unittest.main()
