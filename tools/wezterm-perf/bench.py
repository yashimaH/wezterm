"""Measure a WezTerm GUI on Windows or macOS in isolation and write a standalone HTML report."""

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
KINDS = ("startup", "ascii", "ansi", "tui", "split", "probe", "switch", "title", "resize",
         "echo", "scroll", "styled", "reload", "churn", "fill", "clear", "sync", "fonts")
# Kinds whose primary metric is the time from a request to its matching callback.
SPAN_KINDS = ("switch", "title", "resize", "echo", "reload", "churn")
# Unbounded buffering can exhaust the machine within one trial.
MAX_PRIVATE_MIB = 4096
MACOS = sys.platform == "darwin"
# "private" holds the closest counterpart of Private Bytes on each platform.
MEMORY_NAMES = ("Footprint", "RSS") if MACOS else ("Private", "WS")
# The first one is the default. The macOS app bundle keeps ANGLE where the GUI
# doesn't look for it, so CGL is what its users get.
RENDERERS = ("cgl", "egl", "webgpu") if MACOS else ("egl", "wgl", "webgpu")
GUI_NAME = "wezterm-gui" if MACOS else "wezterm-gui.exe"
UNITS = {"ns": 1e-6, "µs": 1e-3, "ms": 1, "s": 1e3}


def scenarios(args):
    """Vary one dimension at a time in the original A-F sweep, then run a grid."""
    cases = []

    def add(kind, tabs=1, history=None, lines=0, live=False, show=True, probe=None,
            styled=False, flood=False, rows=30):
        cases.append({
            "kind": kind,
            "tabs": tabs,
            "history": history or max(args.history),
            "lines": lines,
            "live": live,
            "show": show,
            "probe": probe,
            "styled": styled,
            "flood": flood,
            "rows": rows,
        })

    for kind in args.cases:
        if kind == "startup":
            add(kind)
        elif kind == "tui":
            add(kind, lines=100 if args.quick else 1000)
        elif kind in ("ascii", "ansi", "split"):
            for lines in args.lines:
                add(kind, lines=lines)
        elif kind == "probe":
            # A and B are controls. C-F exercise full history with/without
            # continuous background output and with/without tab labels.
            for h in args.history:
                if "A" in args.probes:
                    add("monitor", 1, h, 100, probe="A")
                for n in args.tabs:
                    if "B" in args.probes:
                        add("monitor", n, h, 100, probe="B")
                    for label, live, show in (
                        ("C", False, True), ("D", True, True),
                        ("E", True, False), ("F", False, False),
                    ):
                        if label in args.probes:
                            add("monitor", n, h, h + 100, live, show, label)
        elif kind == "echo":
            # Unpaced output shows whether notifications starve the GUI thread.
            h = max(args.history)
            for n in args.tabs:
                for flood in (False, True):
                    add(kind, n, h, h + 100, live=flood, flood=flood)
        elif kind == "styled":
            h = max(args.history)
            for n in args.tabs:
                add(kind, n, h, h + 100, styled=True)
        elif kind == "scroll":
            add(kind, lines=max(args.history) + 100, styled=True)
        elif kind == "reload":
            add(kind, lines=100)
        elif kind == "churn":
            add(kind, lines=max(args.history) + 100)
        elif kind == "fill":
            # Storage that grows by doubling starts from the visible rows, so
            # the row count decides how much of it is unused once it is full.
            # A single value can hide that: 30 rows happen to fit 30000 lines.
            h = max(args.history)
            for rows in (25, 30) if args.quick else (25, 30, 35, 40):
                add(kind, max(args.tabs), h, h + 100, rows=rows)
        elif kind == "clear":
            h = max(args.history)
            add(kind, max(args.tabs), h, h + 100)
        elif kind == "sync":
            # Enough output for the held data to outweigh the history, but
            # well within the time limit of a synchronized update (1 second).
            add(kind, history=min(args.history), lines=20000 if args.quick else 200000)
        elif kind == "fonts":
            add(kind, lines=20)
        elif kind == "resize":
            for h in args.history:
                for styled in (False, True):
                    add(kind, 1, h, h + 100, styled=styled)
        else:
            counts = args.tabs
            modes = [False, True] if kind == "title" else [True]
            for h in args.history:
                for n in counts:
                    for live in modes:
                        add(kind, n, h, h + 100, live)
    return cases


def trials(cases, builds, repeat):
    keys = list(builds)
    for r in range(repeat):
        order = -1 if r % 2 else 1
        for idx in range(len(cases))[::order]:
            for build in keys[::order]:
                yield r + 1, idx, build


def percentile(values, fraction):
    return sorted(values)[math.ceil(len(values) * fraction) - 1]


def paint_times(logs, begin, end):
    """CPU time of each paint (ms) logged between two datetimes.

    Log records only carry the time of day, so compare modulo one day.
    """
    midnight = begin.replace(hour=0, minute=0, second=0, microsecond=0)
    first = (begin - midnight).total_seconds()
    length = (end - begin).total_seconds()
    pattern = r"^(\d\d):(\d\d):(\d\d\.\d+) .*paint_impl elapsed=([\d.]+)(ns|µs|ms|s),"
    return [
        float(value) * UNITS[unit]
        for h, m, s, value, unit in re.findall(pattern, logs, re.MULTILINE)
        if (int(h) * 3600 + int(m) * 60 + float(s) - first) % 86400 <= length
    ]


def summarize(case, result):
    metrics = {}
    for key in ("timers", "spans", "paints"):
        samples = result.get(key)
        if samples:
            for label, q in (("p50", 0.50), ("p95", 0.95), ("max", 1)):
                metrics[f"{key}_{label}"] = percentile(samples, q)
            metrics[key + "_n"] = len(samples)
    if case["kind"] in SPAN_KINDS:
        if not result.get("spans") or min(result["spans"]) < 0:
            raise ValueError("No valid matching GUI callbacks")
        metrics["speed"] = metrics["spans_p95"]
        if case.get("flood"):
            metrics["per_second"] = result["background_lines"] * 1000 / result["elapsed_ms"]
    elif case["kind"] == "scroll":
        if not result.get("paints"):
            raise ValueError("No paints while scrolling")
        metrics["speed"] = metrics["paints_p95"]
    elif case["kind"] in ("monitor", "styled"):
        if not result.get("timers"):
            raise ValueError("No GUI timer samples")
        metrics["speed"] = metrics["timers_p95"]
    elif case["kind"] == "startup":
        metrics["speed"] = result["ready_ms"]
    else:
        metrics["speed"] = result["elapsed_ms"]
        if metrics["speed"] <= 0:
            raise ValueError("Invalid output time")
        # Time spent clearing or loading fonts is not a rate of output.
        if case["kind"] not in ("clear", "fonts"):
            metrics["per_second"] = case["lines"] * result["panes"] * 1000 / metrics["speed"]
    return metrics


def capture(process, folder, start, read, timeout):
    """Wait for atomic Lua markers. Only the GUI is included in the counters."""
    samples = []
    ready = None
    for marker in ("ready.json", "result.json"):
        path = folder / marker
        while not path.exists():
            if process.poll() is not None:
                raise RuntimeError(f"GUI exited ({process.returncode}) before {marker}")
            now = time.perf_counter()
            if now - start > timeout:
                raise TimeoutError(f"Timeout waiting for {marker} after {timeout}s")
            if not samples or now - start - samples[-1][0] >= 0.05:
                mem = read()
                samples.append([now - start, mem["private"], mem["rss"]])
                if mem["private"] > MAX_PRIVATE_MIB:
                    name = "phys_footprint" if MACOS else "Private Bytes"
                    raise RuntimeError(f"GUI {name} exceeded {MAX_PRIVATE_MIB} MiB")
            time.sleep(0.005 if not ready else 0.01)
        if marker == "ready.json":
            begin = time.perf_counter()
            began = datetime.now()
            initial = read()
            prepared = len(samples)
            ready = json.loads(path.read_text(encoding="utf-8"))
            ready["ready_ms"] = (begin - start) * 1000
    done = time.perf_counter()
    ended = datetime.now()
    end = read()
    result = json.loads(path.read_text(encoding="utf-8"))
    if "error" in result:
        raise RuntimeError(result["error"])
    # The GUI remains open with its scrollback for the final working set sample.
    time.sleep(0.5)
    mem = read()
    samples.append([time.perf_counter() - start, mem["private"], mem["rss"]])
    mem.pop("cpu_s")
    if done - begin >= 0.1:
        mem["cpu"] = 100 * (end["cpu_s"] - initial["cpu_s"]) / (done - begin)
    mem["growth"] = mem["private"] - initial["private"]
    # The peak of the process may belong to the startup, so use the timeline.
    mem["growth_peak"] = max(end["private"], *(s[1] for s in samples[prepared:])) - initial["private"]
    return {**ready, **result, **mem, "timeline": samples}, (began, ended)


@contextmanager
def workspace(timeout=10):
    """A temporary directory that outlives the workers started in it.

    Workers use it as their current directory, which Windows refuses to rename
    or delete. Deleting too early would also remove the stop file and hide the
    original error of a failed trial.
    """
    with tempfile.TemporaryDirectory(prefix="wezperf-", ignore_cleanup_errors=True) as tmp:
        folder = Path(tmp)
        try:
            yield folder
        finally:
            (folder / "stop").touch()
            probe = folder.with_name(folder.name + "-done")
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                try:
                    folder.rename(probe)
                    probe.rename(folder)
                    break
                except OSError:
                    time.sleep(0.05)


def run(exe, case, args):
    if MACOS:
        import macos as host
    else:
        import windows as host

    spec = dict(case, seconds=args.seconds, renderer=args.renderer,
                cycles=3 if args.quick else 10)
    env = {k: v for k, v in os.environ.items() if not k.startswith("WEZTERM_")}
    env["WT_PERF_SPEC"] = json.dumps(spec)
    env["WEZTERM_LOG"] = "warn,wezterm_gui::termwindow=debug"
    with workspace() as folder, host.desktop() as desktop:
        tmp = str(folder)
        config = folder / "controller.lua"
        shutil.copyfile(HERE / "controller.lua", config)
        command = [
            str(exe), "--config-file", str(config), "start", "--always-new-process",
            "--class", desktop.lpDesktop, "--", sys.executable, "-I", str(HERE / "workload.py"),
            case["kind"], str(case["lines"]), tmp, str(args.timeout + 10),
            str(int(case["styled"])),
        ]
        log = folder / "gui.log"
        try:
            with log.open("wb") as f:
                start = time.perf_counter()
                proc = subprocess.Popen(
                    command, startupinfo=None if MACOS else desktop, cwd=tmp, env=env,
                    stdout=f, stderr=f, stdin=subprocess.DEVNULL,
                )
                try:
                    with host.counters(proc.pid) as read:
                        result, period = capture(proc, folder, start, read, args.timeout)
                finally:
                    (folder / "stop").touch()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
            if proc.returncode:
                raise RuntimeError(f"GUI exit code {proc.returncode}")
            logs = log.read_text(encoding="utf-8", errors="replace")
            renderer = re.search(r"OpenGL initialized! (.+) wezterm version:", logs)
            if not renderer or "paint_impl elapsed=" not in logs:
                raise RuntimeError("Cannot confirm renderer and paint events in GUI log")
            if " ERROR " in logs:
                raise RuntimeError("GUI logged an error")
            result["renderer"] = renderer[1]
            result["paints"] = paint_times(logs, *period)
            panes = 4 if case["kind"] == "split" else case["tabs"]
            if result["tabs"] != case["tabs"] or result["panes"] != panes:
                raise RuntimeError("Unexpected pane layout")
            return {**result, **summarize(case, result)}
        except (OSError, RuntimeError, ValueError) as exc:
            logs = log.read_text(encoding="utf-8", errors="replace") if log.exists() else ""
            errors = [line for line in logs.splitlines() if "DEBUG" not in line]
            raise RuntimeError(f"{exc}\n" + "\n".join(errors)[:800]) from exc


def grid(text, low, high):
    numbers = [int(s) for s in text.split(",")]
    if not all(low <= n <= high for n in numbers):
        raise argparse.ArgumentTypeError(f"Expected comma-separated integers in {low}..{high}")
    return sorted(set(numbers))


def parse_args(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--gui", type=Path, default=HERE.parents[1] / "target/release" / GUI_NAME)
    p.add_argument("--baseline", type=Path, help="Also run this GUI before/after each case")
    p.add_argument("--output", type=Path, help="New HTML path (also writes .json and .csv)")
    p.add_argument("--quick", action="store_true", help="Small smoke test, not for comparisons")
    p.add_argument("--cases", nargs="+", choices=KINDS, default=KINDS)
    p.add_argument("--probes", nargs="+", choices=list("ABCDEF"), default=list("ABCDEF"),
                   help="Subset of the A-F controls for --cases probe")
    p.add_argument("--lines", type=lambda s: grid(s, 100, 500000),
                   help="Lines per pane for ascii, ansi and split (default 30000)")
    p.add_argument("--tabs", type=lambda s: grid(s, 2, 32), help="Tab counts (default 4,8,16)")
    p.add_argument("--history", type=lambda s: grid(s, 500, 100000),
                   help="Scrollback limits per pane (default 3500,30000)")
    p.add_argument("--seconds", type=int, help="Monitoring period per interactive case (default 5)")
    p.add_argument("--repeat", type=int, default=1, help="Paired runs, alternating order")
    p.add_argument("--renderer", choices=RENDERERS, default=RENDERERS[0])
    p.add_argument("--timeout", type=int, default=120, help="Per-trial timeout in seconds")
    p.add_argument("--list", action="store_true", help="List planned trials without launching a GUI")
    p.add_argument("--render", type=Path, help="Rebuild HTML and CSV from a previous JSON file")
    args = p.parse_args(argv)
    args.cases = list(dict.fromkeys(args.cases))
    args.tabs = args.tabs or ([3] if args.quick else [4, 8, 16])
    args.lines = args.lines or ([2000] if args.quick else [30000])
    args.history = args.history or ([1000] if args.quick else [3500, 30000])
    if args.seconds is None:
        args.seconds = 1 if args.quick else 5
    if not 1 <= args.repeat <= 20 or not 1 <= args.seconds <= 60 or args.timeout < 1:
        p.error("Expected repeat 1..20, seconds 1..60, timeout >= 1")
    if not args.output:
        args.output = Path("target") / datetime.now().strftime("wezterm-perf-%Y%m%d-%H%M%S.html")
    if args.output.suffix.lower() != ".html":
        p.error("--output must end in .html")
    if args.render and args.list:
        p.error("--render cannot be combined with --list")
    if not args.list:
        paths = [args.output, args.output.with_suffix(".csv")]
        if not args.render:
            paths.append(args.output.with_suffix(".json"))
        for path in paths:
            if path.exists():
                p.error(f"Output already exists: {path}")
    return args


def describe(case):
    label = case["probe"] or case["kind"]
    return (f"{label} tabs={case['tabs']} history={case['history']} "
            f"lines={case['lines']} live={case['live']} labels={case['show']} "
            f"styled={case['styled']} flood={case['flood']} rows={case['rows']}")


def identify(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return {"name": path.name, "sha256": digest.hexdigest()}


def save(path, data):
    # Preserve completed trials even if the next launch hangs or is interrupted.
    with tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", dir=path.parent, delete=False
    ) as tmp:
        json.dump(data, tmp, ensure_ascii=False)
    Path(tmp.name).replace(path)


def main(argv=None):
    args = parse_args(argv)
    cases = scenarios(args)
    builds = {"candidate": args.gui.resolve()}
    if args.baseline:
        builds = {"baseline": args.baseline.resolve(), **builds}
    plan = list(trials(cases, builds, args.repeat))
    if args.list:
        for i, case in enumerate(cases):
            print(i + 1, describe(case))
        print(f"{len(plan)} GUI trials")
        return 0

    from report import export

    args.output.parent.mkdir(parents=True, exist_ok=True)
    if args.render:
        try:
            data = json.loads(args.render.read_text(encoding="utf-8"))
            if not (isinstance(data, dict) and data.get("cases") and
                    "candidate" in data.get("builds", {}) and
                    "repeat" in data.get("settings", {}) and isinstance(data.get("runs"), list)):
                raise ValueError("Expected a WezTerm benchmark JSON file")
        except (OSError, ValueError) as exc:
            raise SystemExit(f"Cannot read {args.render}: {exc}") from exc
    else:
        if sys.platform not in ("win32", "darwin"):
            raise SystemExit("Running GUI trials requires Windows or macOS. --render works on any OS.")
        for exe in builds.values():
            if not exe.is_file():
                raise SystemExit(f"No GUI executable at {exe}. Build wezterm-gui or use --gui.")
        data = {
            "created": datetime.now().astimezone().isoformat(timespec="seconds"),
            "platform": platform.platform(), "python": platform.python_version(),
            "builds": {name: identify(path) for name, path in builds.items()},
            "settings": {
                k: getattr(args, k)
                for k in ("renderer", "seconds", "quick", "repeat", "timeout", "tabs", "history", "lines")
            },
            "cases": cases, "runs": [],
        }
        path = args.output.with_suffix(".json")
        path.touch(exist_ok=False)
        print(f"{len(plan)} trials -> {path}", flush=True)
        try:
            for i, (rep, idx, build) in enumerate(plan, 1):
                case = cases[idx]
                print(f"[{i}/{len(plan)}] {build} #{rep} {describe(case)}", flush=True)
                row = {"index": idx, "build": build, "repeat": rep}
                try:
                    row.update(run(builds[build], case, args))
                    print(f"  {row['speed']:.2f} ms  "
                          f"{MEMORY_NAMES[0]} {row['private']:.1f} MiB  "
                          f"{MEMORY_NAMES[1]} {row['rss']:.1f} MiB", flush=True)
                except (OSError, RuntimeError, ValueError) as exc:
                    row["error"] = str(exc)
                    print(f"  FAILED: {exc}", file=sys.stderr, flush=True)
                data["runs"].append(row)
                save(path, data)
        except KeyboardInterrupt:
            print("Interrupted. Saving partial report.", file=sys.stderr)
            save(path, data)

    export(args.output, data)
    print(args.output.resolve())
    expected = len(data["cases"]) * len(data["builds"]) * data["settings"]["repeat"]
    return int(len(data["runs"]) != expected or any("error" in r for r in data["runs"]))


if __name__ == "__main__":
    sys.exit(main())
