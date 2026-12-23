#!/usr/bin/env python3
"""GI quality check: real-time (DDGI) vs the reference path tracer, scored with FLIP.

Run it through scripts/gi_check.sh (builds the client, prepares the venv). Docs:
docs/testing-reference.md, "Automated GI check".

What one run does, per camera and per view (full lighting, diffuse indirect only):

1. Real time: start the release client on gi_demo with a scripted still camera
   (LIGHTGO_CAMERA_PATH), hold the pose for WARMUP frames so the DDGI probes, the
   denoiser and TAA settle, save that frame (LIGHTGO_CAPTURE*) and exit.
2. Reference: the same with LIGHTGO_RENDER_MODE=reference, held until the path tracer
   reached its sample cap (LIGHTGO_REFERENCE_SPP). Cached in target/gi_check/reference/:
   rendered only when missing, when its settings changed, or with --regen-reference.
3. Score the real-time image against the reference with NVIDIA FLIP (LDR: both are
   tone-mapped sRGB PNGs) and save the error heatmap and a side-by-side strip.
4. Write report.json, print a table, and compare with a saved baseline if asked.

Exit status: 0 = done (no regression), 1 = regression against --baseline, 2 = the check
itself failed (bad arguments, a capture went wrong, a baseline that is not comparable).

Both modes use the same window size, a fixed exposure (LIGHTGO_EXPOSURE_EV: Auto locked
at one EV, i.e. one constant multiplier in both modes) and a fresh settings file, and
every inherited LIGHTGO_* variable is dropped so your shell cannot change the result.
Nothing in gi_demo animates; scripted runs also use the frame clock for decorations and
the reference freezes them, so "animation frozen" holds by construction.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import traceback
from importlib import metadata
from pathlib import Path

import flip_evaluator as flip
import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
CLIENT = ROOT / "target" / "release" / "client"
LEVEL = "scenes/gi_demo.json"

# Fixed cameras: name, LIGHTGO_CAMERA_PATH spec, what to look at. yaw 0 looks along -Z,
# yaw 90 along -X. gi_demo: room x -4..4, y 0..4, z -8..5 (0.3 m walls), ceiling hole
# x -1..1 z -4..-2, sun patch on the floor around x -2.3..-0.3 z -4.9..-2.9, block
# x 1.2..2.4 z -6..-4.8, red wall at x = -4. Probes: 1 m grid exactly on the walls.
CAMERAS = [
    ("spawn", "still pos=0,1.7,4.6 yaw=0 pitch=8",
     "from the spawn toward the sun patch (docs/learn/30 pose A): overall bounce level"),
    ("back", "still pos=0,1.7,-7.5 yaw=180 pitch=8",
     "back of the room toward the spawn (pose B): walls 30-120% too bright, smearing"),
    ("se_corner", "still pos=-1,1.7,0 yaw=-135 pitch=18",
     "south-east ceiling corner: outer walls and roof are sunlit, probes sit on the seam (leaks)"),
    ("block", "still pos=-0.5,1.4,-2.5 yaw=-38 pitch=-12",
     "the block: contact shadow at its base, probes buried in it"),
    ("red_floor", "still pos=1,1.0,-1 yaw=60 pitch=-20",
     "floor / red wall corner next to the sun patch: color bleeding, corner darkening"),
]

# Views: name -> LIGHTGO_DEBUG_VIEW value (None: the final image).
VIEWS = {
    "full": None,
    # Diffuse indirect only: the DDGI irradiance view in real time; white first surface,
    # no direct light, in the reference (F8 in both modes, docs/learn/27).
    "gi": "gi",
}

# A camera/view whose FLIP mean rose by more than DEFAULT_THRESHOLD against the baseline is
# a regression. NOISE_MEASURED is how far a score moves when *nothing* got better or worse.
# Repeating a run cannot show it (the random probe rays depend only on the frame number, so
# it gives the same score to about 1e-6), but nearly every code change reshuffles those
# rays. So it was measured on other frames of unchanged code: one run with `--frames 56`,
# cut into 7 groups of 8 frames (as `--warmup 600`, 1400, 2200...). The largest difference
# between two groups, over all cameras and views, was 0.0056 (se_corner gi; the others
# 0.002-0.0043). The threshold is about twice that, or 4 standard deviations of the
# difference between two runs at the noisiest camera. Re-measure after changing cameras,
# resolution, --frames or --spacing (docs/testing-reference.md, "Noise and the threshold").
NOISE_MEASURED = 0.0056
DEFAULT_THRESHOLD = 0.01
# Two runs of the same build and settings differ by about 1e-6 (measured).
SAME_IMAGE = 2e-5

# --size, --spp, --depth, --ev-full, --ev-gi.
DEFAULT_REFERENCE = ("1280x720", 4096, 8, -2.0, -3.0)

# Narkowicz ACES fit used by denoise_composite.comp (tonemap_aces).
ACES = (2.51, 0.03, 2.43, 0.59, 0.14)

# --set may not touch these: they decide *what* is captured (camera, exposure, scene
# lighting, mode), so changing them in the real-time runs only would compare two different
# pictures. Most have their own option, which changes both modes.
RESERVED = {
    "LIGHTGO_LEVEL", "LIGHTGO_CLIENT_SETTINGS", "LIGHTGO_QUALITY", "LIGHTGO_WINDOW_SIZE",
    "LIGHTGO_PRESENT_MODE", "LIGHTGO_MUTE", "LIGHTGO_EXPOSURE", "LIGHTGO_EXPOSURE_EV",
    "LIGHTGO_SKY_LIGHT", "LIGHTGO_CAMERA_PATH", "LIGHTGO_CAPTURE",
    "LIGHTGO_CAPTURE_FRAMES", "LIGHTGO_CAPTURE_HOLD", "LIGHTGO_DEBUG_VIEW",
    "LIGHTGO_RENDER_MODE", "LIGHTGO_REFERENCE_SPP", "LIGHTGO_REFERENCE_DEPTH",
}


def log(msg: str) -> None:
    print(msg, flush=True)


def warn(msg: str) -> None:
    print(f"WARNING: {msg}", file=sys.stderr, flush=True)


def die(msg: str):
    """The check itself failed: status 2, so a script can tell it from a regression (1)."""
    print(f"ERROR: {msg}", file=sys.stderr, flush=True)
    sys.exit(2)


def rel(path: Path) -> str:
    """`path` for display: relative to the project if it is inside it (--out may not be)."""
    return str(path.relative_to(ROOT) if path.is_relative_to(ROOT) else path)


def git(*args: str) -> str:
    try:
        return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True,
                              check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return ""


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


# ---------------------------------------------------------------------------------------
# What the reference image depends on (for the "may be stale" warning).

def shader_closure(*roots: str) -> set[str]:
    """Shader files `roots` include, recursively, minus the GI probe files: the
    reference path tracer compiles them in (scene_shading.glsl includes them) but never
    calls them, and GI changes are exactly what this tool measures."""
    seen: set[str] = set()
    todo = list(roots)
    while todo:
        name = todo.pop()
        if name in seen:
            continue
        seen.add(name)
        path = ROOT / "shaders" / name
        if not path.exists():
            continue
        for inc in re.findall(r'#include\s+"([^"]+)"', path.read_text()):
            todo.append(inc)
    return {f"shaders/{n}" for n in seen if not n.startswith("gi_")}


def reference_inputs() -> list[str]:
    """Tracked files whose change can change a reference image."""
    files = shader_closure("reference_pt.comp", "denoise_composite.comp",
                           "exposure_adapt.comp")
    files |= {LEVEL, "assets/levels/test_level.glb", "crates/lg_render/src/lights.rs",
              "crates/lg_engine/src/lights.rs", "crates/lg_engine/src/exposure.rs",
              "crates/lg_render/src/scene.rs", "crates/lg_render/src/textures.rs",
              "crates/lg_render/src/trace_pass.rs", "crates/lg_render/src/denoise/pass.rs",
              "crates/lg_client/src/camera_path.rs"}
    for folder in ("crates/lg_render/src/reference", "crates/lg_render/src/exposure"):
        files |= {str(p.relative_to(ROOT)) for p in (ROOT / folder).rglob("*.rs")}
    return sorted(f for f in files if (ROOT / f).exists())


def input_hashes() -> dict[str, str]:
    return {f: sha256_file(ROOT / f) for f in reference_inputs()}


def newer_sources() -> list[str]:
    """Source files changed after the client was built (only asked with --no-build)."""
    built = CLIENT.stat().st_mtime
    files = [ROOT / "Cargo.lock", *(ROOT / "shaders").glob("*")]
    for folder in ("crates", "apps/client", "games"):
        files += (ROOT / folder).rglob("*.rs")
    return sorted(rel(f) for f in files if f.is_file() and f.stat().st_mtime > built)


def check_set(p: argparse.ArgumentParser, pairs: list[str]) -> None:
    """The client ignores a variable it does not know, so a typo in --set would silently
    score the default settings: refuse names that its source or the binary do not have."""
    source = None
    seen = set()
    for kv in pairs:
        name, eq, _ = kv.partition("=")
        if not eq or not re.fullmatch(r"LIGHTGO_[A-Z0-9_]+", name):
            p.error(f"--set takes LIGHTGO_NAME=VALUE, got {kv!r}")
        if name in RESERVED:
            p.error(f"--set {name}: this script controls it (it must be the same in both "
                    "modes)")
        if name in seen:
            p.error(f"--set {name} given twice")
        seen.add(name)
        if source is None:
            source = "\n".join(f.read_text(errors="replace")
                               for f in (ROOT / "crates").rglob("*.rs"))
        if f'"{name}"' not in source:
            p.error(f"--set {name}: no crate reads that variable (typo?)")
        if name.encode() not in CLIENT.read_bytes():
            p.error(f"--set {name}: the built client does not know it (built from other "
                    "code? run without --no-build)")


# ---------------------------------------------------------------------------------------
# Running the client.

def client_env(settings_file: Path, capture_dir: Path, camera: str, view: str,
               reference: bool, args: argparse.Namespace) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("LIGHTGO_")}
    debug_view = VIEWS[view]
    env.update({
        "LIGHTGO_LEVEL": LEVEL,
        "LIGHTGO_CLIENT_SETTINGS": str(settings_file),
        # The preset is a real-time choice; references are cached without it, so they are
        # always rendered with the same one.
        "LIGHTGO_QUALITY": "balanced" if reference else args.quality,
        "LIGHTGO_WINDOW_SIZE": args.size,
        "LIGHTGO_PRESENT_MODE": "mailbox",  # uncapped: frames, not seconds, matter
        "LIGHTGO_MUTE": "1",
        "LIGHTGO_EXPOSURE_EV": str(view_ev(view, args)),
        "LIGHTGO_CAMERA_PATH": camera,
        "LIGHTGO_CAPTURE": str(capture_dir),
        "RUST_LOG": "info",
    })
    if debug_view:
        env["LIGHTGO_DEBUG_VIEW"] = debug_view
    if reference:
        env["LIGHTGO_RENDER_MODE"] = "reference"
        env["LIGHTGO_REFERENCE_SPP"] = str(args.spp)
        env["LIGHTGO_REFERENCE_DEPTH"] = str(args.depth)
        # One capture after the cap: the accumulation starts with the first frame; the
        # margin covers frames rendered while the level and player are being set up.
        env["LIGHTGO_CAPTURE_FRAMES"] = "0:1"
        env["LIGHTGO_CAPTURE_HOLD"] = str(args.spp + 300)
    else:
        env["LIGHTGO_RENDER_MODE"] = "realtime"
        # A capture every `spacing` frames (the still pose "held" that long each time);
        # the ones inside the warm-up are thrown away (realtime_schedule).
        skip, count = realtime_schedule(args)
        env["LIGHTGO_CAPTURE_FRAMES"] = f"0:{count}"
        env["LIGHTGO_CAPTURE_HOLD"] = str(args.spacing)
        # --set: experiments with real-time options (the references are cached without).
        for kv in args.set:
            k, _, v = kv.partition("=")
            env[k] = v
    return env


def realtime_schedule(args: argparse.Namespace) -> tuple[int, int]:
    """(captures to skip, captures in all). Capture i is rendered frame
    spacing * (i + 1) - 1, so the kept ones start after the warm-up.

    Why several frames: the DDGI probes trace randomly rotated rays every frame and keep
    a moving average, so the GI shimmers slightly from frame to frame (FLIP of one frame
    moves by up to ~0.005). Runs are deterministic (same frame, same image), but any code
    change reshuffles that randomness, so one frame per camera would turn the shimmer
    into fake regressions. The score is the mean over `frames` captures `spacing` frames
    apart (several probe-hysteresis time constants: nearly independent)."""
    skip = -(-args.warmup // args.spacing)  # ceil
    return skip, skip + args.frames


def kept_frames(args: argparse.Namespace) -> list[int]:
    skip, count = realtime_schedule(args)
    return [args.spacing * (i + 1) - 1 for i in range(skip, count)]


def view_ev(view: str, args: argparse.Namespace) -> float:
    return args.ev_full if view == "full" else args.ev_gi


def capture(name: str, spec: str, view: str, reference: bool, dest: Path,
            logs: Path, args: argparse.Namespace) -> dict:
    """One client run. Reference: one PNG at `dest`. Real time: the kept frames as
    `dest`/frame_NNNN.png (NNNN = rendered frame). Returns facts read from its log."""
    mode = "reference" if reference else "realtime"
    log(f"  {mode:9} {view:4} {name}")
    with tempfile.TemporaryDirectory(prefix="gi_check_") as tmp:
        tmp = Path(tmp)
        env = client_env(tmp / "client_settings.json", tmp / "capture", spec, view,
                         reference, args)
        frames = args.spp if reference else realtime_schedule(args)[1] * args.spacing
        timeout = 180 + frames // 40
        log_path = logs / f"{mode}_{view}_{name}.log"
        with open(log_path, "w") as out:
            try:
                status = subprocess.run([str(CLIENT)], cwd=ROOT, env=env, stdout=out,
                                        stderr=subprocess.STDOUT, timeout=timeout).returncode
            except subprocess.TimeoutExpired:
                die(f"{mode} {view} {name}: no capture after {timeout} s. A hidden, covered "
                    "or locked window is throttled to a few frames per second by the "
                    f"desktop: keep it visible (log: {log_path})")
        text = log_path.read_text(errors="replace")
        if reference:
            shots = [(tmp / "capture" / "frame_000.png", dest)]
        else:
            skip, _ = realtime_schedule(args)
            shots = [(tmp / "capture" / f"frame_{skip + i:03}.png", dest / f"frame_{f:04}.png")
                     for i, f in enumerate(kept_frames(args))]
        if status != 0 or not all(src.exists() for src, _ in shots):
            die(f"{mode} {view} {name}: the client exited with status {status} or did not "
                f"save every capture (log: {log_path})")
        # A value the client did not understand (it warns and keeps its default): the
        # capture would show something else than asked for.
        ignored = re.findall(r"WARN .*?(LIGHTGO_.*)", text)
        if ignored:
            die(f"{mode} {view} {name}: the client rejected a setting: {ignored[0]}")
        facts = {"log": rel(log_path)}
        settings = re.search(r"Render settings: (.+)", text)
        facts["render_settings"] = settings.group(1).strip() if settings else "?"
        gpu = re.search(r"Rendering on (.+)", text)
        facts["gpu"] = gpu.group(1).strip() if gpu else "?"
        # The exposure the composite used: "exposure auto EV -2.00 frozen (x2.40)".
        ev = re.findall(r"exposure auto EV (-?[\d.]+)(?: -> -?[\d.]+| frozen)? \(x([\d.]+)\)",
                        text)
        # No such line at all would mean the lock was not checked: an error too, or an
        # exposure difference could pass for a GI difference.
        if not ev:
            die(f"{mode} {view} {name}: the log does not say which exposure was used (the "
                f"client logs it once a second: too few frames?) (log: {log_path})")
        facts["ev"], facts["multiplier"] = float(ev[-1][0]), float(ev[-1][1])
        if any(abs(float(e) - view_ev(view, args)) > 0.01 for e, _ in ev):
            die(f"{mode} {view} {name}: exposure EV {facts['ev']} instead of "
                f"{view_ev(view, args)} (log: {log_path})")
        if reference:
            spp = re.findall(r"Capture .*: reference (\d+) spp", text)
            facts["spp"] = int(spp[-1]) if spp else None
            if facts["spp"] != args.spp:
                die(f"reference {view} {name}: captured at {facts['spp']} spp, not "
                    f"{args.spp} (accumulation restarted?) (log: {log_path})")
        for src, dst in shots:
            with Image.open(src) as im:
                size = f"{im.width}x{im.height}"
            if size != args.size:
                die(f"{mode} {view} {name}: captured {size}, asked for {args.size} (the "
                    "window manager resized the window?)")
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(src, dst)
    return facts


# ---------------------------------------------------------------------------------------
# Reference cache.

def reference_key(spec: str, view: str, args: argparse.Namespace) -> dict:
    """Everything a cached reference image must have been rendered with."""
    return {"camera": spec, "view": view, "size": args.size, "spp": args.spp,
            "depth": args.depth, "ev": view_ev(view, args)}


def reference_dir(out: Path, args: argparse.Namespace) -> Path:
    """The cache folder. Other reference settings than the defaults get their own, so a
    one-off `--spp 16384` does not replace the images the saved baselines rely on."""
    settings = (args.size, args.spp, args.depth, args.ev_full, args.ev_gi)
    folder = out / "reference"
    if settings == DEFAULT_REFERENCE:
        return folder
    return folder / ("{}_{}spp_depth{}_ev{:g}_{:g}".format(*settings))


def update_references(cams, views, out: Path, logs: Path, args) -> dict:
    ref_dir = reference_dir(out, args)
    meta_path = ref_dir / "meta.json"
    meta = json.loads(meta_path.read_text()) if meta_path.exists() else {"images": {}}
    todo = []
    for name, spec, _ in cams:
        for view in views:
            key = f"{view}/{name}"
            entry = meta["images"].get(key)
            png = ref_dir / view / f"{name}.png"
            why = None
            if args.regen_reference:
                why = "--regen-reference"
            elif entry is None or not png.exists():
                why = "missing"
            elif entry["key"] != reference_key(spec, view, args):
                why = "settings changed"
            elif sha256_file(png) != entry["sha256"]:
                why = "file changed"
            if why:
                todo.append((name, spec, view, png, why))
    if todo:
        log(f"== Rendering {len(todo)} reference image(s) ({args.spp} spp, depth "
            f"{args.depth}; about {args.spp / 160:.0f} s each)")
    for name, spec, view, png, why in todo:
        old = meta["images"].get(f"{view}/{name}")
        new = png.with_name(f"{name}.new.png")
        facts = capture(name, spec, view, True, new, logs, args)
        # Same settings as the cached one: did the image change at all? The same code gives
        # the same picture up to a few pixels off by 1/255 (parallel float sums on the
        # GPU), never the same bytes. Then keep the old file, so that baselines scored
        # against it stay comparable: re-rendering answers "did my change affect the
        # references?" and costs nothing if it did not.
        if (old and why != "file changed" and png.exists()
                and old["key"] == reference_key(spec, view, args)):
            change = score_frame(load_srgb(new), load_srgb(png))["flip_mean"]
            if change < SAME_IMAGE:
                new.unlink()
                log("            unchanged: keeping the cached file")
            else:
                log(f"            CHANGED: FLIP {change:.5f} against the old one")
        if new.exists():
            new.replace(png)
        meta["images"][f"{view}/{name}"] = {
            "key": reference_key(spec, view, args),
            "sha256": sha256_file(png),
            "rendered": dt.datetime.now().isoformat(timespec="seconds"),
            "commit": git("rev-parse", "--short", "HEAD"),
            "inputs": input_hashes(),
            "reason": why,
            "facts": facts,
        }
        # After every image: an interrupted run keeps what it finished.
        meta_path.write_text(json.dumps(meta, indent=2) + "\n")
    return meta


def stale_inputs(meta: dict, keys: list[str]) -> dict[str, list[str]]:
    """Reference images whose input files changed since they were rendered:
    {changed file: [images]}."""
    now = input_hashes()
    changed: dict[str, list[str]] = {}
    for key in keys:
        then = meta["images"][key]["inputs"]
        for f in sorted(set(now) | set(then)):
            if now.get(f) != then.get(f):
                changed.setdefault(f, []).append(key)
    return changed


def check_baseline(base: dict, name: str, refs: dict[str, str],
                   args: argparse.Namespace) -> list[str]:
    """Stop if the baseline's scores and this run's do not measure the same thing (other
    reference images, another FLIP version): a delta between them means nothing. Returns
    warnings about differences that make a comparison less exact but not wrong."""
    old = base.get("references")
    if old is None:
        die(f"baseline {name!r} was saved by an older gi_check: save it again")
    shared = sorted(set(old) & set(refs))
    if not shared:
        die(f"baseline {name!r} has none of these cameras/views")
    other = [k for k in shared if old[k] != refs[k]]
    if other:
        die(f"baseline {name!r} was scored against other reference images "
            f"({', '.join(other)}): re-rendered since, or another --size, --spp, --depth or "
            "--ev-*. Score the old code or settings again and save a new baseline")
    if base["flip_version"] != metadata.version("flip-evaluator"):
        die(f"baseline {name!r} was scored with FLIP {base['flip_version']}")
    then, now = base["settings"], settings_dict(args)
    warnings = []
    diff = [k for k in ("warmup", "frames", "spacing") if then[k] != now[k]]
    if diff:
        warnings.append("the baseline averaged other frames: " + ", ".join(
            f"{k} {then[k]} then, {now[k]} now" for k in diff))
    # What a method comparison varies on purpose: say it, so nobody mistakes the deltas
    # for the effect of a code change.
    for k in ("quality", "set"):
        if then[k] != now[k]:
            log(f"Real-time {k}: baseline {then[k] or 'default'}, this run "
                f"{now[k] or 'default'}")
    return warnings


# ---------------------------------------------------------------------------------------
# Scoring.

def load_srgb(path: Path) -> np.ndarray:
    with Image.open(path) as im:
        return np.asarray(im.convert("RGB"), dtype=np.float32) / 255.0


def scene_luminance(srgb: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Undo sRGB and the ACES curve: luminance before tone mapping (times the exposure),
    and a mask of pixels that are not clipped (the sky, the sun patch)."""
    lin = np.where(srgb <= 0.04045, srgb / 12.92, ((srgb + 0.055) / 1.055) ** 2.4)
    a, b, c, d, e = ACES
    y = np.clip(lin, 0.0, 0.995)
    # y = (a x^2 + b x) / (c x^2 + d x + e)  ->  (a - c y) x^2 + (b - d y) x - e y = 0
    qa, qb, qc = a - c * y, b - d * y, -e * y
    x = (-qb + np.sqrt(qb * qb - 4 * qa * qc)) / (2 * qa)
    lum = 0.2126 * x[..., 0] + 0.7152 * x[..., 1] + 0.0722 * x[..., 2]
    ok = (srgb < 0.98).all(axis=-1)
    return lum, ok


def score_frame(rt: np.ndarray, ref: np.ndarray) -> dict:
    err, mean, params = flip.evaluate(ref, rt, "LDR", applyMagma=False)
    err = err[..., 0]
    lum_rt, ok_rt = scene_luminance(rt)
    lum_ref, ok_ref = scene_luminance(ref)
    ok = ok_rt & ok_ref
    ratio = float(lum_rt[ok].mean() / max(lum_ref[ok].mean(), 1e-9)) if ok.any() else None
    return {
        "flip_mean": float(mean),
        "flip_p95": float(np.percentile(err, 95)),
        "flip_p99": float(np.percentile(err, 99)),
        "luminance_ratio": ratio,
        "unclipped_fraction": float(ok.mean()),
        "ppd": float(params["ppd"]),
    }


def score(rt_pngs: list[Path], ref_png: Path, heat_png: Path, strip_png: Path) -> dict:
    """FLIP of every kept real-time frame against the reference, averaged. The heatmap
    and the strip show the last frame."""
    ref = load_srgb(ref_png)
    per_frame = []
    for png in rt_pngs:
        per_frame.append(score_frame(load_srgb(png), ref))
    means = np.array([f["flip_mean"] for f in per_frame])
    ratios = [f["luminance_ratio"] for f in per_frame]
    result = {
        "flip_mean": float(means.mean()),
        # Spread between frames (temporal shimmer) and the standard error of the mean.
        "flip_frame_std": float(means.std(ddof=1)) if len(means) > 1 else 0.0,
        "flip_sem": float(means.std(ddof=1) / np.sqrt(len(means))) if len(means) > 1 else 0.0,
        "flip_p95": float(np.mean([f["flip_p95"] for f in per_frame])),
        "flip_p99": float(np.mean([f["flip_p99"] for f in per_frame])),
        "luminance_ratio": None if None in ratios else float(np.mean(ratios)),
        "unclipped_fraction": per_frame[-1]["unclipped_fraction"],
        "ppd": per_frame[-1]["ppd"],
        "frames": [{"file": rel(p), **f} for p, f in zip(rt_pngs, per_frame)],
    }
    rt = load_srgb(rt_pngs[-1])
    heat, _, _ = flip.evaluate(ref, rt, "LDR")
    heat_png.parent.mkdir(parents=True, exist_ok=True)
    heat8 = (np.clip(heat, 0, 1) * 255 + 0.5).astype(np.uint8)
    Image.fromarray(heat8).save(heat_png)
    # Real time | reference | FLIP, half size: the quickest way to look at a result.
    h, w = rt.shape[:2]
    strip = Image.new("RGB", (w // 2 * 3, h // 2))
    for i, img in enumerate((rt, ref, np.clip(heat, 0, 1))):
        tile = Image.fromarray((img * 255 + 0.5).astype(np.uint8)).resize((w // 2, h // 2))
        strip.paste(tile, (i * (w // 2), 0))
    strip_png.parent.mkdir(parents=True, exist_ok=True)
    strip.save(strip_png)
    return result


# ---------------------------------------------------------------------------------------
# Reports.

def fmt_ratio(r) -> str:
    return "   n/a" if r is None else f"{(r - 1) * 100:+5.0f}%"


def print_table(results: list[dict], base: dict | None, threshold: float) -> int:
    """Print the table; return the number of regressions."""
    base_by = {(r["camera"], r["view"]): r for r in (base or {}).get("results", [])}
    head = f"{'camera':10} {'view':4} {'FLIP':>7} {'+-frame':>7} {'p95':>6} {'RT/Ref lum':>10}"
    if base:
        head += f" {'baseline':>9} {'delta':>8}  status"
    log(head)
    log("-" * len(head))
    regressions = 0
    for r in results:
        line = (f"{r['camera']:10} {r['view']:4} {r['flip_mean']:7.4f} "
                f"{r['flip_frame_std']:7.4f} {r['flip_p95']:6.3f} "
                f"{fmt_ratio(r['luminance_ratio']):>10}")
        if base:
            b = base_by.get((r["camera"], r["view"]))
            if b is None:
                line += f" {'-':>9} {'-':>8}  new"
            else:
                delta = r["flip_mean"] - b["flip_mean"]
                r["baseline_flip_mean"] = b["flip_mean"]
                r["delta"] = delta
                if delta > threshold:
                    status = "WORSE"
                    regressions += 1
                elif delta < -threshold:
                    status = "better"
                else:
                    status = "same"
                r["status"] = status
                line += f" {b['flip_mean']:9.4f} {delta:+8.4f}  {status}"
        log(line)
    for view in sorted({r["view"] for r in results}):
        rows = [r for r in results if r["view"] == view]
        mean = sum(r["flip_mean"] for r in rows) / len(rows)
        line = f"{'mean':10} {view:4} {mean:7.4f}"
        brows = [base_by.get((r["camera"], view)) for r in rows]
        if base and all(brows):
            bmean = sum(b["flip_mean"] for b in brows) / len(brows)
            line += f" {'':7} {'':6} {'':>10} {bmean:9.4f} {mean - bmean:+8.4f}"
        log(line)
    return regressions


def main() -> int:
    p = argparse.ArgumentParser(
        prog="scripts/gi_check.sh",
        allow_abbrev=False,  # the wrapper looks for the exact --no-build
        description="Real-time GI vs the reference path tracer on gi_demo, scored with "
                    "NVIDIA FLIP (lower = closer to the reference).")
    p.add_argument("--cameras", help="comma-separated subset of: "
                   + ", ".join(c[0] for c in CAMERAS))
    p.add_argument("--views", default="full,gi", help="full, gi or both (default)")
    p.add_argument("--regen-reference", action="store_true",
                   help="re-render the reference images even if cached")
    p.add_argument("--save-baseline", nargs="?", const="main", metavar="NAME",
                   help="store this run as baseline NAME (default: main)")
    p.add_argument("--baseline", metavar="NAME",
                   help="compare with baseline NAME; a FLIP rise above the threshold "
                        "is a regression (exit status 1)")
    p.add_argument("--threshold", type=float, default=DEFAULT_THRESHOLD,
                   help=f"FLIP mean rise that counts as a regression (default "
                        f"{DEFAULT_THRESHOLD})")
    p.add_argument("--out", default="target/gi_check", help="output folder")
    p.add_argument("--size", default=DEFAULT_REFERENCE[0], help="window size (1280x720)")
    p.add_argument("--warmup", type=int, default=600,
                   help="real-time frames before the first kept capture (600)")
    p.add_argument("--frames", type=int, default=8,
                   help="real-time frames scored per camera and view (8)")
    p.add_argument("--spacing", type=int, default=100,
                   help="rendered frames between two scored frames (100)")
    p.add_argument("--spp", type=int, default=DEFAULT_REFERENCE[1],
                   help="reference samples per pixel (4096)")
    p.add_argument("--depth", type=int, default=DEFAULT_REFERENCE[2],
                   help="reference max bounces (8)")
    p.add_argument("--ev-full", type=float, default=DEFAULT_REFERENCE[3],
                   help="locked EV for the full image (-2: gi_demo's auto exposure)")
    p.add_argument("--ev-gi", type=float, default=DEFAULT_REFERENCE[4],
                   help="locked EV for the GI-only view (-3)")
    p.add_argument("--quality", default="balanced",
                   help="real-time preset (balanced)")
    p.add_argument("--set", action="append", default=[], metavar="LIGHTGO_X=VALUE",
                   help="extra client variable for the real-time runs only, e.g. "
                        "LIGHTGO_GI_RAYS=64 (repeatable; recorded in the report)")
    p.add_argument("--no-build", action="store_true", help="skip cargo build (wrapper)")
    args = p.parse_args()

    cams = CAMERAS
    if args.cameras:
        wanted = [c.strip() for c in args.cameras.split(",") if c.strip()]
        unknown = set(wanted) - {c[0] for c in CAMERAS}
        if unknown:
            p.error(f"unknown camera(s): {', '.join(sorted(unknown))}")
        cams = [c for c in CAMERAS if c[0] in wanted]
        if not cams:
            p.error("--cameras is empty")
    wanted = {v.strip() for v in args.views.split(",") if v.strip()}
    if not wanted or wanted - set(VIEWS):
        p.error("--views: full, gi or full,gi")
    views = [v for v in VIEWS if v in wanted]
    if args.frames < 1 or args.spacing < 1 or args.warmup < 0:
        p.error("--frames and --spacing must be at least 1, --warmup at least 0")
    # The client clamps these silently; the report would then name a value not used.
    if args.spp < 1 or not 1 <= args.depth <= 64:
        p.error("--spp must be at least 1, --depth 1 to 64")
    if not all(-16 <= ev <= 16 for ev in (args.ev_full, args.ev_gi)):
        p.error("--ev-full and --ev-gi: -16 to 16")
    if not re.fullmatch(r"[1-9]\d*x[1-9]\d*", args.size):
        p.error("--size takes WIDTHxHEIGHT, e.g. 1280x720")
    if not 0 < args.threshold < 1:
        p.error("--threshold must be between 0 and 1")
    for name in (args.baseline, args.save_baseline):
        # It becomes a folder name (and --save-baseline replaces that folder).
        if name is not None and not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]*", name):
            p.error(f"baseline name {name!r}: letters, digits, '_', '-' and '.' only")
    if not CLIENT.exists():
        p.error(f"{CLIENT} is missing: build it (cargo build --release -p client)")
    check_set(p, args.set)

    out = (ROOT / args.out).resolve()
    run = out / "run"
    logs = run / "logs"
    base = None
    if args.baseline:
        base_path = out / "baselines" / args.baseline / "report.json"
        if not base_path.exists():
            have = sorted(d.name for d in (out / "baselines").glob("*") if d.is_dir())
            p.error(f"no baseline {args.baseline!r} (saved: {', '.join(have) or 'none'})")
        base = json.loads(base_path.read_text())
    # Only now: a mistyped argument must not delete the last results.
    if run.exists():
        if not logs.is_dir():
            p.error(f"{run} exists and is not a gi_check run: choose another --out")
        shutil.rmtree(run)
    logs.mkdir(parents=True)

    log(f"== GI check: gi_demo, {args.size}, {args.quality}, frames {kept_frames(args)}, "
        f"reference {args.spp} spp depth {args.depth}, EV full {args.ev_full:g} / "
        f"gi {args.ev_gi:g}")
    meta = update_references(cams, views, out, logs, args)
    keys = [f"{v}/{c[0]}" for c in cams for v in views]

    warnings = []
    stale = stale_inputs(meta, keys)
    if stale:
        files = ", ".join(sorted(stale))
        warnings.append(f"the reference images may be stale: {len(stale)} file(s) they "
                        f"depend on changed since they were rendered ({files}). "
                        "Re-render with --regen-reference if the change affects them.")
    refs = {key: meta["images"][key]["sha256"] for key in keys}
    if args.no_build and (newer := newer_sources()):
        warnings.append(f"--no-build: {len(newer)} source file(s) are newer than the client "
                        f"({', '.join(newer[:3])}...): the scores may be of older code")
    if args.threshold < NOISE_MEASURED:
        warnings.append(f"--threshold {args.threshold:g} is below the measured noise "
                        f"({NOISE_MEASURED:g}): unchanged code can fail")
    if base:
        warnings += check_baseline(base, args.baseline, refs, args)

    log("== Real-time captures")
    results = []
    for name, spec, note in cams:
        for view in views:
            rt_dir = run / "realtime" / view / name
            facts = capture(name, spec, view, False, rt_dir, logs, args)
            ref_facts = meta["images"][f"{view}/{name}"]["facts"]
            if facts["multiplier"] != ref_facts["multiplier"]:
                die(f"{view} {name}: exposure multiplier {facts['multiplier']} in real time, "
                    f"{ref_facts['multiplier']} in the reference")
            ref_png = reference_dir(out, args) / view / f"{name}.png"
            scores = score([rt_dir / f"frame_{f:04}.png" for f in kept_frames(args)], ref_png,
                           run / "flip" / view / f"{name}.png",
                           run / "compare" / f"{view}_{name}.png")
            results.append({"camera": name, "view": view, "spec": spec, "note": note,
                            **scores, "ev": facts["ev"], "gpu": facts["gpu"],
                            "render_settings": facts["render_settings"]})

    log("")
    regressions = print_table(results, base, args.threshold)
    log(f"\nFLIP: 0 = identical, 1 = maximal perceived difference; mean over pixels and "
        f"{args.frames} frames. +-frame: spread of the per-frame means (shimmer). p95: 95th "
        "percentile pixel. RT/Ref lum: real-time scene luminance vs the reference "
        "(unclipped pixels; + = too bright).")
    if base:
        deltas = [r["delta"] for r in results if "delta" in r]
        if (base["settings"]["set"] != sorted(args.set)
                and max(map(abs, deltas)) < SAME_IMAGE):
            warnings.append("other --set values than the baseline, yet the same scores: did "
                            "the client understand them? (it ignores some bad values)")
        if base.get("gpu") != results[0]["gpu"]:
            warnings.append(f"the baseline was made on another GPU: {base.get('gpu')}")
        log(f"Regression threshold: FLIP mean +{args.threshold:g}, measured noise "
            f"{NOISE_MEASURED:g} (baseline {args.baseline!r}"
            f", {base.get('created', '?')}, commit {base.get('commit', '?')})")

    report = {
        "created": dt.datetime.now().isoformat(timespec="seconds"),
        "commit": git("rev-parse", "--short", "HEAD"),
        "dirty": bool(git("status", "--porcelain", "--untracked-files=no")),
        "client_sha256": sha256_file(CLIENT),
        "gpu": results[0]["gpu"],
        "settings": settings_dict(args),
        "flip_version": metadata.version("flip-evaluator"),
        "references": refs,
        "baseline": args.baseline,
        "threshold": args.threshold,
        "regressions": regressions,
        "warnings": warnings,
        "results": results,
    }
    (run / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    log(f"\nImages, heatmaps (flip/), strips RT|Ref|FLIP (compare/) and report.json in "
        f"{rel(run)}/")

    if args.save_baseline:
        dest = out / "baselines" / args.save_baseline
        if dest.exists():
            shutil.rmtree(dest)
        dest.mkdir(parents=True)
        shutil.copy(run / "report.json", dest / "report.json")
        shutil.copytree(run / "realtime", dest / "realtime")
        log(f"Saved baseline {args.save_baseline!r} in {rel(dest)}/")

    for w in warnings:
        warn(w)
    if regressions:
        log(f"\n{regressions} regression(s) against baseline {args.baseline!r}")
        return 1
    return 0


def settings_dict(args: argparse.Namespace) -> dict:
    return {"size": args.size, "quality": args.quality, "warmup": args.warmup,
            "frames": args.frames, "spacing": args.spacing,
            "spp": args.spp, "depth": args.depth, "ev_full": args.ev_full,
            "ev_gi": args.ev_gi, "set": sorted(args.set)}


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("Interrupted: no report written.", file=sys.stderr)
        sys.exit(130)
    except Exception:  # Python would exit with 1, which means "regression" here.
        traceback.print_exc()
        sys.exit(2)
