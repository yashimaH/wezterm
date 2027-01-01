"""Console worker for one pane. Launched by WezTerm, not the user."""

import base64
import os
import sys
import threading
import time
from pathlib import Path


def log_lines(first, count):
    return "".join(f"{i:08} INFO {'x' * 55}\n" for i in range(first, first + count))


def styled_lines(first, count):
    """95 columns with several attribute runs and wide characters."""
    return "".join(
        f"\x1b[3{i % 7 + 1}m{i:08}\x1b[0m \x1b[1mINFO\x1b[0m {'日本語の表示' * 5} "
        f"\x1b[4m{'x' * 20}\x1b[0m\n"
        for i in range(first, first + count)
    )


def echo():
    """Answer each input line with a user variable that raises a GUI event."""
    for line in sys.stdin:
        value = base64.b64encode(line.strip().encode()).decode()
        sys.stdout.write(f"\x1b]1337;SetUserVar=wtperf={value}\x07")
        sys.stdout.flush()


def output(kind, count):
    if kind in ("ascii", "fill", "clear"):
        return log_lines(0, count)
    if kind == "sync":
        # WezTerm holds everything up to the end of a synchronized update.
        return f"\x1b[?2026h{log_lines(0, count)}\x1b[?2026l"
    if kind == "fonts":
        # Every style of every font, including an emoji
        return "".join(
            f"\x1b[{style}m{i:08} Font 日本語 ｱｲｳ 漢字 😀\x1b[0m\n"
            for i in range(count)
            for style in (0, 1, 3)
        )[:-1]
    if kind == "tui":
        # Cursor-addressed screen updates, without scrolling or pacing.
        return "".join(
            f"\x1b[{y};1H\x1b[3{y % 7 + 1}m{y:02}   CPU  {i:06}  "
            f"{'#' * ((i + y) % 60):<60}\x1b[0m"
            for i in range(count)
            for y in range(1, 25)
        )
    return "".join(
        f"\x1b[3{i % 7 + 1}m{i:08}\x1b[0m  日本語での表示試験  \x1b[1mWezTerm\x1b[0m\n"
        for i in range(count)
    )


def main(kind, count, root, timeout, styled):
    stream = sys.stdout
    if kind == "churn-tab":
        # Fill the history and exit. WezTerm must drain it and close the tab.
        for first in range(0, count, 500):
            stream.write(log_lines(first, min(500, count - first)))
        return
    if kind == "churn":
        # The remaining tab only keeps the window open.
        count = 0
    prefill = kind in ("monitor", "switch", "title", "resize", "echo", "styled",
                       "scroll", "reload", "churn")
    if prefill:
        for first in range(0, count, 500):
            size = min(500, count - first)
            if styled:
                stream.write(styled_lines(first, size))
            elif kind == "resize":
                stream.write("".join(f"{n:08} {'x' * 86}\n" for n in range(first, first + size)))
            else:
                stream.write(log_lines(first, size))
    else:
        # Prepare test data outside the timed interval.
        data = output(kind, count)
    print("WTPERF_READY", flush=True)

    if not prefill and kind != "startup":
        input()
        stream.write(data)
        print("\nWTPERF_DONE", flush=True)

    if kind == "echo":
        threading.Thread(target=echo, daemon=True).start()

    stop = root / "stop"
    flow = root / ("flow-" + os.environ["WEZTERM_PANE"])
    deadline = time.monotonic() + timeout
    while not stop.exists() and root.exists() and time.monotonic() < deadline:
        flood = flow.exists() and "flood" in flow.read_text(encoding="utf-8")
        if flow.exists():
            size = 1000 if flood else 50
            stream.write(log_lines(count, size))
            stream.flush()
            count += size
        if not flood:
            time.sleep(0.05)


if __name__ == "__main__":
    main(sys.argv[1], int(sys.argv[2]), Path(sys.argv[3]), int(sys.argv[4]),
         sys.argv[5] == "1")
