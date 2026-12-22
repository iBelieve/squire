#!/usr/bin/env python3
"""Send a Raspberry Pi 4 that starts over a network cable what
tools/build-pi-files.sh built, from this computer. Runs until it is stopped,
and sends what the folder holds each time the board starts.

    pi-boot-server.py [DIR]     DIR: target/pi/boot by default

The board's firmware loads its files with TFTP. tools/make-pi-setup-card.sh
stores in the board where from: this computer has the address in
tools/pi-network.sh on the cable.

It listens on port 69, on every network that this computer is on; anyone
there can read the files in DIR. macOS lets anyone listen on that port. On
Linux, run it as root.
"""

import pathlib
import socket
import struct
import sys
import threading
import time


def log(text):
    print(time.strftime("%H:%M:%S"), text, flush=True)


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


def listen(port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    # On every address: macOS allows this port only so.
    sock.bind(("", port))
    return sock


def transfer(folder, request, sender):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        try:
            sock.connect(sender)
            send_file(sock, folder, request)
        except (OSError, ValueError) as error:
            log(f"  {sender[0]}: {error}")


def serve(sock, folder):
    while True:
        request, sender = sock.recvfrom(2048)
        if request[:2] == struct.pack("!H", READ):
            threading.Thread(target=transfer, args=(folder, request, sender), daemon=True).start()


def main():
    default = pathlib.Path(__file__).resolve().parent.parent / "target/pi/boot"
    if len(sys.argv) > 2 or sys.argv[1:2] == ["--help"]:
        sys.exit(__doc__.strip())
    folder = pathlib.Path(sys.argv[1] if len(sys.argv) == 2 else default)
    if not (folder / "start4.elf").is_file():
        sys.exit(f"{folder} has no files for a Raspberry Pi: run tools/build-pi-files.sh")
    try:
        sock = listen(69)
    except OSError as error:
        sys.exit(f"cannot listen on port 69: {error}. Is this running already?")
    log(f"waiting for a Raspberry Pi 4 to load {folder}")
    try:
        serve(sock, folder)
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
