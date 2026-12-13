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

## Left (checklist)

- [ ] Perf: à-trous was 1.3-1.5 ms at 720p (4 iterations); target whole denoiser <= 1.0 ms.
      In progress (uncommitted if lost): hoisted reciprocals + `normal_weight_64` by squaring
      in `denoise_atrous.comp` (removing normal pow/decode alone saved 0.3 ms). Next ideas:
      precompute depth slope once (temporal pass -> `gb_motion.w`) instead of 4 loads per
      pass; drop the 3x3 specular neighborhood in temporal if needed; pack guide data; as last
      resort 3x3 kernel or default 3 iterations. Measure with `/tmp/lgperf/perf.sh` idea:
      `LIGHTGO_PRESENT_MODE=mailbox timeout -s INT 5 ./target/release/client`, read the 2nd
      `GPU ms` line (vsync lets clocks drop and inflates numbers).
- [ ] If CPU math changes (depth exponent now `|dz| / (offset * max(phi*slope, 1e-6 z))`),
      update `depth_exponent` in `denoise/math.rs` + `denoise_common.glsl` to match.
- [ ] Update registered-resource lists in tests: `crates/lg_command/src/tests.rs` (~line
      801, expects `["Environment", "MoveConfig"]`, now also `RenderSettings`), MCP tests /
      catalog / `docs/llm/mcp-guide.md` if they list resources. Run full `cargo test`.
- [ ] Gate: `cargo build`, `cargo test`, `cargo clippy --all-targets -- -D warnings`,
      `cargo fmt --check`, `cargo doc --no-deps --workspace` (check intra-doc links in new docs).
- [ ] Validation: client + editor, normal and `VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true`,
      with resize and editor play/stop (`LIGHTGO_EDITOR_PLAY=1`, smoke test).
- [ ] Screenshots: crops raw 1 / denoised 1 / raw 4 spp; mid-strafe (`LIGHTGO_AUTO_STRAFE=1.5
      LIGHTGO_SCREENSHOT_DELAY_SECS=2.2`); debug views motion + history (also mid-strafe);
      pbr_demo (needs `scripts/fetch_sample_assets.sh` or copy `assets/external` from main repo).
- [ ] Perf table: default level, lights_demo 1 and 4 spp, pbr_demo; decide
      `shadow_samples` default (engine `Environment` + `lg_render::DEFAULT_SHADOW_SAMPLES`;
      tests assert 4 in `lights.rs` and maybe MCP/docs).
- [ ] Docs: `docs/learn/14-denoising.md` (noise, demodulation, reprojection, validation,
      disocclusion, variance, à-trous, edge-stopping, ghosting vs noise, why TAA later);
      update AGENTS.md (`GpuInstanceData` 112 B, new env vars, shaders), README/llms.txt,
      `docs/learn/05`/`12` notes, client/editor top-of-file env lists (client done).
- [ ] Final commit (message ends with the Co-Authored-By line). Do not push.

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
