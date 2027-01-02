"""Offline regression tests. No GUI processes are started."""

import csv
import json
import os
import re
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime
from io import StringIO
from pathlib import Path
from unittest.mock import Mock, patch

import bench
import report
import workload


class MatrixTests(unittest.TestCase):
    def cases(self, *args):
        return bench.scenarios(bench.parse_args(["--list", *args]))

    def test_original_controls(self):
        cases = self.cases("--cases", "probe", "--history", "30000", "--tabs", "8")
        self.assertEqual([c["probe"] for c in cases], list("ABCDEF"))
        self.assertEqual(
            [(c["tabs"], c["lines"], c["live"], c["show"]) for c in cases],
            [(1, 100, False, True), (8, 100, False, True), (8, 30100, False, True),
             (8, 30100, True, True), (8, 30100, True, False), (8, 30100, False, False)],
        )

    def test_grid_is_independent(self):
        cases = self.cases("--cases", "probe", "switch", "resize", "--probes", "E",
                           "--tabs", "32,8,8", "--history", "3500,100000")
        self.assertEqual(len(cases), 12)
        self.assertEqual([c["lines"] for c in cases[:4]], [3600, 3600, 100100, 100100])
        self.assertEqual([c["tabs"] for c in cases[4:8]], [8, 32, 8, 32])
        self.assertEqual([(c["tabs"], c["styled"]) for c in cases[-4:]],
                         [(1, False), (1, True)] * 2)
        self.assertEqual(len(self.cases()), 78)
        self.assertEqual(len(self.cases("--quick")), 27)

    def test_background_load_of_echo(self):
        cases = self.cases("--cases", "echo", "--tabs", "4", "--history", "3500,30000")
        self.assertEqual([(c["history"], c["live"], c["flood"]) for c in cases],
                         [(30000, False, False), (30000, True, True)])

    def test_memory_cases(self):
        cases = self.cases("--cases", "fill", "clear", "sync", "fonts", "--tabs", "4,8",
                           "--history", "3500,30000")
        self.assertEqual([(c["kind"], c["tabs"], c["history"], c["rows"]) for c in cases], [
            ("fill", 8, 30000, 25), ("fill", 8, 30000, 30), ("fill", 8, 30000, 35),
            ("fill", 8, 30000, 40), ("clear", 8, 30000, 30), ("sync", 1, 3500, 30),
            ("fonts", 1, 30000, 30),
        ])

    def test_synchronized_output_is_one_update(self):
        text = workload.output("sync", 3)
        self.assertTrue(text.startswith("\x1b[?2026h") and text.endswith("\x1b[?2026l"))
        self.assertEqual(text[8:-8], workload.output("ascii", 3))

    def test_styled_lines_fill_the_same_width_as_plain_resize_lines(self):
        line = re.sub(r"\x1b\[\d+m", "", workload.styled_lines(7, 1)).rstrip("\n")
        self.assertEqual(sum(2 if ord(ch) > 255 else 1 for ch in line), 95)

    def test_output_sizes_and_frames(self):
        cases = self.cases("--cases", "ascii", "split", "--lines", "100,10000")
        self.assertEqual([c["lines"] for c in cases], [100, 10000] * 2)
        self.assertEqual(len(workload.output("ascii", 100).splitlines()), 100)
        self.assertIn("日本語", workload.output("ansi", 1))
        self.assertEqual(workload.output("tui", 5).count("\x1b[24;1H"), 5)

    def test_alternating_pairs(self):
        plan = list(bench.trials([{}, {}], ["a", "b"], 2))
        self.assertEqual([(i, b) for _, i, b in plan], [
            (0, "a"), (0, "b"), (1, "a"), (1, "b"),
            (1, "b"), (1, "a"), (0, "b"), (0, "a"),
        ])

    def test_limits(self):
        for flag, bad in [("--tabs", "1"), ("--tabs", "33"), ("--history", "100001"),
                          ("--seconds", "0"), ("--repeat", "-1"), ("--lines", "0")]:
            with self.subTest(flag=flag), redirect_stderr(StringIO()), self.assertRaises(SystemExit):
                self.cases(flag, bad)


class StatisticsTests(unittest.TestCase):
    def test_nearest_rank_and_primary_metric(self):
        sample = {"timers": [3, 1, 2], "spans": list(range(20, 0, -1))}
        result = bench.summarize({"kind": "switch"}, sample)
        self.assertEqual(result["speed"], 19)
        self.assertEqual(result["spans_p50"], 10)
        self.assertEqual(result["spans_max"], 20)
        self.assertEqual(bench.summarize({"kind": "monitor"}, sample)["speed"], 3)

    def test_throughput_per_pane(self):
        metrics = bench.summarize({"kind": "split", "lines": 1000},
                                  {"panes": 4, "elapsed_ms": 200})
        self.assertEqual(metrics["per_second"], 20000)

    def test_paint_times_within_period_across_midnight(self):
        log = "\n".join(
            f"{t}  DEBUG  wezterm_gui::termwindow::render::paint > paint_impl elapsed={d}, fps=9"
            for t, d in [("23:59:58.000", "9ms"), ("23:59:59.500", "850.5µs"),
                         ("00:00:00.250", "1.5ms"), ("00:00:02.000", "7ms")]
        ) + "\n00:00:00.300  DEBUG  x > paint_impl before call_draw elapsed=3ms"
        period = datetime(2027, 1, 1, 23, 59, 59), datetime(2027, 1, 2, 0, 0, 1)
        self.assertEqual(bench.paint_times(log, *period), [0.8505, 1.5])

    def test_background_throughput_of_flood(self):
        sample = {"spans": [16], "background_lines": 5000, "elapsed_ms": 2000}
        result = bench.summarize({"kind": "echo", "flood": True}, sample)
        self.assertEqual((result["speed"], result["per_second"]), (16, 2500))
        self.assertNotIn("per_second", bench.summarize({"kind": "echo"}, sample))

    def test_clear_has_no_output_rate(self):
        sample = {"panes": 8, "elapsed_ms": 20}
        self.assertNotIn("per_second", bench.summarize({"kind": "clear", "lines": 9}, sample))
        self.assertIn("per_second", bench.summarize({"kind": "fill", "lines": 9}, sample))

    def test_scroll_uses_paint_time(self):
        result = bench.summarize({"kind": "scroll"}, {"timers": [1], "paints": [4, 2]})
        self.assertEqual(result["speed"], 4)
        with self.assertRaises(ValueError):
            bench.summarize({"kind": "scroll"}, {"timers": [1], "paints": []})

    def test_invalid_samples(self):
        with self.assertRaises(ValueError):
            bench.summarize({"kind": "title"}, {"spans": []})
        with self.assertRaises(ValueError):
            bench.summarize({"kind": "monitor"}, {})
        with self.assertRaises(ValueError):
            bench.summarize({"kind": "ascii"}, {"elapsed_ms": 0})


class CaptureTests(unittest.TestCase):
    def test_no_marker_after_gui_exit(self):
        with tempfile.TemporaryDirectory() as temp:
            proc = Mock(returncode=1)
            proc.poll.return_value = 1
            with self.assertRaisesRegex(RuntimeError, "GUI exited"):
                bench.capture(proc, Path(temp), 0, Mock(), 5)

    def test_error_reported_by_controller(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            (folder / "ready.json").write_text('{"panes": 1}', encoding="utf-8")
            (folder / "result.json").write_text('{"error": "stalled"}', encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "stalled"):
                bench.capture(Mock(), folder, 0, Mock(), 5)

    def test_growth_peak_ignores_the_startup(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            proc = Mock()
            proc.poll.return_value = None
            # Startup peak, ready, held output, done, settled
            usage = iter([900, 100, 170, 120, 110])

            def read():
                private = next(usage)
                if private == 900:
                    (folder / "ready.json").write_text('{"panes": 1}', encoding="utf-8")
                elif private == 170:
                    (folder / "result.json").write_text('{"spans": []}', encoding="utf-8")
                return {"private": private, "rss": 1, "cpu_s": 0}

            clock = Mock(side_effect=range(20))
            with patch.object(bench.time, "perf_counter", clock), patch.object(bench.time, "sleep"):
                result, _ = bench.capture(proc, folder, 0, read, 100)
            self.assertEqual((result["growth"], result["growth_peak"]), (10, 70))

    def test_excessive_memory_stops_the_trial(self):
        with tempfile.TemporaryDirectory() as temp:
            proc = Mock()
            proc.poll.return_value = None
            read = Mock(return_value={"private": bench.MAX_PRIVATE_MIB + 1, "rss": 1})
            start = bench.time.perf_counter()
            with self.assertRaisesRegex(RuntimeError, "exceeded 4096 MiB"):
                bench.capture(proc, Path(temp), start, read, 5)

    def test_timeout_waiting_for_results(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            (folder / "ready.json").write_text('{"panes": 1}', encoding="utf-8")
            proc = Mock()
            proc.poll.return_value = None
            with patch.object(bench.time, "perf_counter", side_effect=[0.1, 6]):
                with self.assertRaisesRegex(TimeoutError, "result.json"):
                    bench.capture(proc, folder, 0, Mock(), 5)


@unittest.skipUnless(sys.platform == "darwin", "Requires libproc")
class MacCounterTests(unittest.TestCase):
    def test_cpu_time_is_in_seconds(self):
        import macos

        with macos.counters(os.getpid()) as read:
            first, start = read()["cpu_s"], bench.time.process_time()
            while bench.time.process_time() - start < 0.3:
                pass
            # Without the timebase, Apple silicon would report 1/42 of this.
            self.assertAlmostEqual(read()["cpu_s"] - first, 0.3, delta=0.1)

    def test_footprint_follows_allocations(self):
        import macos

        with macos.counters(os.getpid()) as read:
            before = read()
            block = bytearray(b"x") * (64 << 20)
            after = read()
            self.assertAlmostEqual(after["private"] - before["private"], 64, delta=8)
            self.assertGreaterEqual(after["peak_private"], after["private"])
            del block

    def test_missing_process(self):
        import macos

        with macos.counters(2**31 - 1) as read, self.assertRaises(OSError):
            read()


class ReportTests(unittest.TestCase):
    def test_failure_is_retained_and_export_is_self_contained(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "test.html"
            args = ["--gui", __file__, "--output", str(path), "--quick", "--cases", "ascii", "ansi"]
            error = "</script><script>alert(1)</script>"
            sample = dict(private=10, rss=12, speed=20, history=984)
            with patch.object(bench.sys, "platform", "win32"), patch.object(
                bench, "run", side_effect=[RuntimeError(error), sample]
            ), redirect_stdout(StringIO()), redirect_stderr(StringIO()):
                self.assertEqual(bench.main(args), 1)
            data = json.loads(path.with_suffix(".json").read_text(encoding="utf-8"))
            self.assertEqual(len(data["runs"]), 2)
            self.assertEqual(data["runs"][0]["error"], error)
            html = path.read_text(encoding="utf-8")
            self.assertNotIn(error, html)
            self.assertNotIn("{{DATA}}", html)
            self.assertNotIn("<script src=", html)
            self.assertIn(r"\u003c/script>", html)
            with path.with_suffix(".csv").open(encoding="utf-8-sig") as f:
                rows = list(csv.DictReader(f))
            self.assertEqual(rows[1]["history"], "1000")
            self.assertEqual(rows[1]["retained_lines"], "984")
            with self.assertRaises(FileExistsError):
                report.export(path, data)
            copy = path.with_name("copy.html")
            with redirect_stdout(StringIO()):
                self.assertEqual(bench.main(["--render", str(path.with_suffix(".json")),
                                             "--output", str(copy)]), 1)
            self.assertEqual(copy.read_bytes(), path.read_bytes())


if __name__ == "__main__":
    unittest.main()
