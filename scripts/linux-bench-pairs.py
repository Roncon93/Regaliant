#!/usr/bin/env python3
"""Paired A/B view of an interleaved `linux-bench.py ab` (A B A B ...) on a busy machine.

  linux-bench-pairs.py <route> <labelA> <labelB> [--load LOADLOG]

Each pair is the A run and the B run that followed it, so machine load is close within a pair.
Per pair it prints frames >=100 ms per second for both arms, B/A, the mean load during each
run (from a load log of `HH:MM:SS load1 ...` lines, when given), and the `Linux mapping:`
counters inside the bench window (commits, decommits, protects, unmaps, splits), which do not
depend on load. The summary is the median B/A ratio and the pooled means.
"""
import json, re, statistics, sys
from datetime import datetime
from pathlib import Path

import os
_REPO = Path(__file__).resolve().parent.parent
# Same place as linux-bench.py: beside the other linux-port data (a worktree under it, or the repo).
_LP = _REPO.parent if _REPO.parent.name == "linux-port" else _REPO / "local-data/linux-port"
RESULTS = Path(os.environ.get("DS_BENCH_RESULTS", _LP / "bench-results"))
MAP = re.compile(r"Linux mapping: (\d+)s (.*)")
NOTE = re.compile(r"control: 'note (bench-start|bench-end)'")


def window_counters(run_dir):
    log = Path(run_dir) / "dsport.log"
    if not log.exists():
        return None
    last, at = None, {}
    with open(log, errors="replace") as f:
        for line in f:
            m = MAP.search(line)
            if m:
                last = dict(kv.split("=") for kv in m.group(2).split())
                continue
            n = NOTE.search(line)
            if n and last is not None:
                at.setdefault(n.group(1), last)
    if "bench-start" not in at or "bench-end" not in at:
        return None
    a, b = at["bench-start"], at["bench-end"]
    return {k: int(b[k]) - int(a[k]) for k in b if k in a}


def mean_load(loadlog, start, seconds):
    if not loadlog or start is None:
        return None
    vals = []
    for line in Path(loadlog).read_text().splitlines():
        p = line.split()
        if len(p) < 2:
            continue
        try:
            t = datetime.strptime(p[0], "%H:%M:%S").time()
        except ValueError:
            continue
        s = t.hour * 3600 + t.minute * 60 + t.second
        if start <= s <= start + seconds:
            vals.append(float(p[1]))
    return round(statistics.mean(vals), 1) if vals else None


def run_start(run_dir):
    # linux-runs/<YYYYmmdd-HHMMSS>-<pid>, in UTC; the load log is in local time
    m = re.match(r"(\d{8}-\d{6})-", Path(run_dir).name)
    if not m:
        return None
    from datetime import timezone
    t = datetime.strptime(m[1], "%Y%m%d-%H%M%S").replace(tzinfo=timezone.utc).astimezone()
    return t.hour * 3600 + t.minute * 60 + t.second


def load(route, label):
    out = []
    # `ab` writes <label>-<n>.json; hand-run pairs were <label>-r<n>-0.json
    files = list((RESULTS / route).glob(f"{label}-r*-0.json")) or [p for p in (RESULTS / route).glob(f"{label}-*.json") if re.fullmatch(rf"{re.escape(label)}-\d+\.json", p.name)]
    for p in sorted(files, key=lambda p: [int(x) for x in re.findall(r"\d+", p.name[len(label):])]):
        out.append(json.loads(p.read_text()))
    return out


def main():
    args = sys.argv[1:]
    loadlog = None
    if "--load" in args:
        i = args.index("--load"); loadlog = args[i + 1]; del args[i:i + 2]
    route, la, lb = args
    ra, rb = load(route, la), load(route, lb)
    keys = ["commits", "decommits", "protects", "unmaps", "splits_over", "splits_unmapped", "splits_protected"]
    ratios, rows = [], []
    for i, (a, b) in enumerate(zip(ra, rb)):
        if not (a.get("ok") and b.get("ok")):
            print(f"pair {i}: skipped ({a.get('why') or 'ok'} / {b.get('why') or 'ok'})")
            continue
        ca, cb = window_counters(a["run"]), window_counters(b["run"])
        la_, lb_ = mean_load(loadlog, run_start(a["run"]), a["wall_s"]), mean_load(loadlog, run_start(b["run"]), b["wall_s"])
        r = b["ge100_per_s"] / a["ge100_per_s"] if a["ge100_per_s"] else float("nan")
        ratios.append(r)
        rows.append((a, b))
        print(f"pair {i}: ge100/s A {a['ge100_per_s']:.3f} B {b['ge100_per_s']:.3f} B/A {r:.2f}  "
              f"ge50/s {a['ge50_per_s']:.3f}->{b['ge50_per_s']:.3f}  p99 {a['p99_ms']}->{b['p99_ms']}  load A {la_} B {lb_}")
        if ca and cb:
            print("         per bench-s  " + "  ".join(f"{k} {ca.get(k,0)/a['seconds']:.1f}->{cb.get(k,0)/b['seconds']:.1f}" for k in keys))
    if ratios:
        def pooled(rs, side, k):
            return statistics.mean(x[side][k] for x in [{'a': p[0], 'b': p[1]} for p in rs])
        print(f"\n{len(ratios)} pairs: median B/A ge100/s {statistics.median(ratios):.2f}; pooled ge100/s "
              f"{pooled(rows,'a','ge100_per_s'):.3f} -> {pooled(rows,'b','ge100_per_s'):.3f}; ge50/s "
              f"{pooled(rows,'a','ge50_per_s'):.3f} -> {pooled(rows,'b','ge50_per_s'):.3f}; p99 "
              f"{pooled(rows,'a','p99_ms'):.0f} -> {pooled(rows,'b','p99_ms'):.0f}; zones match "
              f"{all(x.get('zones_match') for p in rows for x in p)}")


if __name__ == "__main__":
    main()
