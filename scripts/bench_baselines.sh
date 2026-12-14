#!/usr/bin/env bash
# Benchmark the standard scenes and write one report per scene into target/bench/.
#
#   scripts/bench_baselines.sh                 # 20 s per scene, Balanced, 1920x1080
#   SECS=10 QUALITY=performance SIZE=1280x720 scripts/bench_baselines.sh
#
# Each run: release build, a fresh settings file (your saved options do not leak in),
# a 3 s warm-up, then SECS seconds of a slowly turning camera at the spawn, uncapped
# presentation (MAILBOX). Compare two reports with
#   cargo run -p lg_profile --example bench_compare -- target/bench/a.json target/bench/b.json
# See docs/learn/22-profiling.md ("Benchmark mode").
set -euo pipefail
cd "$(dirname "$0")/.."

SECS="${SECS:-20}"
QUALITY="${QUALITY:-balanced}"
SIZE="${SIZE:-1920x1080}"
OUT="${OUT:-target/bench}"
SETTINGS="$(mktemp -d)/client_settings.json"

cargo build --release -p client

# name=level ("" = the default test level)
for entry in "default=" "pbr_demo=scenes/pbr_demo.json" "lights_demo=scenes/lights_demo.json" \
    "gi_demo=scenes/gi_demo.json"; do
    name="${entry%%=*}"
    level="${entry#*=}"
    echo "== $name ($QUALITY $SIZE, ${SECS}s)"
    env LIGHTGO_BENCH="$SECS" LIGHTGO_BENCH_NAME="$name" LIGHTGO_BENCH_OUT="$OUT" \
        LIGHTGO_QUALITY="$QUALITY" LIGHTGO_WINDOW_SIZE="$SIZE" \
        LIGHTGO_CLIENT_SETTINGS="$SETTINGS" ${level:+LIGHTGO_LEVEL="$level"} \
        LIGHTGO_MUTE=1 RUST_LOG="${RUST_LOG:-info}" \
        target/release/client 2>&1 | grep -E "Benchmark|ERROR|error" || true
done
echo "Reports in $OUT/"
