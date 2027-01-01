"""Exercise both AV2 workers, including a midstream bitrate change and fresh join."""
import struct
import subprocess
import sys
from pathlib import Path


def words(*values):
    return struct.pack(f"<{len(values)}I", *values)


def run(worker, mode, payload):
    return subprocess.run(
        [worker, mode], cwd=worker.parent, input=payload, stdout=subprocess.PIPE,
        check=True, timeout=90,
    ).stdout


def main(worker):
    width, height = 640, 360
    frame_size = width * height * 3 // 2
    source = bytearray(words(width, height, 60, 2200))
    for i in range(12):
        source += words(2200 if i < 5 else 1400, i == 7)
        source += bytes(
            180 if (x + i*6) % 220 < 60 and (y + i*3) % 120 < 80 else 30
            for y in range(height) for x in range(width)
        )
        source += bytes([128]) * (width * height // 2)

    output = run(worker, "encode", source)
    units = []
    while output:
        size, key = struct.unpack_from("<IB", output)
        if not 0 < size <= len(output) - 5 or (len(units) in (0, 7) and not key):
            raise ValueError("Invalid packet or missing random access frame")
        units.append(words(size) + output[5:5+size])
        output = output[5+size:]
    if len(units) != 12:
        raise ValueError("Expected 12 encoded frames")

    decoded = run(worker, "decode", b"".join(units))
    after_join = run(worker, "decode", b"".join(units[7:]))
    stride = 8 + frame_size
    if len(decoded) != 12 * stride or decoded[7*stride:] != after_join:
        raise ValueError("Fresh decoder did not reproduce all five frames")
    if any(decoded[i:i+8] != words(width, height) for i in range(0, len(decoded), stride)):
        raise ValueError("Wrong dimensions")
    if decoded[:stride] == decoded[stride:2*stride]:
        raise ValueError("Frozen picture")
    print("Decoded 12 frames. Fresh join matched the last 5 frames byte for byte.")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
