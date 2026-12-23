#!/usr/bin/env bash
# The merge gate (AGENTS.md "Merge gate", CLAUDE.md "Rules") in one command:
#
#   scripts/gate.sh                  # everything; Miri only if needed (see below)
#   scripts/gate.sh --base origin/main   # what "changed" means for Miri (default: main)
#   scripts/gate.sh --miri           # run Miri for lg_ecs too, even if it did not change
#   scripts/gate.sh --no-miri        # skip Miri
#   scripts/gate.sh --no-smoke       # skip the windowed smoke run (no GPU/display)
#
# Steps: fmt, build, clippy, facade + profile (code behind features that a workspace build
# leaves out), test, doc, smoke (a 4 s debug run of the client, its log scanned for Vulkan
# validation errors), miri. One line per step; a failing step also prints the lines of its
# log that matter (compiler errors, failed tests, validation messages). Full logs:
# target/gate/<step>.log. Exit status: 0 if every step that ran passed, 1 if one failed,
# 2 for wrong options.
#
# Miri (an interpreter that detects undefined behavior in `unsafe` code) is slow, so it
# runs only for crates that changed against --base (commits, the working tree and untracked
# files) where it matters: any change in crates/lg_ecs, or, in another crate, a changed .rs
# file that contains `unsafe`. The whole file counts, not just the `unsafe` lines: safe code
# around an `unsafe` block (a length check, say) is often what keeps it sound. lg_render,
# lg_platform and lg_core get a note instead: their `unsafe` is FFI (Vulkan, the window
# system, OS calls), which Miri cannot execute.
#
# The cargo commands are those of CI's `check` and `miri` jobs (.github/workflows/ci.yml):
# change both together. The smoke run is only here: CI has no GPU.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 2

base=main
miri=auto
smoke=1
while [ $# -gt 0 ]; do
    case "$1" in
        --base)
            [ $# -ge 2 ] || { echo "--base needs a git ref" >&2; exit 2; }
            base="$2"; shift ;;
        --miri) miri=always ;;
        --no-miri) miri=never ;;
        --no-smoke) smoke=0 ;;
        -h | --help) sed -n '2,/^set -uo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option $1 (see --help)" >&2; exit 2 ;;
    esac
    shift
done

# Checked first: a typo in --base should not cost a full build before it is noticed.
if [ $miri != never ] && ! merge_base="$(git merge-base HEAD "$base" 2>/dev/null)"; then
    echo "gate: no merge base with '$base' (give an existing ref with --base)" >&2
    exit 2
fi

LOGS=target/gate
rm -rf "$LOGS"
mkdir -p "$LOGS"
# Plain logs. Not just looks: color codes inside "ERROR vulkan]" would hide validation
# errors from the search below. (RUST_LOG_STYLE is env_logger's switch, for the client.)
export CARGO_TERM_COLOR=never RUST_LOG_STYLE=never
# Your shell's LIGHTGO_* variables (another level, no GPU, GI off...) must not change what
# is tested.
while IFS= read -r v; do unset "$v"; done < <(compgen -e | grep '^LIGHTGO_')
MAX_LINES=40                  # relevant lines printed per failing step

failed=0
build_ok=1
left_out="" # steps switched off by an option: named in the last line
red() { if [ -t 1 ]; then printf '\033[31m%s\033[0m' "$1"; else printf '%s' "$1"; fi; }
green() { if [ -t 1 ]; then printf '\033[32m%s\033[0m' "$1"; else printf '%s' "$1"; fi; }

# Print at most MAX_LINES of stdin, then how many more there were.
cap() {
    awk -v max="$MAX_LINES" -v logf="$1" '
        NR <= max { print "    " $0 }
        END { if (NR > max) printf "    ... %d more line(s) in %s\n", NR - max, logf }'
}

# Compiler diagnostics: "error[E0308]: ..." / "warning: ..." plus the "--> file:line"
# below each, without duplicates (clippy reports a lib once per target).
cargo_errors() {
    awk '
        /^(error|warning)(\[[^]]*\])?: / {
            if ($0 ~ /^warning: .*generated [0-9]+ warning/) { msg = ""; next }
            msg = $0; next_is_loc = 1; next
        }
        next_is_loc && /^ *--> / {
            key = msg $0
            if (!(key in seen)) { seen[key] = 1; print msg; print $0 }
            msg = ""; next_is_loc = 0; next
        }
        next_is_loc { if (msg != "" && !(msg in seen)) { seen[msg] = 1; print msg } msg = ""; next_is_loc = 0 }
        END { if (msg != "" && !(msg in seen)) print msg }' "$1"
}

# Failed tests: the panic location and message, the FAILED lines, the rerun hint, and
# errors with their "--> file:line": compile errors (a test target that does not build) and
# Miri's, which come right after "test some_name ... " on the same line.
test_errors() {
    awk '
        /panicked at/ { print; n = 4; next }
        n > 0 { if ($0 == "" || $0 ~ /^note: run with/) { n = 0 } else { print; n-- } ; next }
        /^(test .* \.\.\. )?error(\[[^]]*\])?: / { print; next_is_loc = 1; next }
        /^test .* \.\.\. FAILED$/ || (next_is_loc && /^ *--> /) { print }
        { next_is_loc = 0 }' "$1"
}

# Run one step: name, function computing the relevant lines on failure, command...
step() {
    local name="$1" extract="$2"
    shift 2
    local log="$LOGS/$name.log" start=$SECONDS status
    "$@" >"$log" 2>&1
    status=$?
    local secs=$((SECONDS - start))
    if [ $status -eq 0 ]; then
        printf '%s  %-7s %4ss\n' "$(green PASS)" "$name" "$secs"
        return 0
    fi
    failed=1
    printf '%s  %-7s %4ss  (exit %s, log %s)\n' "$(red FAIL)" "$name" "$secs" "$status" "$log"
    local lines
    lines="$("$extract" "$log")"
    if [ -z "$lines" ]; then
        lines="$(tail -n 15 "$log")" # nothing recognized: the end of the log
    fi
    printf '%s\n' "$lines" | cap "$log"
    return 1
}

skip() { printf 'SKIP  %-7s        (%s)\n' "$1" "$2"; }

fmt_errors() { grep -E '^Diff in ' "$1" | sed "s|$PWD/||"; }

# ---------------------------------------------------------------------------------------
step fmt fmt_errors cargo fmt --all --check
step build cargo_errors cargo build --workspace --all-targets --locked || build_ok=0

if [ $build_ok = 1 ]; then
    step clippy cargo_errors cargo clippy --workspace --all-targets --locked -- -D warnings
    # No workspace package enables these features, so the steps around them never compile
    # that code: the facade's windowed launchers (used by game projects) and Tracy.
    step facade cargo_errors cargo clippy -p lightgo --features client,editor --locked -- -D warnings
    step profile cargo_errors cargo check --locked --all-targets --features profile \
        -p lg_profile -p lg_client -p lg_editor -p client -p server -p editor
    step test test_errors cargo test --workspace --locked --no-fail-fast
    step doc cargo_errors env RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --locked
else
    for s in clippy facade profile test doc; do skip $s "build failed"; done
fi

# ---------------------------------------------------------------------------------------
# Smoke run: a debug client (debug builds load the Vulkan validation layer) for 4 s on
# the default level. The validation layer reports through our debug messenger as
# `log::error!` / `warn!` with target "vulkan" (crates/lg_render/src/vulkan/instance.rs),
# so its errors are the log lines "ERROR vulkan]". The settings file is fresh, so your saved
# options do not change what is tested.
SMOKE_TIMEOUT=60 # seconds; the client stops by itself after 4 s plus loading

smoke_run() {
    # Built first, so that the time limit covers only the client itself.
    cargo build -p client --locked || return
    local tmp status
    tmp="$(mktemp -d)" || return
    # `timeout` ends a hung client (exit status 124; 137 if it had to be killed).
    # --foreground keeps it in our process group, so Ctrl-C reaches the client too.
    LIGHTGO_SMOKE_TEST_SECS=4 LIGHTGO_MUTE=1 RUST_LOG=info \
        LIGHTGO_CLIENT_SETTINGS="$tmp/client_settings.json" \
        timeout --foreground --kill-after=10 $SMOKE_TIMEOUT cargo run -p client --locked
    status=$?
    rm -rf "$tmp"
    smoke_check $status "$LOGS/smoke.log"
}

# The verdict: client's exit status, log -> 0 if good. Prints every problem it finds. It
# also demands two lines that a good run always logs: without them "no errors found" could
# just mean that nothing was checked.
smoke_check() {
    local status="$1" log="$2" bad=0 errors
    problem() { echo "gate: $1"; bad=1; }
    case $status in
        0) ;;
        124 | 137) problem "the client hung: stopped after $SMOKE_TIMEOUT s" ;;
        *) problem "the client failed with exit status $status" ;;
    esac
    # A panic on a background thread does not change the exit status.
    grep -q 'panicked at' "$log" && problem "the client panicked"
    errors=$(grep -cE ' ERROR +vulkan\]' "$log")
    [ "$errors" -gt 0 ] && problem "$errors validation error(s)"
    if grep -q 'validation layer not found' "$log"; then
        problem "the Vulkan validation layer is missing, nothing was validated (install vulkan-validation-layers)"
    elif ! grep -q 'Vulkan instance created (.*validation on)' "$log"; then
        problem "the log does not say that validation was on"
    fi
    grep -q 'Smoke test finished' "$log" || problem "the client stopped before the end of the smoke test"
    return $bad
}

# The verdict, then validation errors, panics and the program's final "Error: ..." with the
# lines after them that hold the message. Without the timestamps, repeats collapse into one.
smoke_errors() {
    grep '^gate: ' "$1"
    awk '
        / ERROR +vulkan\]|^error(\[[^]]*\])?: / { print; n = 0; next }
        /panicked at/ { print; n = 2; next }
        /^Error: / { print; n = 6; next }
        /^\[|^note: |^gate: / { n = 0 }
        n > 0 { print; n-- }' "$1" |
        sed -E 's/^\[[^ ]+ /[/' | awk 'NF && !seen[$0]++'
}

if [ $smoke = 0 ]; then
    skip smoke "--no-smoke"
    left_out+=" smoke"
elif [ $build_ok = 0 ]; then
    skip smoke "build failed"
elif step smoke smoke_errors smoke_run; then
    warnings=$(grep -cE ' WARN +vulkan\]' "$LOGS/smoke.log")
    other=$(grep -E ' ERROR ' "$LOGS/smoke.log" | grep -cvE ' ERROR +vulkan\]')
    [ "$warnings" -gt 0 ] || [ "$other" -gt 0 ] &&
        echo "      smoke: $warnings validation warning(s), $other other ERROR line(s): see $LOGS/smoke.log"
fi

# ---------------------------------------------------------------------------------------
# Which crates need Miri.
FFI_CRATES=" lg_render lg_platform lg_core "

crate_of() { # file path -> package name of its crate (crates/x, apps/x, games/x)
    case "$1" in
        crates/* | apps/* | games/*)
            sed -n 's/^name *= *"\(.*\)"/\1/p' "$(echo "$1" | cut -d/ -f1-2)/Cargo.toml" \
                2>/dev/null | head -n 1
            ;;
    esac
}

# Merge base -> crate names, one per line. `git diff <commit>` compares it with the working
# tree: committed and uncommitted changes together; untracked files need `git ls-files`.
miri_crates() {
    local merge_base="$1" changed has_unsafe
    changed="$(git diff --name-only --no-renames "$merge_base"
        git ls-files --others --exclude-standard)"
    # Files with `unsafe` now, or at the merge base (its lines are "<commit>:<path>").
    has_unsafe="$(git grep --untracked -lw unsafe -- '*.rs'
        git grep -lw unsafe "$merge_base" -- '*.rs' | cut -d: -f2-)"
    {
        # No `grep -q`: it stops reading at the first match, which kills the writer before
        # it and, with `pipefail`, turns "found" into "failed" on long lists.
        grep -m 1 -o '^crates/lg_ecs/' <<<"$changed"
        comm -12 <(sort -u <<<"$changed") <(sort -u <<<"$has_unsafe")
    } | while read -r f; do crate_of "$f"; done | sort -u
}

if [ $miri = never ]; then
    skip miri "--no-miri"
    left_out+=" miri"
elif [ $build_ok = 0 ]; then
    skip miri "build failed"
else
    crates="$(miri_crates "$merge_base")"
    if [ $miri = always ]; then
        crates="$(printf 'lg_ecs\n%s\n' "$crates" | sort -u)"
    fi
    run=()
    for c in $crates; do
        if [[ "$FFI_CRATES" == *" $c "* ]]; then
            echo "      miri: files with unsafe changed in $c, but that is FFI, which Miri" \
                "cannot run: review the SAFETY comments"
        else
            run+=("$c")
        fi
    done
    if [ ${#run[@]} -eq 0 ]; then
        skip miri "no storage unsafe changed against $base"
    elif ! cargo +nightly miri --version >/dev/null 2>&1; then
        failed=1
        printf '%s  miri            (needs: rustup toolchain install nightly --component miri,rust-src)\n' "$(red FAIL)"
    else
        echo "      miri: ${run[*]}"
        step miri test_errors cargo +nightly miri test "${run[@]/#/--package=}" --locked
    fi
fi

# ---------------------------------------------------------------------------------------
if [ $failed = 0 ]; then
    echo "$(green "gate passed")${left_out:+, WITHOUT:$left_out}  (logs: $LOGS/)"
else
    echo "$(red "gate FAILED")  (logs: $LOGS/)"
fi
exit $failed
