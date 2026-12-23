#!/usr/bin/env bash
# GI quality check: the real-time image (DDGI) against the reference path tracer on
# gi_demo, scored with NVIDIA FLIP. Needs the RTX GPU and a desktop session (it opens the
# client window once per capture), so it is a local tool, not part of CI.
#
#   scripts/gi_check.sh                         # check; renders missing references first
#   scripts/gi_check.sh --save-baseline         # ... and store this run as baseline "main"
#   scripts/gi_check.sh --baseline main         # compare with a saved baseline
#                                               # (exit status 1: worse, 2: check failed)
#   scripts/gi_check.sh --regen-reference       # re-render the cached reference images
#   scripts/gi_check.sh --cameras back,se_corner --views gi --no-build
#   scripts/gi_check.sh --help                  # every option
#
# Output: target/gi_check/ (run/: images, FLIP heatmaps, side-by-side strips,
# report.json; reference/: the cached references; baselines/<name>/).
# Docs: docs/testing-reference.md, "Automated GI check".
#
# This wrapper builds the release client and prepares the Python venv with the FLIP
# package (target/flip-venv); the work is done by scripts/gi_check.py.
set -euo pipefail
trap 'exit 2' ERR # a failed build or install: "check failed", not "regression" (1)
cd "$(dirname "$0")/.."

VENV=target/flip-venv
# Pinned: a different FLIP version could score the same images differently, and a
# baseline is only comparable with a run scored by the same version.
PACKAGES=(flip-evaluator==1.7 numpy==2.5.5 pillow==13.0.0)

build=1
for arg in "$@"; do
    case "$arg" in
        --no-build) build=0 ;;
        -h | --help) build=0 ;;
    esac
done

# The versions too, not just "is it installed": an old venv would keep an old FLIP.
if ! "$VENV/bin/python" - "${PACKAGES[@]}" 2>/dev/null <<'PY'; then
import sys
from importlib.metadata import version
sys.exit(any(version(n) != v for n, v in (p.split("==") for p in sys.argv[1:])))
PY
    echo "== Creating $VENV (${PACKAGES[*]})"
    if command -v uv >/dev/null; then
        uv venv -q --clear "$VENV"
        VIRTUAL_ENV="$VENV" uv pip install -q "${PACKAGES[@]}"
    else
        python3 -m venv --clear "$VENV"
        "$VENV/bin/pip" install -q "${PACKAGES[@]}"
    fi
fi

if [ "$build" = 1 ]; then
    echo "== cargo build --release -p client"
    cargo build --release -p client
fi

exec "$VENV/bin/python" scripts/gi_check.py "$@"
