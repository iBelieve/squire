"""The real zlib, for the tests in main.rs.

    judge.py make PATH    makes gzip files of the file PATH, in every way that
                          zlib can: PATH.0, PATH.1, ...
    judge.py read         takes apart each gzip file whose path is on stdin, and
                          prints a line for each: the size and checksum of what
                          was in it, or `damaged`
    judge.py inflate      does so with compressed data without gzip's header and
                          checksum, and whatever comes after it
"""

import sys
import zlib

GZIP = 16


def make(path):
    with open(path, "rb") as file:
        data = file.read()
    ways = [(level, 15, 8, zlib.Z_DEFAULT_STRATEGY) for level in (0, 1, 6, 9)]
    ways += [(6, 15, 8, strategy) for strategy in (zlib.Z_FIXED, zlib.Z_HUFFMAN_ONLY, zlib.Z_RLE, zlib.Z_FILTERED)]
    # Blocks of few symbols, and repeats from close by.
    ways += [(6, 9, 1, zlib.Z_DEFAULT_STRATEGY)]
    for number, (level, window, memory, strategy) in enumerate(ways):
        packer = zlib.compressobj(level, zlib.DEFLATED, GZIP + window, memory, strategy)
        middle = len(data) // 3
        out = packer.compress(data[:middle])
        # An empty stored block, wherever a byte ends.
        out += packer.flush(zlib.Z_SYNC_FLUSH)
        out += packer.compress(data[middle:]) + packer.flush()
        with open(f"{path}.{number}", "wb") as file:
            file.write(out)


def unpack(data):
    out = b""
    while True:
        reader = zlib.decompressobj(GZIP + 15)
        out += reader.decompress(data)
        if not reader.eof:
            raise zlib.error("it ends too soon")
        data = reader.unused_data.lstrip(b"\0")
        if not data:
            return out


def inflate(data):
    reader = zlib.decompressobj(-15)
    out = reader.decompress(data)
    if not reader.eof:
        raise zlib.error("it ends too soon")
    return out


def read(path, unpack):
    with open(path, "rb") as file:
        data = file.read()
    try:
        out = unpack(data)
        return f"{len(out)} {zlib.crc32(out)}"
    except zlib.error:
        return "damaged"


if sys.argv[1] == "make":
    make(sys.argv[2])
else:
    for line in sys.stdin:
        print(read(line.rstrip("\n"), inflate if sys.argv[1] == "inflate" else unpack))
