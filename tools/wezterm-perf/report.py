"""Portable, dependency-free export of a captured benchmark."""

import csv
import json
from pathlib import Path


def export(output, data):
    template = Path(__file__).with_name("report.html").read_text(encoding="utf-8")
    # Keep strings from logs/paths inside the JSON script element.
    payload = json.dumps(data, ensure_ascii=False).replace("<", r"\u003c")
    with output.open("x", encoding="utf-8") as f:
        f.write(template.replace("{{DATA}}", payload))
    columns = (
        "index build repeat kind probe tabs rows lines live show styled flood history version renderer "
        "width height dpi panes retained_lines background_lines speed ready_ms elapsed_ms "
        "per_second private peak_private rss peak_rss growth growth_peak cpu "
        "timers_n timers_p50 timers_p95 timers_max spans_n spans_p50 spans_p95 spans_max "
        "paints_n paints_p50 paints_p95 paints_max error"
    ).split()
    with output.with_suffix(".csv").open("x", encoding="utf-8-sig", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=columns, extrasaction="ignore")
        writer.writeheader()
        for run in data["runs"]:
            case = data["cases"][run["index"]]
            row = {**run, **case, "retained_lines": run.get("history")}
            writer.writerow(row)
