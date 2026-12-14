#!/usr/bin/env python3
"""What the title's render and main threads did during long frames (`DS_FRAME_PATH=1`):
`thread-samples.txt` (every 5 ms: state, CPU ticks, wait channel, HLE wait, instruction
pointer and stack words) against `frame-path.txt`.

  linux-thread-samples.py <run-dir> <dsport-binary> [--from-flip N] [--to-flip M] [--long MS]

Samples of the render thread between two submits more than --long ms apart (default 100)
are compared with those of normal frames, by class: an HLE wait, guest code (the title's
executable), or our runtime (the deepest-first dsport functions among the stack words,
named by addr2line; the stack words are candidates, not an unwind).
"""
import bisect, collections, os, re, subprocess, sys
THREAD = os.environ.get("THREAD", "submit")
from pathlib import Path


def maps(run):
    out = []
    for line in (Path(run) / "maps.txt").read_text().splitlines():
        p = line.split(None, 5)
        if len(p) < 5:
            continue
        a, b = (int(x, 16) for x in p[0].split("-"))
        out.append((a, b, p[1], int(p[2], 16), p[5] if len(p) > 5 else ""))
    out.sort()
    return out


def where(mp, starts, addr):
    i = bisect.bisect_right(starts, addr) - 1
    if i >= 0 and mp[i][0] <= addr < mp[i][1]:
        return mp[i]
    return None


def main():
    args = sys.argv[1:]
    opt = {"--from-flip": None, "--to-flip": None, "--long": "100"}
    for k in list(opt):
        if k in args:
            i = args.index(k); opt[k] = args[i + 1]; del args[i:i + 2]
    run, binary = args
    mp = maps(run); starts = [m[0] for m in mp]
    exe = str(Path(binary).resolve())
    code = Path(exe).read_bytes()
    def is_return(off):
        """A call instruction ends at file offset `off` (e8 rel32, or ff /2 of 2-7 bytes)."""
        if off < 7 or off > len(code):
            return False
        if code[off - 5] == 0xE8:
            return True
        for n in (2, 3, 4, 6, 7):
            if code[off - n] == 0xFF and (code[off - n + 1] >> 3) & 7 == 2:
                return True
        return False
    # Frames by submit times (render thread) and their flips.
    ev = collections.defaultdict(dict)
    for line in (Path(run) / "frame-path.txt").read_text().split("\n"):
        p = line.split()
        if len(p) == 3:
            ev[p[0]][int(p[1])] = int(p[2])
    sub = ev["submit"]
    # (Flip numbers only to bound the window: submit k is shown at flip k + 8 here.)
    lo = int(opt["--from-flip"]) - 8 if opt["--from-flip"] else min(sub)
    hi = int(opt["--to-flip"]) - 8 if opt["--to-flip"] else max(sub)
    spans = []
    for k in range(max(lo, min(sub) + 1), min(hi, max(sub)) + 1):
        if k in sub and k - 1 in sub:
            spans.append((sub[k - 1], sub[k], (sub[k] - sub[k - 1]) / 1e6))
    long_ms = float(opt["--long"])
    samples = []
    for line in (Path(run) / "thread-samples.txt").read_text().splitlines()[1:]:
        p = line.split()
        if len(p) < 7 or p[1] != THREAD:
            continue
        samples.append((int(p[0]), p[2], p[4], p[5], int(p[6], 16) if p[6] != "0" else 0, [int(x, 16) for x in p[7:]]))
    samples.sort()
    times = [s[0] for s in samples]
    # Classify samples, symbolizing dsport addresses in one addr2line call.
    pending = {}
    def dsport_offsets(s):
        offs = []
        for a in [s[4]] + s[5]:
            m = where(mp, starts, a)
            if m and m[4] == exe and "x" in m[2]:
                o = a - m[0] + m[3]
                if a == s[4] or is_return(o):
                    offs.append(o)
        return offs
    for s in samples:
        for o in dsport_offsets(s)[:6]:
            pending[o] = None
    if pending:
        offs = sorted(pending)
        # File offsets to the ELF's virtual addresses (its LOAD segments).
        loads = []
        for line in subprocess.run(["readelf", "-lW", exe], capture_output=True, text=True).stdout.splitlines():
            q = line.split()
            if q[:1] == ["LOAD"]:
                loads.append((int(q[1], 16), int(q[2], 16), int(q[4], 16)))
        def vaddr(o):
            for off, va, size in loads:
                if off <= o < off + size:
                    return o - off + va
            return o
        r = subprocess.run(["addr2line", "-f", "-C", "-e", exe] + [hex(vaddr(o)) for o in offs], capture_output=True, text=True)
        lines = r.stdout.splitlines()
        for i, o in enumerate(offs):
            name = lines[2 * i] if 2 * i < len(lines) else "?"
            pending[o] = re.sub(r"<.*?>", "", name).replace("::{{closure}}", "")[:90]
    def classify(s):
        _, state, wchan, hle, rip, words = s
        if hle != "-":
            return f"HLE wait: {hle}"
        m = where(mp, starts, rip)
        path = m[4] if m else "?"
        if "eboot" in path.lower() or (m and "regaliant-section" in path) or not m:
            region = "guest code" if m and "x" in m[2] else "guest code (unmapped/JIT?)"
            if state != "R":
                region += f" [state {state}, {wchan}]"
            return region
        names = [pending.get(o, "?") for o in dsport_offsets(s)[:3]]
        lib = Path(path).name
        top = " <- ".join(dict.fromkeys(n for n in names if n and n != "??")) or lib
        return f"runtime [{state}{', ' + wchan if wchan not in ('0', '-') else ''}] {top}" if path == exe else f"{lib} [{state}{', ' + wchan if wchan not in ('0', '-') else ''}] {top}"
    long_c = collections.Counter(); norm_c = collections.Counter(); nl = nn = 0
    for a, b, ms in spans:
        i, j = bisect.bisect_left(times, a), bisect.bisect_left(times, b)
        c = long_c if ms >= long_ms else norm_c
        for s in samples[i:j]:
            c[classify(s)] += 1
            if ms >= long_ms: nl += 1
            else: nn += 1
    # The title's code addresses among the stack words (candidates) in long vs normal frames.
    g_long = collections.Counter(); g_norm = collections.Counter()
    for a, b, ms in spans:
        i, j = bisect.bisect_left(times, a), bisect.bisect_left(times, b)
        c = g_long if ms >= long_ms else g_norm
        for smp in samples[i:j]:
            seen = set()
            for w in smp[5]:
                m = where(mp, starts, w)
                if m and "regaliant-section" in m[4] and "x" in m[2] and w not in seen:
                    seen.add(w); c[w - 0x800000000] += 1
    print(f"render-thread samples: {nl} in {sum(ms >= long_ms for *_, ms in spans)} long frames, {nn} in normal frames")
    print("\nlong frames (share of samples, normal share):")
    for k, v in long_c.most_common(25):
        print(f"  {100*v/max(nl,1):5.1f}%  ({100*norm_c[k]/max(nn,1):5.1f}%)  {k}")



    print("\ntitle code addresses on the stack (eboot+offset: share of long-frame samples, normal share):")
    for k, v in g_long.most_common(15):
        print(f"  eboot+{k:#x}: {100*v/max(nl,1):5.1f}%  ({100*g_norm[k]/max(nn,1):5.1f}%)")


if __name__ == "__main__":
    main()
