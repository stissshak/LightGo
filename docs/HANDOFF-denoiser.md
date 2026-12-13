# Handoff: M7 stage A, real-time denoiser (SVGF-style)

Branch: `worktree-agent-a0d8092c71d5ccd0b` (worktree `.claude/worktrees/agent-a0d8092c71d5ccd0b`).
Not pushed. Delete this file before merging.

## Done (committed)

- G-buffer interface `shaders/gbuffer.glsl` (one descriptor set, bound as set 2 by
  `rt_scene.comp` and set 0 by the denoiser): depth+octahedral normal (RG32UI, x2 by
  parity), object id (R32UI x2), motion (RGBA16F: xy px, z previous depth), albedo+roughness
  (RGBA8), split lighting: `lit_diffuse` (demodulated), `lit_specular`, `lit_base`
  (ambient+emissive+sky), moments (RG32F x2), filter images (RGBA16F x4: history x2, ping,
  pong), specular history (+ history length in .a, x2), final output.
- `rt_scene.comp` writes the G-buffer and split lighting (no more tonemap there);
  `brdf_split` (CPU copy + test in `pbr.rs`).
- Passes: `denoise_temporal.comp` (bilinear reprojection, per-tap depth/normal/id
  validation, 3x3 fallback, moments, specular temporal-only with roughness-aware clamp),
  `denoise_variance.comp` (7x7 spatial estimate when history < 4),
  `denoise_atrous.comp` (5x5 B3, steps 1..16, iteration 0 -> history), `denoise_composite.comp`
  (remodulate, tonemap, 8 debug views). Orchestration: `record_denoise` in `renderer.rs`.
- Rust: `crates/lg_render/src/denoise/{mod,math,history,pass}.rs`; settings
  `DenoiseSettings`/`DebugView`, `Renderer::set_denoise_settings`, `FrameParams::reset_history`,
  `LevelInstance::key`, `DynamicInstance::key` + `DynamicInstance::new`, motion tracker
  (prev transforms by key), history reset (first frame, resize, requested, camera jump
  > 2.5 m, denoiser re-enabled), `GpuInstanceData` 112 B with motion rows.
- `gpu_timer.rs`: labeled scopes; `Renderer::take_gpu_pass_times`; client FPS line prints
  `GPU ms: trace .. temporal .. variance .. atrous .. composite ..`.
- `lg_engine::RenderSettings` resource (+ `DebugView` enum), registered (not a scene
  resource). Client: `LIGHTGO_DEBUG_VIEW`, `LIGHTGO_DENOISE`, `LIGHTGO_SHADOW_SAMPLES`,
  `LIGHTGO_SCREENSHOT_DELAY_SECS`, `LIGHTGO_AUTO_STRAFE`. Editor: View > Denoiser /
  Debug view; camera cuts on focus, reset camera, play/stop.
- Device enables `shaderStorageImageArrayDynamicIndexing` (checked in GPU pick).
- Tests: oct encode, reprojection/motion math, bilinear taps, history validation, alphas,
  à-trous kernel, edge-stopping, reset triggers, motion tracker, push-constant layouts,
  binding table vs gbuffer.glsl, settings reflection.
- Validation-clean debug smoke run of the client (incl. resize). Screenshots so far in
  `target/screenshots/denoise/` (default_final/noisy, lights_raw_1spp, lights_denoised_1spp,
  lights_raw_4spp): denoised 1 spp looks clean.

## Status (latest, commit after 8af9a3f)

Gate: `cargo build` OK, `cargo test --workspace` all pass, `cargo clippy --all-targets
-- -D warnings` clean, `cargo fmt --check` clean, `RUSTDOCFLAGS="-D warnings" cargo doc
--no-deps --workspace` clean (all checked after the perf commit; the last two commits only
touched docs/scenes/defaults/editor play.rs and were built + tested).
Validation: client (lights_demo, auto strafe, resize) and editor (with and without
`LIGHTGO_EDITOR_PLAY=1`, resize) are clean under both normal and
`VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true` (debug builds, 0 VUID/SYNC lines).

À-trous optimization: DONE and committed (55de1ea). Changes: kernel 5x5 B3 -> 3x3
`[1 2 1]/4`, default iterations 4 -> 5 (63 px footprint); depth slope computed once in
the temporal pass and stored in `gb_motion.w` (variance + à-trous read it); variance
3x3 blur only in iteration 0; reciprocals hoisted out of the tap loop; normal weight
`^64` by squaring. CPU copies/tests in `denoise/math.rs` updated. Builds, tests pass.

Perf (release, 1280x720, mailbox, RTX 4060 Laptop, averaged ~6 s, GPU ms):

| scene | trace | temporal | variance | atrous | composite | total |
|---|---|---|---|---|---|---|
| default, raw | 0.64 | - | - | - | 0.06 | 0.69 |
| default, denoised | 0.64 | 0.20 | 0.05 | 0.65 | 0.07 | 1.61 |
| lights_demo 1 spp raw | 0.67 | - | - | - | 0.04 | 0.72 |
| lights_demo 1 spp denoised | 0.94 | 0.34* | 0.04 | 0.62 | 0.07 | 2.01 |
| lights_demo 2 spp denoised | 1.21 | 0.19 | 0.04 | 0.63 | 0.07 | 2.15 |
| lights_demo 4 spp raw | 1.10 | - | - | - | 0.04 | 1.14 |
| lights_demo 4 spp denoised | 1.45 | 0.19 | 0.04 | 0.63 | 0.07 | 2.39 |
| pbr_demo raw | 0.61 | - | - | - | 0.05 | 0.66 |
| pbr_demo denoised | 0.62 | 0.20 | 0.05 | 0.64 | 0.07 | 1.58 |

Denoiser ≈ 0.9-1.0 ms (before the optimization: à-trous alone 1.3-1.5 ms). (*) the
trace/temporal split at 1 spp is unreliable (timestamp boundary); trace+temporal sums:
1.30 / 1.40 / 1.67 ms at 1 / 2 / 4 spp. Run-to-run noise ±0.2 ms on trace.
`shadow_samples` default is now 2 (engine + lg_render + both demo scenes), committed.

Screenshots (`target/screenshots/denoise/`, not in git): default_final/noisy,
lights_raw_1spp, lights_denoised_1spp, lights_raw_4spp, lights_crop_raw1_denoised1_raw4
(3 crops stacked, 2x: denoised 1 spp is cleaner than raw 4 spp, textures sharp),
strafe_final/noisy/motion/history/variance (mid-strafe, lights_demo 1 spp; history view
shows short history only at disocclusions; no visible smearing in the final view).
pbr_demo needs `assets/external` (here: symlinks to the main repo's folders, git-ignored).

## Left (checklist)

- [ ] `docs/learn/14-denoising.md` (not started; client main.rs and AGENTS.md already link
      it): why RT is noisy, demodulating albedo, reprojection + motion vectors, history
      validation (depth/normal/id), disocclusion, variance estimation, à-trous (3x3 choice +
      numbers above), edge-stopping, ghosting vs noise, specular temporal-only rationale,
      why TAA later, limitations. Use the table and screenshots above.
- [ ] Optionally README / llms.txt mention of the denoiser and `LIGHTGO_DEBUG_VIEW`.
- [ ] Re-run the full gate once more, delete this file, final commit (message ends with
      `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`). Do not push.
- [ ] Report to the lead: design, perf table, screenshots + honest ghosting assessment,
      limitations, M7b recommendations.

## Gotchas

- `DenoisePush` must stay 64 B and match `denoise_common.glsl`; trace push constants are
  212 B (needs >= 256 B limit; checked at startup).
- Image arrays indexed by push constant need `shaderStorageImageArrayDynamicIndexing`.
- Denoiser images live in GENERAL forever (transitioned + cleared once in
  `DenoiseImages::new`); only the output image is transitioned per frame.
- `History::commit`/`MotionTracker::commit` only after a successful submit; early returns
  call `motion.abandon()`.
- Frame start has a global compute->compute barrier: required for cross-frame history
  hazards (sync validation).
- Unkeyed dynamic instances (effects/rockets) are treated as static; id check rejects their
  history. Shadows of moving objects on static surfaces ghost (classic SVGF limit).
- Memory: 140 B/pixel of extra images (~129 MB at 720p).
