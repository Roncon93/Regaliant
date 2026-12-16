#!/usr/bin/env bash
# Profile-guided build of dsport on Linux (the Linux side of scripts/pgo.ps1).
#
#   scripts/linux-pgo.sh gen            instrumented build (target/release-pgo-gen/dsport)
#   scripts/linux-pgo.sh merge          merges the newest .profraw of a training run
#   scripts/linux-pgo.sh use            the optimized build (target/release-pgo/dsport)
#
# Training: run the instrumented build through a normal play session that ends
# with an orderly shutdown (linux_main writes the counters before `_exit` under
# `--cfg dsport_pgo_gen`), e.g. a relay gameplay run at the settings being tuned.
# The profile names this source's functions: train again after code changes.
#
# llvm-profdata must match rustc's LLVM (`rustc -vV`; on Fedora the `llvm`
# package of the same version). RX 9060 XT, 1080p low, 2026-11-26: release 42.4
# fps, release-lto 43.2, release-pgo 46.3 (GPU time 16.3 ms in all).
#
# A stale profile costs without a sign (`-no-pgo-warn-mismatch`: changed functions just lose
# theirs). 2026-12-05, the benchmark-spot walk on the Steam machine (Ryzen 5 9600X): linux/gpu-cp
# c80975e built with the 2026-11-26 profile 58.00 fps, 1% low 41.9; the same source with a
# profile trained on it 58.57, 1% low 45.2 (4 runs each, interleaved). Train long enough to
# reach gameplay: the instrumented build translates its shaders again (the translation store
# is keyed by the source) with a translator ~10x slower, so it shows ~5 fps for its first
# minutes. The relay walk with DS_RELAY_IDLE=25:240 reached ~140 s of
# walking and fighting inside the bounded 180 s run; a 20 s window (mostly loading and
# standing) trained a profile that measured the same (58.76 against 58.70).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
raw=${PGO_RAW:-$root/local-data/pgo/raw}
merged=${PGO_MERGED:-$root/local-data/pgo/merged.profdata}
cd "$root"
case "${1:-}" in
  gen)
    mkdir -p "$raw"
    rm -f "$raw"/*.profraw
    RUSTFLAGS="-Cprofile-generate=$raw --cfg dsport_pgo_gen" cargo build --profile release-pgo-gen -p dsport
    echo "instrumented: target/release-pgo-gen/dsport (counters into $raw)"
    ;;
  merge)
    # (Build scripts and proc macros are instrumented too: the newest file is the game's.)
    f=$(ls -t "$raw"/*.profraw 2>/dev/null | head -1)
    [ -n "$f" ] || { echo "no .profraw in $raw (run the instrumented build first)"; exit 2; }
    mkdir -p "$(dirname "$merged")"
    llvm-profdata merge -o "$merged" "$f"
    echo "merged $f into $merged"
    ;;
  use)
    [ -f "$merged" ] || { echo "no $merged (merge first)"; exit 2; }
    RUSTFLAGS="-Cprofile-use=$merged -Cllvm-args=-no-pgo-warn-mismatch" cargo build --profile release-pgo -p dsport
    echo "optimized: target/release-pgo/dsport"
    ;;
  *)
    echo "usage: $0 gen|merge|use"; exit 2 ;;
esac
