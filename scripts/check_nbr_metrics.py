"""Check the NVENC benchmark's metric graph with a known lossy control."""
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

source = Path("crates/nanoctl-agent/src/windows_nvenc.rs").read_text()
original = re.search(r'"(\[0:v\]format=[^"]*ssim;[^"]*psnr)"', source)[1]
split = ("[0:v]format=yuv420p,split[r1][r2];"
         "[1:v]format=yuv420p,split[d1][d2];"
         "[d1][r1]ssim;[d2][r2]psnr")
renderer = source[source.index("fn make_scrolling_frame"):source.index("type SceneRenderer")]
control = """
fn main() {
    use std::io::Write;
    let mut buf = vec![0; 1920 * 1080 * 4];
    let mut writer = std::io::stdout().lock();
    let draw = if std::env::args().nth(1).unwrap() == "gaming" {
        make_gaming_frame
    } else {
        make_scrolling_frame
    };
    for frame in 0..120 {
        draw(frame, 1920, 1080, &mut buf);
        writer.write_all(&buf).unwrap();
    }
}
"""
with TemporaryDirectory() as directory:
    path = Path(directory)
    (path / "scene.rs").write_text(renderer + control)
    subprocess.run(["rustc", "-O", "scene.rs"], cwd=path, check=True)
    for scene in ["gaming", "scrolling"]:
        with (path / "input.bgra").open("wb") as raw:
            subprocess.run(["./scene", scene], cwd=path, stdout=raw, check=True)
        ffmpeg = ["ffmpeg", "-hide_banner", "-f", "rawvideo", "-pix_fmt", "bgra",
                  "-s", "1920x1080", "-r", "60", "-i", "input.bgra"]
        for codec in ["libx264", "libx265"]:
            subprocess.run(ffmpeg + ["-v", "error", "-y", "-c:v", codec, "-pix_fmt", "yuv420p",
                                      "-preset", "ultrafast", "-crf", "28", "lossy.mkv"],
                           cwd=path, check=True, capture_output=True)
            for name, graph in [("submitted", original), ("split", split)]:
                result = subprocess.run(ffmpeg + ["-r", "60", "-i", "lossy.mkv", "-lavfi", graph,
                                                  "-f", "null", "-"], cwd=path, check=True,
                                        text=True, capture_output=True)
                assert re.search(r"frame=\s*120\b", result.stderr)
                print(scene, codec, name, re.search(r"SSIM .*?All:(\S+)", result.stderr)[1],
                      re.search(r"PSNR .*?average:(\S+)", result.stderr)[1], flush=True)
