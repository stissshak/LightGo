# 04 — The game loop, interpolation and shooter movement

This page explains `crates/lg_engine`: how a frame is structured (`App`), why the
simulation runs at a fixed tick rate while rendering runs as fast as it can, and how the
character controller (`movement::step`) produces the "feel" of a Quake/CS-style shooter.

## 1. Fixed timestep: simulate in equal steps

The naive game loop is "every frame, move things by `speed * frame_dt`". That breaks in
three ways:

1. **Different results on different machines.** A 60 fps and a 240 fps player integrate
   gravity with different step sizes and get (slightly) different jump arcs. Floating-point
   math with different inputs gives different rounding, and differences grow over time.
2. **Netcode needs a shared clock.** The server and clients must talk about "tick 812",
   not "about 12.7 seconds in".
3. **Physics blows up** with huge `dt` (a frame hitch of 200 ms tunnels you through walls).

So the simulation advances only in *ticks* of exactly `dt = 1/64 s` (`FixedClock` in
`lg_core`). Real time is *accumulated*, and we run as many ticks as fit:

```rust
// App::update(frame_dt), simplified (crates/lg_engine/src/app.rs)
let ticks = clock.accumulate(frame_dt);       // accumulator += frame_dt; how many whole ticks?
for _ in 0..ticks {
    copy Transform -> PreviousTransform;      // remember the "before" state
    clock.advance();                          // accumulator -= dt; tick += 1
    run FixedUpdate systems;                  // the simulation, always with the same dt
}
let alpha = clock.alpha();                    // leftover time / dt, in 0..1
run Update systems;                           // per-frame, non-simulation
run Extract systems;                          // build the RenderSnapshot (plain data)
```

At 144 fps a frame is ~6.9 ms, a tick is 15.6 ms, so most frames run 0 ticks and every
2nd or 3rd frame runs 1. At 30 fps, every frame runs 2-3 ticks. Either way the
*simulation* is identical. `FixedClock` caps the ticks per frame (8) so a long stall
(debugger breakpoint) doesn't trigger a "spiral of death" where catching up takes longer
than real time.

Rule (from CLAUDE.md): gameplay never reads wall-clock time. FixedUpdate systems read the
`CurrentTick` and `FixedDt` resources. The only code allowed to look at `Instant::now()` is
the loop driver itself (`App::run_headless`, the client's window loop).

## 2. Interpolation: smooth pictures from a 64 Hz simulation

If the renderer drew the latest tick directly, motion would judder: at 144 fps some frames
show the same tick twice, others jump a whole tick. So we keep two states per entity,
`PreviousTransform` (end of the last-but-one tick) and `Transform` (end of the last tick),
and draw a blend:

```rust
// interp.rs
let drawn = previous.lerp(&current, alpha);   // translation lerp, rotation slerp
```

`alpha` is "how far the accumulator is toward the next tick". Example: tick 10 put a player
at x=1, tick 11 at x=2; half a tick of real time later (`alpha = 0.5`) we draw x=1.5.

The cost: what you see is up to one tick (~16 ms) old. That's the standard trade-off.
(Later, the *local* player's view angles will be applied from the newest mouse input every
frame, so aiming never feels delayed.)

The renderer never touches the `World`: the Extract stage copies what it needs into a
`RenderSnapshot { camera, objects: Vec<RenderObject> }`. Plain data means the renderer
could run on another thread, and `lg_engine` and `lg_render` don't depend on each other.

## 3. Why movement must be deterministic (client-side prediction)

In an authoritative-server game the server decides where everyone is. If the client waited
for the server before moving, every key press would take a full round trip (50-150 ms) to
show up. Unplayable. So the client **predicts**:

```text
tick 812: client samples input I812, sends it, and immediately runs
          state813 = step(state812, I812)       // shows this right away
... the server receives I812, runs the same step(state812, I812) -> its state813
... ~RTT later the client gets "your state at tick 813 is S"
          if S == predicted state813: nothing to do (the normal case)
          else: state = S; re-run step() for inputs 813..now ("reconciliation")
```

This only works if `step` gives *bit-identical* results on client and server for the same
input. That's why `movement::step` is a **pure function**:

```rust
pub fn step(state: &MoveState, input: &PlayerInput, cfg: &MoveConfig,
            world: &dyn CollisionWorld, dt: f32) -> MoveState
```

- no hidden inputs: no clock, no random numbers, no global state, no `HashMap` iteration
  order;
- fixed `dt`;
- the input is **quantized first**: the client predicts with `input.quantized()` (the
  exact values the server will decode from the 11-byte packet), not with its raw floats;
- `MoveState` contains everything that carries over between ticks (even `jump_held`).

The test `deterministic_bit_identical` runs 2000 pseudo-random inputs twice and compares
every field with `f32::to_bits`, and also checks that resuming from a mid-way state (what
reconciliation does) reproduces the same trajectory.

There is also a **golden-value test** (`demo::tests::golden_demo_final_position`): it runs
the `sim_demo` scene and script for 320 ticks and compares the final position and yaw with
hard-coded `f32` bit patterns. "Same result twice on my machine" can't catch a difference
*between* machines; a constant recorded once can. If it fails after an intentional movement
change, update the constants; if it fails without one, something broke determinism.

### Determinism rules

Simulation code (`movement`, collision, input quantization, `sim_math`) follows these:

1. **`+ - * /` and `sqrt` are allowed.** IEEE-754 requires them to be *correctly rounded*
   (exact answer, rounded to the nearest float), so every conforming CPU gives the same
   bits. The same holds for operations whose exact result always fits: `abs`, `min`,
   `max`, `clamp`, `floor`, `round`, `%`/`rem_euclid`. glam's `dot`, `cross`, `length`,
   `normalize`, `lerp` are built from these and are fine.
2. **Trig and other transcendental functions come from `lg_engine::sim_math`** (backed by
   the `libm` crate), never from `std`. `f32::sin`, `cos`, `atan2`, `powf`, `exp`, `ln`, ...
   call the OS's C math library (glibc on Linux, the MSVC CRT on Windows). Those are *not*
   required to be correctly rounded and do differ in the last bit. `libm` is plain Rust
   code, so it computes the same bits everywhere.
3. **No `mul_add` (FMA).** A fused multiply-add rounds once instead of twice, so
   `a.mul_add(b, c) != a * b + c` in the last bit. Rust never fuses on its own (there is
   no fast-math), so just don't call it. (Checked: the golden test passes with
   `RUSTFLAGS="-C target-cpu=native"` on an FMA-capable CPU.)
4. **No glam helpers that hide trig**: `Quat::from_rotation_y/x`, `Quat::slerp`,
   `Vec2::from_angle`, `Vec3::angle_between`, ... Use `sim_math::quat_from_rotation_y`
   etc. instead.
5. **Quantize first**: simulate with `input.quantized()`, the exact values the server
   decodes.

The guard is `crates/lg_engine/clippy.toml`: a `disallowed-methods` list with all of the
above, so `cargo clippy -- -D warnings` fails if one sneaks into `lg_engine`. Clippy uses
the `clippy.toml` nearest to the crate, so the renderer can still use `std` trig. (In a test
that *compares* against `std` on purpose, allow it locally with
`#[allow(clippy::disallowed_methods)]`.)

Rendering-only code (interpolation's `Transform::lerp`, which uses `slerp`) doesn't need to
be deterministic: it never feeds back into the simulation.

## 4. The movement model (Quake → Half-Life → CS/Source)

Units: meters, seconds, radians. +Y is up, yaw 0 looks down -Z.

### Wish direction

The input says *where you want to go*, relative to where you look:

```rust
let (forward, right) = flat_basis(yaw);            // horizontal only: looking down doesn't slow you
let wish = right * axis.x + forward * axis.y;      // axis normalized if longer than 1
let wish_dir = wish.normalize();
let wish_speed = wish.length() * max_speed;        // * crouch_speed_factor when crouched
```

### Ground: friction, then acceleration

```rust
// Friction: lose a fixed fraction of speed per second, with a floor (stop_speed)
let control = speed.max(stop_speed);               // slow speeds stop quickly, not asymptotically
let new_speed = (speed - control * friction * dt).max(0.0);

// Acceleration: only up to wish_speed *along wish_dir*
let current = velocity.dot(wish_dir);
let add = wish_speed - current;
if add > 0.0 {
    velocity += wish_dir * (accel * wish_speed * dt).min(add);
}
```

With `accel = 10` you'd reach full speed in ~0.1 s without friction; friction (6) eats part
of every tick's gain, which is what makes starting and stopping feel "weighty but snappy".
Releasing the keys at 7 m/s stops you in ~0.3 s.

Note the cap compares `velocity.dot(wish_dir)`, the speed *in the wished direction*, not
the total speed. On the ground we additionally clamp the total speed after accelerating
(Source does this too), otherwise running diagonally into a wall would be faster than
running freely.

### Air: the same formula with a tiny cap → strafe-jumping

```rust
let current = velocity.dot(wish_dir);
let add = air_wish_speed_cap - current;            // cap ~0.8 m/s instead of 7 m/s
if add > 0.0 {
    velocity += wish_dir * (air_accel * wish_speed * dt).min(add);
}
```

Holding forward in the air does nothing once you already move forward faster than 0.8 m/s.
But if `wish_dir` is (almost) **perpendicular** to your velocity, `current ≈ 0`, so each
tick adds up to 0.8 m/s sideways. A sideways push on a moving object barely rotates it but
*lengthens* it: `|v'| = sqrt(v² + 0.8²)`. Keep turning the mouse so the wish direction stays
perpendicular and the speed keeps growing. That's air strafing; combined with jumping
(friction only applies on the ground, and the jump happens *before* friction on the landing
tick) it's bunny hopping. Nobody coded it on purpose: it emerges from "cap the projection,
not the length". The `sim_demo` example shows speed rising from 7.0 to ~8.4 m/s this way,
and the test `air_strafing_gains_speed` checks it.

### Gravity and jumping

```rust
jump_speed = (2.0 * gravity * jump_height).sqrt();   // from v² = 2 g h
// in the air, gravity is applied half before and half after the move:
velocity.y -= 0.5 * gravity * dt;  move();  velocity.y -= 0.5 * gravity * dt;
```

The half-and-half split makes the position follow the exact parabola
`y = v·t - g·t²/2` at every tick, so the jump apex matches `jump_height` (test:
`jump_apex_matches_config`) regardless of tick rate. You must release and re-press jump
(`jump_held`) unless `auto_bunnyhop` is set.

### Crouch

The box shrinks from the top immediately (feet stay put); max speed is multiplied by
`crouch_speed_factor`; the eye height moves toward the crouch height at
`eye_height_speed` so the camera glides instead of snapping. Standing up sweeps the box
upward first: under a low ceiling you stay crouched.

### Collision: collide-and-slide, step-up, slope limit

The player is an axis-aligned box. `CollisionWorld::sweep_aabb(center, half, delta)` answers
"where along `delta` does the box first touch something, and what's the normal there?".
`AabbWorld` implements it for boxes and infinite half-spaces; Rapier can implement it later.

- **Collide and slide**: move until the hit, back off by a 1 cm `SKIN`, remove the part of
  the velocity going into the surface, and use the remaining time to keep moving:
  ```rust
  fn clip_velocity(v: Vec3, n: Vec3) -> Vec3 { v - n * v.dot(n) }
  ```
  At most `MAX_SLIDE_ITERATIONS` (4) times per tick. In an inside corner two planes block;
  we slide along their crease (`n1.cross(n2)`), and with three we stop.
- **Step-up**: if the ground move hit something, try the same move again lifted by
  `step_height` (0.45 m), then put the feet back down. Keep whichever try got farther. A
  0.3 m ledge is walked onto; a 0.6 m one blocks (test `climbs_low_step_but_not_high_one`).
- **Ground check**: after moving, look down (as far as a step when we were walking, so we
  stick to stairs going down). A surface is ground only if `normal.y >= 0.7` (~45°). On a
  steeper slope you are "in the air": gravity pulls, collision slides you down it.
- **View**: yaw/pitch accumulate `look_delta`; yaw wraps to `[-π, π)` (big floats lose
  precision), pitch is clamped to ±89°.

## 5. From mouse and keyboard to one input per tick

The OS delivers input per *frame* (144 Hz), the simulation wants one `PlayerInput` per
*tick* (64 Hz). `lg_engine::input_mapping::InputMapper` bridges the two:

```rust
// once per frame, before app.update():
mapper.push_frame(&FrameInput { mouse_delta_px, forward, jump, fire, .. });
// once per tick, in a FixedUpdate system:
let input = mapper.next_tick(tick, frame_ticks.remaining());
```

- **Mouse**: `pixels * sensitivity` radians, with screen-to-world signs: mouse right is
  negative yaw (turn right), mouse up (negative screen y) is positive pitch. Frames that
  run 0 ticks just accumulate; a frame that runs N ticks splits its movement into N equal
  parts (the `FrameTicks` resource tells the system how many are left).
- **Remainder carry**: on the wire a look delta is an `i16` count of `LOOK_UNIT`
  (~0.0055°). We send whole units and keep the rest for the next tick, so slow, precise
  aiming isn't rounded away to zero.
- **Latching**: a button down at any point since the last tick counts as down for the next
  tick, so a 10 ms tap of jump between two ticks is never lost.
- The output is already quantized, so it can be fed to prediction and sent as is.

On the platform side (`lg_platform`), aiming uses raw `DeviceEvent::MouseMotion` (no OS
pointer acceleration, keeps working when the cursor can't move), and
`window.set_cursor_captured(true)` locks + hides the cursor (falling back to "confined to
the window" where locking isn't supported). Losing focus releases it automatically.

## 6. Level collision

`AabbWorld::from_aabbs(boxes)` builds collision from a list of world-space boxes, e.g. one
per mesh node from the asset loader. It accepts `Aabb`s or plain `(min, max)` /
`[min, max]` `Vec3` pairs, skips boxes with NaN/infinite corners, and keeps the order
(ties between equally-near hits go to the earlier box, so client and server must build the
list identically).

## 7. ECS glue

Player entity: `(Player, MoveState, CurrentInput, Transform, PreviousTransform)` (+ `Camera`
for the local player). In FixedUpdate, an input system fills `CurrentInput`, then
`player_movement_system` runs `step` and writes `Transform`. lg_ecs runs systems in
insertion order, so add the input system before `MovementPlugin`.

Try it: `cargo run -p lg_engine --example sim_demo` (add `-- --every-tick` to see each
tick, or `-- --realtime` to run it at real speed through `App::run_headless`, like a
dedicated server).
