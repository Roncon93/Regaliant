#!/usr/bin/env python3
"""Where long frames wait: a run's `frame-path.txt` (`DS_FRAME_PATH=1`, `framepath.rs`).

  linux-frame-path.py <run-dir> [--from-flip N] [--to-flip M] [--long MS]

The four event streams (the title's frame step, its SubmitAndFlip, our command processor
reaching the flip, the flip shown) are paired by the offsets that keep them in causal order.
For every shown-to-shown interval of at least --long ms (default 100) it says which stage's
own interval grew: the game's step loop, its render thread (step -> submit), our command
processing (submit -> our flip) or the GPU and presentation (our flip -> shown).
"""
import statistics, sys
from collections import defaultdict
from pathlib import Path


def load(run):
    ev = defaultdict(dict)
    for line in (Path(run) / "frame-path.txt").read_text().split("\n"):
        p = line.split()
        if len(p) == 3:
            ev[p[0]][int(p[1])] = int(p[2]) / 1e6  # ms
    return ev


def best_offset(a, b, lo=-12, hi=12):
    """Offset o so that b[k + o] follows a[k] for nearly all k, with the smallest lag."""
    best = None
    for o in range(lo, hi + 1):
        lags = [b[k + o] - a[k] for k in a if k + o in b]
        if len(lags) < 100:
            continue
        ordered = sum(x >= -0.05 for x in lags) / len(lags)
        if ordered < 0.99:
            continue
        med = statistics.median(lags)
        if best is None or med < best[1]:
            best = (o, med)
    return best[0] if best else None


def main():
    args = sys.argv[1:]
    opt = {"--from-flip": None, "--to-flip": None, "--long": "100"}
    for k in list(opt):
        if k in args:
            i = args.index(k); opt[k] = args[i + 1]; del args[i:i + 2]
    run = args[0]
    ev = load(run)
    step, sub, cp, shown = ev["step"], ev["submit"], ev["cpflip"], ev["shown"]
    o1 = best_offset(step, sub); o2 = best_offset(sub, cp); o3 = best_offset(cp, shown)
    print(f"events: step {len(step)} submit {len(sub)} cpflip {len(cp)} shown {len(shown)}; offsets step->submit {o1} submit->cpflip {o2} cpflip->shown {o3}")
    if None in (o1, o2, o3):
        sys.exit("could not pair the streams")
    # Frame f = the k-th submit; its step, our flip and its shown flip.
    rows = []
    for k in sorted(sub):
        s = k - o1
        c = k + o2
        v = c + o3
        if s in step and c in cp and v in shown and (k - 1) in sub and (s - 1) in step and (c - 1) in cp and (v - 1) in shown:
            rows.append(dict(k=k, flip=v, step=step[s], sub=sub[k], cp=cp[c], shown=shown[v],
                             d_step=step[s] - step[s - 1], d_sub=sub[k] - sub[k - 1], d_cp=cp[c] - cp[c - 1], d_shown=shown[v] - shown[v - 1],
                             l_render=sub[k] - step[s], l_front=cp[c] - sub[k], l_gpu=shown[v] - cp[c]))
    if opt["--from-flip"]:
        rows = [r for r in rows if r["flip"] >= int(opt["--from-flip"])]
    if opt["--to-flip"]:
        rows = [r for r in rows if r["flip"] <= int(opt["--to-flip"])]
    med = {key: statistics.median(r[key] for r in rows) for key in ("d_shown", "l_render", "l_front", "l_gpu", "d_step")}
    print(f"{len(rows)} frames; medians: shown interval {med['d_shown']:.1f} ms, step interval {med['d_step']:.1f}, "
          f"step->submit {med['l_render']:.1f}, submit->our flip {med['l_front']:.1f}, our flip->shown {med['l_gpu']:.1f}")
    long = [r for r in rows if r["d_shown"] >= float(opt["--long"])]
    print(f"{len(long)} intervals >= {opt['--long']} ms")
    # Which stage first fell behind: the earliest point whose own interval is already long.
    blame = defaultdict(float); count = defaultdict(int)
    for r in long:
        excess = r["d_shown"] - med["d_shown"]
        if r["d_step"] >= 0.6 * r["d_shown"]:
            who = "game step loop late (main thread)"
        elif r["d_sub"] >= 0.6 * r["d_shown"]:
            who = "render thread late (step -> submit)"
        elif r["d_cp"] >= 0.6 * r["d_shown"]:
            who = "our command processing late (submit -> our flip)"
        else:
            who = "GPU / presentation (our flip -> shown)"
        blame[who] += excess; count[who] += 1
    for who in sorted(blame, key=lambda w: -blame[w]):
        print(f"  {who}: {count[who]} intervals, {blame[who]:.0f} ms excess")
    print("\nlongest 12 (ms): flip, shown interval | step interval, submit interval, our-flip interval | step->submit, submit->our flip, our flip->shown")
    for r in sorted(long, key=lambda r: -r["d_shown"])[:12]:
        print(f"  {r['flip']:6d} {r['d_shown']:6.0f} | {r['d_step']:6.0f} {r['d_sub']:6.0f} {r['d_cp']:6.0f} | {r['l_render']:6.1f} {r['l_front']:6.1f} {r['l_gpu']:6.1f}")


if __name__ == "__main__":
    main()
