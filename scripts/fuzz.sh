#!/usr/bin/env bash
# Fuzz the code that reads network input for a while: scripts/fuzz.sh <target> <seconds>
#
#   scripts/fuzz.sh                       # list the targets
#   scripts/fuzz.sh snapshot 300          # fuzz snapshot decoding for 5 minutes
#   scripts/fuzz.sh server_dispatch 300   # fuzz the whole game server with hostile clients
#   scripts/fuzz.sh welcome 300 -fork=4 -ignore_crashes=1
#                                         # extra arguments go to libFuzzer; these two keep
#                                         # going after a crash, to collect every distinct one
#
# Needs nightly Rust and cargo-fuzz (`cargo install cargo-fuzz`). The fuzz crates are a
# separate workspace in fuzz/, so this never touches the normal build. See
# docs/learn/31-fuzzing.md.
#
# What happens:
#  1. fuzz/seeds/<target> is regenerated from the current encoders (valid messages).
#  2. libFuzzer runs <target>, reading the seeds and the corpus it has grown so far
#     (fuzz/corpus/<target>, kept between runs, so each run continues where the last
#     stopped), built with optimizations + debug assertions + overflow checks +
#     AddressSanitizer.
#  3. On a crash it stops and writes the input to fuzz/artifacts/<target>/. Reproduce
#     with: cargo +nightly fuzz run --fuzz-dir fuzz <target> <that file>
#
# What counts as a crash: a panic (including integer overflow and failed assertions),
# a memory error, one input taking longer than TIMEOUT seconds (an endless loop), or a
# single allocation over MALLOC_LIMIT_MB (a size taken from the wire; the default depends on
# the target). Override with
# environment variables, e.g. TIMEOUT=2 scripts/fuzz.sh welcome 60.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fuzz_dir="$root/fuzz"
cd "$root"

targets=$(sed -n 's/^name = "\(.*\)"/\1/p' "$fuzz_dir/Cargo.toml" | grep -v '^lg_net_fuzz$')

if [[ $# -lt 2 ]]; then
    echo "usage: scripts/fuzz.sh <target> <seconds>"
    echo "targets:"
    printf '  %s\n' $targets
    exit 2
fi
target=$1
seconds=$2
shift 2
if ! grep -qx "$target" <<<"$targets"; then
    echo "unknown target '$target'; one of:" >&2
    printf '  %s\n' $targets >&2
    exit 2
fi
if ! cargo fuzz --version >/dev/null 2>&1; then
    echo "cargo-fuzz is not installed: cargo install cargo-fuzz" >&2
    exit 1
fi

TIMEOUT=${TIMEOUT:-5}
# One replicated component is at most 512 bytes on the wire, so decoding one has no business
# allocating megabytes: a much lower limit there catches a count that is trusted too early.
case $target in
    replicate_component) default_malloc_mb=2 ;;
    *) default_malloc_mb=64 ;;
esac
MALLOC_LIMIT_MB=${MALLOC_LIMIT_MB:-$default_malloc_mb}

echo "== generating seeds"
cargo run -q --release --manifest-path "$fuzz_dir/Cargo.toml" -p lg_net_fuzz_support \
    --bin gen_seeds -- "$fuzz_dir/seeds" >/dev/null

mkdir -p "$fuzz_dir/corpus/$target"
echo "== fuzzing $target for ${seconds}s"
# The first directory is where libFuzzer saves new interesting inputs; the second is
# only read.
exec cargo +nightly fuzz run --fuzz-dir "$fuzz_dir" --debug-assertions "$target" \
    "$fuzz_dir/corpus/$target" "$fuzz_dir/seeds/$target" -- \
    -max_total_time="$seconds" \
    -timeout="$TIMEOUT" \
    -malloc_limit_mb="$MALLOC_LIMIT_MB" \
    -rss_limit_mb=2048 \
    -max_len=8192 \
    -print_final_stats=1 \
    "$@"
