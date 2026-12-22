#!/usr/bin/env python3
"""The other end of the emulated Raspberry Pi's network cable
(tools/pi-test.sh). Nothing reaches a real network.

    tools/pi-net-peer.py QEMU_SOCKET PEER_SOCKET LOG_ADDRESS PEER_ADDRESS

QEMU sends each Ethernet frame as a datagram from the Unix socket QEMU_SOCKET
to PEER_SOCKET, and takes them the other way round (`-nic dgram`). This is
the network's DHCP server and router at 10.0.2.2, which knows no names. It
also passes on the kernel's log to LOG_ADDRESS, on UDP port 6666, as if
tools/pi-log.py there were on the same network; requests from there go to
PEER_ADDRESS. It serves until killed.
"""

import os
import select
import socket
import struct
import sys

LOG_PORT = 6666
MAC = b"\x02\x00\x00\x00\x00\x02"
BROADCAST = b"\xff" * 6
ADDRESS = bytes([10, 0, 2, 2])
GUEST = bytes([10, 0, 2, 15])
EVERYONE = b"\xff" * 4


def checksum(data):
    total = sum(struct.unpack(f">{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return ~total & 0xFFFF


def udp_frame(to_mac, to, from_port, to_port, payload):
    udp = struct.pack(">HHHH", from_port, to_port, 8 + len(payload), 0) + payload
    ip = struct.pack(">BBHHHBBH4s4s", 0x45, 0, 20 + len(udp), 0, 0, 64, 17, 0, ADDRESS, to)
    ip = ip[:10] + struct.pack(">H", checksum(ip)) + ip[12:]
    # No frame is shorter than 60 bytes.
    return (to_mac + MAC + b"\x08\x00" + ip + udp).ljust(60, b"\0")


def arp_reply(request):
    sender, wanted = request[22:32], request[38:42]
    if request[20:22] != b"\x00\x01" or wanted != ADDRESS:
        return None
    reply = request[14:20] + b"\x00\x02" + MAC + ADDRESS + sender
    return (sender[:6] + MAC + b"\x08\x06" + reply).ljust(60, b"\0")


def dhcp_reply(request):
    """An offer for a discover, and an acknowledgement for a request."""
    options = {}
    rest = request[240:]
    while rest and rest[0] != 255:
        if rest[0] == 0:
            rest = rest[1:]
            continue
        options[rest[0]] = rest[2 : 2 + rest[1]]
        rest = rest[2 + rest[1] :]
    answer = {b"\x01": 2, b"\x03": 5}.get(options.get(53))
    if answer is None:
        return None
    reply = struct.pack(">BBBB4sHH4s4s4s4s", 2, 1, 6, 0, request[4:8], 0, 0, bytes(4), GUEST, ADDRESS, bytes(4))
    reply += request[28:44] + bytes(192) + b"\x63\x82\x53\x63"
    for code, value in (
        (53, bytes([answer])),
        (54, ADDRESS),
        (51, struct.pack(">I", 86400)),
        (1, bytes([255, 255, 255, 0])),
        (3, ADDRESS),
        (6, ADDRESS),
    ):
        reply += bytes([code, len(value)]) + value
    return reply + b"\xff"


def main():
    qemu_socket, peer_socket, log_address, peer_address = sys.argv[1:]
    cable = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
    cable.bind(peer_socket)
    log = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    log.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    log.bind((peer_address, LOG_PORT))

    def send(frame):
        # QEMU stops listening for a moment, or for good, when it stops.
        if frame and os.path.exists(qemu_socket):
            try:
                cable.sendto(frame, qemu_socket)
            except ConnectionRefusedError:
                pass

    while True:
        for ready in select.select([cable, log], [], [])[0]:
            if ready is log:
                send(udp_frame(BROADCAST, EVERYONE, LOG_PORT, LOG_PORT, log.recv(2048)))
                continue
            frame = cable.recv(2048)
            if frame[12:14] == b"\x08\x06":
                send(arp_reply(frame))
            if frame[12:14] != b"\x08\x00" or frame[23] != 17:
                continue
            from_port, to_port, length = struct.unpack(">HHH", frame[34:40])
            payload = frame[42 : 34 + length]
            if to_port == LOG_PORT:
                log.sendto(payload, (log_address, LOG_PORT))
            elif to_port == 67 and (reply := dhcp_reply(payload)):
                send(udp_frame(BROADCAST, EVERYONE, 67, 68, reply))
            elif to_port == 53:
                # The same question, and that there is no such name.
                reply = payload[:2] + b"\x81\x83" + payload[4:]
                send(udp_frame(frame[6:12], frame[26:30], 53, from_port, reply))


if __name__ == "__main__":
    main()
