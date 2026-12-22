#!/usr/bin/env python3
"""Tests of tools/pi-boot-server.py, without a Raspberry Pi: its answers to
DHCP packets like the board's, and files loaded from it over TFTP on this
computer, with lost and repeated packets.

    pi-boot-server-test.py
"""

import importlib.util
import ipaddress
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

CABLE = ipaddress.ip_address("169.254.10.20")
HOME = ipaddress.ip_address("192.168.1.5")
MAC = bytes.fromhex("dca632010203")
PI4 = [(60, b"PXEClient:Arch:00000:UNDI:002001"), (97, b"\0RPi4" + bytes(12))]


def request(message, options=(), ciaddr=bytes(4)):
    packet = (bytes([1, 1, 6, 0]) + b"\x12\x34\x56\x78" + bytes(4) + ciaddr + bytes(12) +
              MAC + bytes(10 + 64 + 128) + server.MAGIC)
    for number, value in [(53, bytes([message])), *options]:
        packet += bytes([number, len(value)]) + value
    return packet + b"\xff"


class Dhcp(unittest.TestCase):
    def reply(self, packet, address):
        reply = server.dhcp_reply(packet, address)
        if reply is None:
            return None
        self.assertEqual(reply[:4], bytes([2, 1, 6, 0]))
        self.assertEqual(reply[4:8], packet[4:8])
        self.assertEqual(reply[20:24], address.packed)
        self.assertEqual(reply[28:44], packet[28:44])
        self.assertGreaterEqual(len(reply), 300)
        options = server.parse_options(reply[240:])
        self.assertEqual(options[54], address.packed)
        return reply[16:20], options

    def test_on_the_cable_the_board_gets_an_address_and_the_menu(self):
        given, offer = self.reply(request(server.DISCOVER, PI4), CABLE)
        self.assertIn(ipaddress.ip_address(given), server.LINK_LOCAL)
        self.assertNotEqual(given, CABLE.packed)
        self.assertEqual(offer[53], bytes([server.OFFER]))
        self.assertEqual(offer[1], bytes([255, 255, 0, 0]))
        # As in Raspberry Pi's documentation.
        self.assertEqual(offer[43], bytes([
            6, 1, 3, 10, 4, 0, 80, 88, 69, 9, 20, 0, 0, 17, 82, 97, 115, 112, 98, 101, 114,
            114, 121, 32, 80, 105, 32, 66, 111, 111, 116, 255]))
        self.assertEqual(offer[97], PI4[1][1])
        wants = [*PI4, (50, given), (54, CABLE.packed)]
        accepted, ack = self.reply(request(server.REQUEST, wants), CABLE)
        self.assertEqual((accepted, ack[53]), (given, bytes([server.ACK])))

    def test_on_the_cable_any_device_gets_an_address(self):
        given, offer = self.reply(request(server.DISCOVER), CABLE)
        self.assertNotIn(43, offer)
        renewed, ack = self.reply(request(server.REQUEST, ciaddr=given), CABLE)
        self.assertEqual((renewed, ack[53]), (given, bytes([server.ACK])))

    def test_on_the_cable_an_address_from_elsewhere_is_refused(self):
        wants = [(50, bytes([192, 168, 1, 9]))]
        given, nak = self.reply(request(server.REQUEST, wants), CABLE)
        self.assertEqual((given, nak[53]), (bytes(4), bytes([server.NAK])))
        wants.append((54, HOME.packed))
        self.assertIsNone(self.reply(request(server.REQUEST, wants), CABLE))

    def test_behind_a_router_the_board_gets_only_the_menu(self):
        given, offer = self.reply(request(server.DISCOVER, PI4), HOME)
        self.assertEqual(given, bytes(4))
        self.assertEqual(sorted(offer), [43, 53, 54, 60, 97])
        self.assertIsNone(self.reply(request(server.REQUEST, PI4), HOME))

    def test_behind_a_router_other_devices_get_nothing(self):
        self.assertIsNone(self.reply(request(server.DISCOVER), HOME))
        self.assertIsNone(self.reply(request(server.DISCOVER, PI4[:1]), HOME))

    def test_damaged_packets_get_nothing(self):
        whole = request(server.DISCOVER, PI4)
        for end in range(len(whole)):
            server.dhcp_reply(whole[:end], CABLE)
        self.assertIsNone(server.dhcp_reply(whole[:240], CABLE))
        self.assertIsNone(server.dhcp_reply(b"\x02" + whole[1:], CABLE))


class Tftp(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = pathlib.Path(temporary.name) / "boot"
        (self.folder / "overlays").mkdir(parents=True)
        (self.folder.parent / "secret").write_bytes(b"secret")
        listener = server.listen(0)
        self.port = listener.getsockname()[1]
        threading.Thread(target=server.serve_tftp, args=(listener, self.folder),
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
