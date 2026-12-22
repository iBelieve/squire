#!/usr/bin/env python3
"""Show the log of a Raspberry Pi that runs Squire, over the local network.

    tools/pi-log.py [--restart] [--for SECONDS] [--to ADDRESS]

The kernel broadcasts its log if `log-to-network` is on its command line
(SQUIRE_CMDLINE for tools/make-pi-card.sh). This prints what it still has of it (the
last 64 KiB), then what comes, until Ctrl-C. Notes about the connection go to
stderr, in brackets. Needs only Python, on macOS or Linux.

    --restart         first restart the Pi, even after its kernel panicked;
                      needs `restart-from-network` on the command line
    --for SECONDS     stop after so long
    --to ADDRESS      send requests to this address, not to everything on
                      every network this computer is connected to

Nothing in this is protected: use it on a network you trust.
"""

import argparse
import codecs
import socket
import struct
import sys
import time

# As in kernel/src/netlog.rs.
PORT = 6666
MAGIC = b"SqLg"
HEADER = struct.Struct(">4sIQ")

# How long to wait for what is missing before going on without it.
MISSING_AFTER = 1.5
# The kernel sends something every second.
SILENT_AFTER = 5
IP_BOUND_IF = 25  # on macOS


def note(text):
    sys.stdout.flush()
    print(f"[{text}]", file=sys.stderr, flush=True)


class Printer:
    """Prints the log, without what could control the terminal."""

    def __init__(self):
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.in_line = False

    def text(self, data):
        text = self.decoder.decode(data).replace("\r", "")
        text = "".join(c if c in "\n\t\b" or c.isprintable() else "\ufffd" for c in text)
        if text:
            sys.stdout.write(text)
            sys.stdout.flush()
            self.in_line = not text.endswith("\n")

    def note(self, text):
        if self.in_line:
            sys.stdout.write("\n")
            self.in_line = False
        note(text)


class Pi:
    """The log of one Raspberry Pi, put together from its packets."""

    def __init__(self, request, printer):
        self.request = request
        self.printer = printer
        self.boot = None
        self.position = 0
        # What came after something that is missing: where it starts, and it.
        self.waiting = {}
        self.missing_since = None
        self.last_heard = None

    def packet(self, boot, start, text, now):
        if self.last_heard is None:
            self.printer.note("hearing from the Pi")
        elif boot != self.boot:
            self.printer.note("the Pi started again")
        elif self.is_silent(now):
            self.printer.note("the Pi is back")
        if boot != self.boot:
            self.boot, self.position = boot, 0
            self.waiting, self.missing_since = {}, None
        self.last_heard = now

        if len(text) > len(self.waiting.get(start, b"")):
            self.waiting[start] = text
        self.show()
        if not self.waiting:
            self.missing_since = None
        elif self.missing_since is None:
            self.missing_since = now
            self.request(b"squire log")

    def show(self):
        """Print what follows on what is printed already."""
        for start in sorted(self.waiting):
            if start > self.position:
                break
            text = self.waiting.pop(start)[self.position - start :]
            self.position += len(text)
            self.printer.text(text)

    def is_silent(self, now):
        return self.last_heard is not None and now - self.last_heard > SILENT_AFTER

    def tick(self, now):
        """Go on without what is missing, if it does not come."""
        if self.missing_since is not None and now - self.missing_since > MISSING_AFTER:
            start = min(self.waiting)
            self.printer.note(f"{start - self.position} bytes of the log are gone")
            self.position = start
            self.missing_since = None
            self.show()
            if self.waiting:
                self.missing_since = now


def parse(data):
    """The boot, the place in the log and the text in a packet, if it is one."""
    if len(data) < HEADER.size or not data.startswith(MAGIC):
        return None
    _, boot, start = HEADER.unpack_from(data)
    return boot, start, data[HEADER.size :]


def listen():
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    if sys.platform == "darwin":
        # There, this is what lets several of these run at once.
        udp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    try:
        udp.bind(("", PORT))
    except OSError as e:
        sys.exit(f"cannot listen on UDP port {PORT}: {e}")
    udp.settimeout(0.2)
    return udp


def send(what, address):
    """Send a request to `address`, or broadcast it on each network interface:
    by itself, a broadcast only goes out on the main one, and the Pi's cable
    may be in another."""
    interfaces = [None] if address else socket.if_nameindex()
    errors = []
    for interface in interfaces:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            try:
                if interface:
                    index, name = interface
                    udp.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
                    if sys.platform == "darwin":
                        udp.setsockopt(socket.IPPROTO_IP, IP_BOUND_IF, index)
                    else:
                        udp.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, name.encode() + b"\0")
                udp.sendto(what, (address or "255.255.255.255", PORT))
            except OSError as e:
                # Many interfaces have no address, or cannot broadcast.
                errors.append(e)
    if len(errors) == len(interfaces):
        note(f"cannot send to the Pi: {errors[0] if errors else 'no network'}")


def packets(udp, seconds):
    """Each packet of the log that comes within `seconds`, or None when
    nothing came for a moment."""
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            yield parse(udp.recvfrom(2048)[0])
        except socket.timeout:  # not yet a TimeoutError in the Python of macOS
            yield None


def restart(udp, request):
    """Ask the Pi to restart until it does. A request can get lost, but one
    too many would restart it twice, so ask again only when the same boot is
    still heard from. Returns the first packet of the new boot."""
    first = None
    asked = 0
    for packet in packets(udp, 60):
        now = time.monotonic()
        if packet is None:
            continue
        if first is None:
            first = packet[0]
        if packet[0] != first:
            return packet
        if now - asked > 1:
            if not asked:
                note("asking the Pi to restart")
            request(b"squire restart")
            asked = now
    if first is None:
        sys.exit("heard nothing from a Pi for a minute, so there is nothing to restart")
    sys.exit("the Pi did not start again: is restart-from-network on its command line?")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter, usage=argparse.SUPPRESS
    )
    parser.add_argument("--restart", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--for", dest="seconds", type=float, default=float("inf"), help=argparse.SUPPRESS)
    parser.add_argument("--to", help=argparse.SUPPRESS)
    options = parser.parse_args()

    udp = listen()

    def request(what):
        send(what, options.to)

    pi = Pi(request, Printer())
    if options.restart:
        pi.packet(*restart(udp, request), time.monotonic())
    said_silent = False
    started = time.monotonic()
    for packet in packets(udp, options.seconds):
        now = time.monotonic()
        if packet:
            pi.packet(*packet, now)
            said_silent = False
        pi.tick(now)
        if pi.last_heard is None and not said_silent and now - started > SILENT_AFTER:
            note(
                "nothing from a Pi yet: it has to be on this network, with log-to-network on its "
                "command line, and this computer's firewall has to let Python listen"
            )
            said_silent = True
        elif pi.is_silent(now) and not said_silent:
            pi.printer.note("nothing from the Pi for 5 seconds")
            said_silent = True


if __name__ == "__main__":
    try:
        main()
    except (KeyboardInterrupt, BrokenPipeError):
        pass
