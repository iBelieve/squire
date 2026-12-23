#!/usr/bin/env python3
"""The far end of the network test (tools/qemu-test.sh): an HTTPS, a DNS and
a time server on the host's loopback, which QEMU's user networking puts at
10.0.2.2 for the guest. Nothing reaches the internet.

    net-test-server.py CERT KEY DIR

CERT and KEY (PEM) are the HTTPS server's certificate for squire.test. The
server writes its ports to DIR/ports ("HTTPS DNS TIME"), each DNS question
it gets to DIR/dns.log, and each HTTP request line and header to
DIR/http.log, with a line "connected" before each connection's. It serves
until killed.

DNS: squire.test, wrong-name.test and time.test are 10.0.2.2; every other name
does not exist. Time: NTP, with the host's time. HTTPS: GET /hello answers a few lines of text, GET /slow two
lines two seconds apart, and POST /echo what it got; anything else is a 404.
"""

import http.server
import os
import socket
import ssl
import struct
import sys
import threading
import time

ADDRESS = bytes([10, 0, 2, 2])
NAMES = {"squire.test", "wrong-name.test", "time.test"}
BODY = b"hello from the Squire test server\nsecond line\nthird line\n"


def main():
    cert, key, out = sys.argv[1:4]

    def log(name, line):
        with open(os.path.join(out, name), "a", encoding="utf-8") as f:
            f.write(line + "\n")

    class Handler(http.server.BaseHTTPRequestHandler):
        # Connections stay open for more requests.
        protocol_version = "HTTP/1.1"

        def setup(self):
            super().setup()
            log("http.log", "connected")

        def do_GET(self):
            log("http.log", self.requestline)
            for name, value in self.headers.items():
                log("http.log", f"{name}: {value}")
            if self.path == "/slow":
                self.answer_slowly()
            else:
                self.answer(BODY if self.path == "/hello" else None)

        def do_POST(self):
            sent = self.rfile.read(int(self.headers["Content-Length"]))
            kind, extra = self.headers["Content-Type"], self.headers["X-Test"]
            text = f"{len(sent)} bytes of {kind}, X-Test {extra}: ".encode() + sent + b"\n"
            self.answer(text if self.path == "/echo" else None)

        def answer_slowly(self):
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for line in (b"first\n", b"second\n"):
                self.wfile.write(b"%x\r\n%s\r\n" % (len(line), line))
                time.sleep(2)
            self.wfile.write(b"0\r\n\r\n")

        def answer(self, body):
            self.send_response(404 if body is None else 200)
            body = body or b"not found\n"
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    https = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    https.socket = context.wrap_socket(https.socket, server_side=True)

    dns = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    dns.bind(("127.0.0.1", 0))

    def serve_dns():
        while True:
            query, peer = dns.recvfrom(512)
            try:
                reply, name = answer(query)
            except (IndexError, struct.error, UnicodeDecodeError):
                continue
            log("dns.log", name)
            dns.sendto(reply, peer)

    ntp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    ntp.bind(("127.0.0.1", 0))

    def serve_time():
        while True:
            request, peer = ntp.recvfrom(512)
            if len(request) >= 48:
                ntp.sendto(time_answer(request), peer)

    threading.Thread(target=serve_dns, daemon=True).start()
    threading.Thread(target=serve_time, daemon=True).start()
    ports = os.path.join(out, "ports")
    with open(ports + ".tmp", "w", encoding="utf-8") as f:
        f.write(f"{https.server_address[1]} {dns.getsockname()[1]} {ntp.getsockname()[1]}\n")
    os.rename(ports + ".tmp", ports)
    https.serve_forever()


def time_answer(request):
    """The answer to an NTP request: version 4, from a server with a clock."""
    since_1900 = time.time() + 2_208_988_800
    now = struct.pack(">II", int(since_1900), int(since_1900 % 1 * 2**32))
    return struct.pack(">BB22x", 0x24, 1) + request[40:48] + now + now


def answer(query):
    """The reply to a DNS query, and the name it asked for."""
    (ident, _flags, _questions) = struct.unpack(">HHH", query[:6])
    at, labels = 12, []
    while query[at]:
        labels.append(query[at + 1 : at + 1 + query[at]].decode("ascii"))
        at += 1 + query[at]
    question = query[12 : at + 5]
    qtype = struct.unpack(">H", query[at + 1 : at + 3])[0]
    name = ".".join(labels).lower()
    if name in NAMES and qtype == 1:
        header = struct.pack(">HHHHHH", ident, 0x8180, 1, 1, 0, 0)
        record = b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4) + ADDRESS
        return header + question + record, name
    rcode = 3 if name not in NAMES else 0
    header = struct.pack(">HHHHHH", ident, 0x8180 | rcode, 1, 0, 0, 0)
    return header + question, name


if __name__ == "__main__":
    main()
