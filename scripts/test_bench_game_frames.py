import io
import tempfile
import unittest
from pathlib import Path

from bench_game_frames import compare, read_trace


def replay(stall=False):
    lines = ["Application,ProcessID,SwapChainAddress,Dropped,MsBetweenPresents,MsBetweenDisplayChange"]
    lines.append("Game.exe,10,0x1,0,500,500")
    for frame in range(300):
        dropped = stall and 100 <= frame < 105
        duration = 0 if dropped else 60 if stall and frame == 105 else 10
        lines.append(f"Game.exe,10,0x1,{int(dropped)},10,{duration}")
    return "\n".join(lines)


class GameFrames(unittest.TestCase):
    def test_equal_submission_rate_can_hide_a_display_stall(self):
        baseline = read_trace(io.StringIO(replay()))
        stalled = read_trace(io.StringIO(replay(True)))
        self.assertEqual(stalled["submitted"], baseline["submitted"])
        self.assertEqual(stalled["submitted"]["fps"], 100)
        self.assertEqual(stalled["displayed"]["max_ms"], 60)
        self.assertEqual(stalled["displayed"]["fps"], 98.33)
        self.assertEqual(stalled["dropped_percent"], 1.661)

    def test_rejects_mixed_and_invalid_traces(self):
        for row in ["Game.exe,11,0x1,0,10,10", "Game.exe,10,0x2,0,10,10",
                    "Game.exe,10,0x1,0,nan,10", "Game.exe,10,0x1,0,10,0"]:
            with self.subTest(row=row), self.assertRaises(ValueError):
                read_trace(io.StringIO(replay() + "\n" + row))

    def test_three_short_runs_cannot_pass_as_a_minute(self):
        with tempfile.TemporaryDirectory() as folder:
            paths = {name: Path(folder) / f"{name}.csv" for name in ("local", "stream", "lab")}
            for path in paths.values():
                path.write_text(replay(), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "expected 60s"):
                compare(paths)
            self.assertEqual(compare(paths, seconds=3)["lab"]["seconds"], 3)

    def test_rejects_mismatched_comparisons(self):
        with tempfile.TemporaryDirectory() as folder:
            local, lab = (Path(folder) / name for name in ("local.csv", "lab.csv"))
            local.write_text(replay(), encoding="utf-8-sig")
            for text in [replay().replace("Game.exe", "Other.exe"),
                         "\n".join(replay().splitlines()[:-40])]:
                lab.write_text(text, encoding="utf-8")
                with self.assertRaises(ValueError):
                    compare({"local": local, "lab": lab}, seconds=3)
