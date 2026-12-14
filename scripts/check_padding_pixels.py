"""Verify all decoded pictures, including the artificially padded streams."""
import hashlib
import os
from pathlib import Path
import subprocess


def decode(path, demuxer):
    output = subprocess.check_output([
        "ffmpeg", "-v", "error", "-xerror", "-f", demuxer, "-i", str(path),
        "-pix_fmt", "yuv420p", "-f", "framemd5", "-"
    ])
    return [line.split(b",")[-1].strip() for line in output.splitlines()
            if not line.startswith(b"#")]


def main():
    root = Path(os.environ["CORPUS"])
    for scene in ["gaming", "text"]:
        for extension in ["h264", "openh264", "hevc", "obu"]:
            media = root / f"nbr-{scene}.{extension}"
            count = len(Path(f"{media}.sizes").read_text().split())
            assert count > 0
            demuxer = "h264" if extension == "openh264" else extension
            frames = decode(media, demuxer)
            assert len(frames) == count
            for variant in ["padded", "stripped"]:
                assert frames == decode(f"{media}.{variant}", demuxer), (media, variant)
            print(scene, extension, count, hashlib.sha256(b"".join(frames)).hexdigest(), flush=True)


if __name__ == "__main__":
    main()
