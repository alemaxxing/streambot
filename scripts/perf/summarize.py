#!/usr/bin/env python3
"""Print medians from a failure_soak.py results.jsonl. Does not measure."""

import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path

path = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/streambot-perf-failure/results.jsonl")
rows = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def med(xs):
    xs = sorted(x for x in xs if x is not None)
    if not xs:
        return None
    return xs[len(xs) // 2], xs[0], xs[-1], len(xs)


print(f"rows {len(rows)} from {path}")
groups = defaultdict(list)
for row in rows:
    if row.get("event") != "sample":
        if row.get("event") in ("summary", "fds", "report"):
            print(row.get("phase"), row.get("event"), {k: row[k] for k in row if k not in ("proof", "head", "t", "phase", "event")})
        continue
    groups[(row.get("phase"), row.get("down_s"), row.get("case"), row.get("event"))].append(row)

for key, xs in groups.items():
    phase, down, case, _ = key
    label = f"{phase} down={down} case={case} n={len(xs)}"
    if "recover_log_s" in xs[0]:
        print(label, "recover_log", med([x["recover_log_s"] for x in xs]), "recover_file", med([x["recover_s"] for x in xs]))
    elif phase == "ingest-ffmpeg":
        flat = [v for x in xs for v in x["resume_s"]]
        jumps = [v for x in xs for v in x["dts_jump_ms"]]
        exits = [v for x in xs for v in x["kill_to_sink_exit_s"]]
        print(label, "resume", med(flat), "jump_ms", med(jumps), "sink_exit", med(exits))
    elif phase == "ingest-browser":
        flat = [v for x in xs for v in x["resume_s"]]
        jumps = [v for x in xs for v in x["dts_jump_ms"]]
        exits = [v for x in xs for v in x["kill_to_sink_exit_s"]]
        print(label, "resume", med(flat), "jump_ms", med(jumps), "sink_exit", med(exits))
    elif phase == "unhappy":
        print(label, "to_backoff", med([x["to_backoff_s"] for x in xs]), "dash_max", med([x["dash_max_s"] for x in xs]))
    elif phase == "tls-handshake":
        print(label, "n/a in this grouping")
