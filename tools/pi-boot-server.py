#!/usr/bin/env python3
"""Boot a Raspberry Pi 4 over a network cable, with what
tools/build-pi-files.sh built. Runs on a Mac or on Linux until it is
stopped, and sends whatever the folder holds each time the board starts.

    pi-boot-server.py [DIR]     DIR: target/pi/boot by default

The board has to try the network when it starts, which is set once
(kernel/README.md says how). Its firmware then asks for an address with
DHCP and loads its files with TFTP. The cable can go

- into this computer. Nothing else gives out addresses there, and the
  computer has given itself one that starts with 169.254, so this gives the
  board one too (and any other device on that cable).
- into the router that this computer is connected to. The router gives out
  the addresses, and this only tells a Raspberry Pi 4 where its files are,
  as a "proxy DHCP" server (Intel's PXE specification). Every other device
  is left alone.

It listens on ports 67 (DHCP) and 69 (TFTP), on every network that this
computer is on; TFTP lets anyone there read the files in DIR. macOS lets
anyone listen on those ports. On Linux, run it as root.
"""

import fcntl
import ipaddress
import pathlib
import socket
import struct
import sys
import threading
import time
import zlib

DARWIN = sys.platform == "darwin"
# Not in every version of Python, so by number: which network a packet came
# from, or goes to (struct in_pktinfo), and an interface's address.
IP_PKTINFO = 26 if DARWIN else 8
IP_BOUND_IF = 25  # macOS only
SIOCGIFADDR = 0xC0206921 if DARWIN else 0x8915

LINK_LOCAL = ipaddress.ip_network("169.254.0.0/16")

# DHCP (RFC 2131), its options (RFC 2132), and its messages.
MAGIC = bytes([99, 130, 83, 99])
SUBNET, ROUTER, VENDOR, REQUESTED, LEASE, MESSAGE, SERVER, CLASS, GUID = (
    1, 3, 43, 50, 51, 53, 54, 60, 97)
DISCOVER, OFFER, REQUEST, ACK, NAK = 1, 2, 3, 5, 6

# What the board looks for in an answer: a PXE boot menu (discovery control,
# the prompt, and one entry, for a server of type 0) with this name in it.
MENU = b"Raspberry Pi Boot"
PXE = (bytes([6, 1, 3, 10, 4, 0]) + b"PXE" +
       bytes([9, 3 + len(MENU), 0, 0, len(MENU)]) + MENU + b"\xff")


def log(text):
    print(time.strftime("%H:%M:%S"), text, flush=True)


def parse_options(data):
    """DHCP's options, by number."""
    options = {}
    at = 0
    while at < len(data) and data[at] != 255:
        if data[at] == 0:
            at += 1
            continue
        if at + 1 >= len(data):
            break
        length = data[at + 1]
        options[data[at]] = data[at + 2:at + 2 + length]
        at += 2 + length
    return options


def is_pi4(options):
    """Whether a network loader asks, on a Raspberry Pi 4. Its GUID, after a
    byte for the kind, starts with the board's name."""
    return (options.get(CLASS, b"").startswith(b"PXEClient")
            and options.get(GUID, b"")[1:5] in (b"RPi4", b"4iPR"))


def client_address(server, mac):
    """The address for a device on the cable: always the same one."""
    first = int(LINK_LOCAL.network_address) + 256  # RFC 3927: not the first
    count = LINK_LOCAL.num_addresses - 512  # or the last 256
    address = ipaddress.ip_address(first + zlib.crc32(mac) % count)
    if address == server:
        address = ipaddress.ip_address(first + (zlib.crc32(mac) + 1) % count)
    return address


def dhcp_reply(packet, server):
    """The answer to a DHCP packet that came in on a network where this
    computer has the address `server`, or None."""
    if len(packet) < 240 or packet[0] != 1 or packet[236:240] != MAGIC:
        return None
    options = parse_options(packet[240:])
    message = options.get(MESSAGE)
    pi4 = is_pi4(options)
    alone = server in LINK_LOCAL
    mac = packet[28:34]
    if message == bytes([DISCOVER]):
        kind = OFFER
    elif message == bytes([REQUEST]) and alone:
        # With the server's address, it is the answer to that server's offer.
        if options.get(SERVER, server.packed) != server.packed:
            return None
        kind = ACK
    else:
        return None
    if not (alone or pi4):
        return None

    answer = []
    address = ipaddress.ip_address(0)
    if alone:
        address = client_address(server, mac)
        # The address it asks for, or the one it has and wants to keep.
        wanted = options.get(REQUESTED, packet[12:16])
        if kind == ACK and wanted != address.packed:
            kind = NAK
            address = ipaddress.ip_address(0)
        else:
            answer += [(LEASE, struct.pack("!I", 86400)),
                       (SUBNET, LINK_LOCAL.netmask.packed),
                       (ROUTER, server.packed)]
    if pi4 and kind != NAK:
        answer += [(CLASS, b"PXEClient"), (GUID, options[GUID]), (VENDOR, PXE)]
    answer = [(MESSAGE, bytes([kind])), (SERVER, server.packed)] + answer

    # The transaction, the flags and the hardware address are the client's.
    # siaddr, the server to load files from, is this one.
    reply = (bytes([2]) + packet[1:3] + b"\0" + packet[4:8] + b"\0\0" + packet[10:12] +
             b"\0\0\0\0" + address.packed + server.packed + packet[24:28] + packet[28:44] +
             bytes(64 + 128) + MAGIC)
    for number, value in answer:
        reply += bytes([number, len(value)]) + value
    # BOOTP's smallest packet: 300 bytes.
    return (reply + b"\xff").ljust(300, b"\0")


def interface_address(sock, interface):
    """This computer's address on a network, by the interface's number."""
    name = socket.if_indextoname(interface).encode()
    try:
        answer = fcntl.ioctl(sock, SIOCGIFADDR, name.ljust(40, b"\0"))
    except OSError:
        return None
    return ipaddress.ip_address(answer[20:24])


def listen(port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.IPPROTO_IP, IP_PKTINFO, 1)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    # On every address: macOS allows these ports only so.
    sock.bind(("", port))
    return sock


def receive(sock):
    """A packet, its sender, the interface it came in on, and this
    computer's address there (or None)."""
    packet, ancillary, _, sender = sock.recvmsg(2048, 256)
    for _, kind, data in ancillary:
        if kind == IP_PKTINFO:
            interface = struct.unpack("@I", data[:4])[0]
            return packet, sender, interface, interface_address(sock, interface)
    raise OSError("the system does not say where packets come from")


def serve_dhcp(sock):
    while True:
        packet, _, interface, server = receive(sock)
        if server is None:
            log(f"{socket.if_indextoname(interface)}: a device asks for an address, "
                "but this computer has none there yet; it will ask again")
            continue
        reply = dhcp_reply(packet, server)
        if reply is None:
            continue
        mac = packet[28:34].hex(":")
        name = socket.if_indextoname(interface)
        address = ipaddress.ip_address(reply[16:20])
        if server in LINK_LOCAL:
            log(f"{name}: {mac} gets the address {address}")
        else:
            log(f"{name}: told the Raspberry Pi {mac} to load from {server}")
        to = struct.pack("@I4s4s", interface, server.packed, bytes(4))
        try:
            sock.sendmsg([reply], [(socket.IPPROTO_IP, IP_PKTINFO, to)], 0,
                         ("255.255.255.255", 68))
        except OSError as error:
            log(f"{name}: could not answer: {error}")


# TFTP (RFC 1350), with the options for bigger blocks (RFC 2348) and for the
# size of a file (RFC 2349).
READ, DATA, ACKNOWLEDGE, ERROR, OPTIONS = 1, 3, 4, 5, 6
RESEND_AFTER = 0.5
GIVE_UP_AFTER = 10


def tftp_error(code, text):
    return struct.pack("!HH", ERROR, code) + text.encode() + b"\0"


def find_file(folder, name):
    """The file in `folder` that a request names, or None."""
    root = pathlib.Path(folder).resolve()
    try:
        path = (root / name.decode().lstrip("/")).resolve()
        return path if root in path.parents and path.is_file() else None
    except (ValueError, OSError):
        return None


def exchange(sock, packet, block):
    """Send a packet until the board acknowledges block `block`. False if it
    wants no more."""
    deadline = time.monotonic() + GIVE_UP_AFTER
    while time.monotonic() < deadline:
        sock.send(packet)
        resend = time.monotonic() + RESEND_AFTER
        while (left := resend - time.monotonic()) > 0:
            sock.settimeout(left)
            try:
                answer = sock.recv(1024)
            except socket.timeout:
                break
            if len(answer) < 4:
                continue
            kind, number = struct.unpack("!HH", answer[:4])
            if kind == ERROR:
                return False
            # An acknowledgement of an earlier block is not answered, or
            # every packet from then on would be sent twice.
            if kind == ACKNOWLEDGE and number == block:
                return True
    raise TimeoutError("it stopped answering")


def send_file(sock, folder, request):
    """Answer one request to read a file, on a socket connected to the board."""
    name, _mode, *rest = request[2:].split(b"\0")[:-1]
    shown = name.decode(errors="replace")
    path = find_file(folder, name)
    if path is None:
        # Not a problem: it looks for many files that it can do without.
        log(f"  no {shown!a}")
        sock.send(tftp_error(1, "no such file"))
        return
    with path.open("rb") as file:
        size = path.stat().st_size
        block_size = 512
        accepted = b""
        for option, value in zip(rest[::2], rest[1::2]):
            option = option.lower()
            if option == b"blksize" and value.isdigit() and int(value) >= 8:
                # What fits in an Ethernet frame.
                block_size = min(int(value), 1468)
                accepted += b"blksize\0%d\0" % block_size
            elif option == b"tsize":
                accepted += b"tsize\0%d\0" % size
        start = time.monotonic()
        # The board often asks only for the size first, and stops there.
        if accepted and not exchange(sock, struct.pack("!H", OPTIONS) + accepted, 0):
            return
        block = 0
        while True:
            data = file.read(block_size)
            block = (block + 1) % 65536
            if not exchange(sock, struct.pack("!HH", DATA, block) + data, block):
                log(f"  {shown}: the board stopped loading it")
                return
            if len(data) < block_size:
                break
        seconds = time.monotonic() - start
        log(f"  {shown}: {size / 1e6:.1f} MB in {seconds:.1f} s")


def transfer(folder, request, sender, interface, server):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        if DARWIN:
            # Several networks can have the addresses that start with 169.254.
            sock.setsockopt(socket.IPPROTO_IP, IP_BOUND_IF, interface)
        sock.bind((str(server), 0))
        sock.connect(sender)
        try:
            send_file(sock, folder, request)
        except (OSError, ValueError) as error:
            log(f"  {sender[0]}: {error}")


def serve_tftp(sock, folder):
    while True:
        request, sender, interface, server = receive(sock)
        if server is None or len(request) < 2:
            continue
        if struct.unpack("!H", request[:2])[0] == READ:
            threading.Thread(target=transfer, args=(folder, request, sender, interface, server),
                             daemon=True).start()


def main():
    default = pathlib.Path(__file__).resolve().parent.parent / "target/pi/boot"
    if len(sys.argv) > 2 or sys.argv[1:2] == ["--help"]:
        sys.exit(__doc__.strip())
    folder = pathlib.Path(sys.argv[1] if len(sys.argv) == 2 else default)
    if not (folder / "start4.elf").is_file():
        sys.exit(f"{folder} has no files for a Raspberry Pi: run tools/build-pi-files.sh")
    try:
        dhcp, tftp = listen(67), listen(69)
    except OSError as error:
        sys.exit(f"cannot listen on ports 67 and 69: {error}. Is Internet Sharing on, or this "
                 "running already?")
    threading.Thread(target=serve_tftp, args=(tftp, folder), daemon=True).start()
    log(f"waiting for a Raspberry Pi 4 to boot from {folder}")
    try:
        serve_dhcp(dhcp)
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
