# 17: Audio (sound effects, 3D positional sound)

Until now LightGo was silent. A shooter without sound is half a game: you hear an enemy
behind you before you see them, a hit marker *click* tells you the shot counted, footsteps
tell you how fast you move. This milestone adds `crates/lg_audio` and hooks it to the
client's gameplay events.

Code map:

| File | What it does |
|---|---|
| `crates/lg_audio/src/lib.rs` | `Audio` (device or silent fallback, `load`, `play_2d`, `play_3d`, `set_listener`, volumes), `Sfx`, `SoundBank` |
| `crates/lg_audio/src/spatial.rs` | distance attenuation, panning, decibels (pure math, tested) |
| `crates/lg_audio/src/footsteps.rs` | footstep / jump / land state machine (tested) |
| `crates/lg_audio/src/synth.rs` | deterministic placeholder sound recipes + WAV writer |
| `crates/lg_audio/examples/gen_sounds.rs` | writes `assets/sounds/*.wav` |
| `crates/lg_game/src/client_combat.rs` | `GameSound` events (own/remote shots, explosions, hits, hurt, respawn) |
| `crates/lg_client/src/audio.rs` | events -> sounds, footsteps from predicted movement |
| `crates/lg_client/src/settings.rs` | `audio` section of `client_settings.json` |
| `crates/lg_editor/src/play_audio.rs` | footsteps in the editor's Play mode |

## 1. How a computer makes sound: the audio thread and its callback

A speaker is driven by a stream of **samples**: numbers between -1 and 1, typically 48 000
per second per channel (the *sample rate*). The sound card (DAC) turns each number into a
voltage at exactly that rate. It never waits: if the next sample is not there in time, you
hear a click or a gap (an **underrun**, "xrun").

So the OS does not let you "write sound whenever". It works the other way around: the
audio system (WASAPI on Windows; ALSA on Linux, which PipeWire and PulseAudio serve too)
**calls you**, on its own high-priority thread, every few milliseconds: "fill this buffer
of 480 samples now". That function is the **audio callback**. Everything audible happens
inside it: read the playing sounds, scale them by their volume, add them together, write
the result.

Rules for code that runs in the callback (kira follows them; we never write such code):

- **Never block.** No locks that the game thread might hold, no file I/O, no `println!`.
  If the callback waits 10 ms for a mutex, the buffer is late and you hear it.
- **Never allocate.** `malloc` may take a lock or ask the OS for memory: unpredictable time.
- Communicate with the game thread through **lock-free queues**: the game pushes
  "play sound X at volume Y" commands, the callback pops them at the start of each buffer.

That is why `Audio::play_2d` returns immediately: it only queues a command (kira's
`AudioManager` is the game-side end of those queues). It is also why `Audio::load` decodes
the whole WAV into memory up front: the callback must have the samples ready to read.

```
game thread (60-240 Hz)                      audio thread (every ~10 ms)
  play_3d(shot, pos) --> [lock-free queue] -->  start voice
  set_listener(cam)  --> [lock-free queue] -->  tween volume/pan of voices
                                                mix all voices -> buffer -> DAC
```

### Library choice: kira (on cpal)

We use [kira](https://docs.rs/kira) 0.12, which sits on [cpal](https://docs.rs/cpal) (the
Rust cross-platform audio I/O layer). The alternative was raw cpal plus our own mixer.

- kira gives us, already debugged: the callback and its lock-free command queues, a mixer
  with tracks (the SFX track is the SFX volume slider), WAV decoding and resampling (our
  22 050 Hz files play on a 48 000 Hz device), and **tweens** (smooth parameter changes;
  section 4).
- Raw cpal would mean writing all of that, including the hardest part to get right (the
  real-time-safe callback), for no gameplay gain.
- kira 0.12 builds on our pinned Rust 1.93, has no C dependencies beyond the system's ALSA
  library on Linux, and its features let us compile only what we use (`cpal`, `wav`,
  `pcm`: no MP3/OGG/FLAC decoders, no D-Bus realtime scheduling).

kira also has *spatial tracks* (its own listener/emitter 3D). We deliberately do the 3D
math ourselves (section 3) and pass kira only a volume and a pan: the math is ~30 lines,
unit tested, and you can read exactly what happens.

## 2. Mixing

**Mixing** is addition: the output sample is the sum of every playing sound's sample at
that moment, each multiplied by its volume. Two consequences:

- Loud sounds can sum to more than 1.0 and **clip** (flattened peaks, harsh distortion).
  That is why our placeholder sounds peak well below 1, the master volume defaults to 0.8,
  and your own gun plays at 0.55: in a fire fight many sounds overlap.
- Volumes multiply along the path: `sound volume x SFX track x master`. Humans hear
  loudness logarithmically, so volumes are usually given in **decibels**:
  `dB = 20 log10(amplitude)`. Half the amplitude is -6 dB; kira treats -60 dB as silence.
  `spatial::amplitude_to_db` converts our linear 0..1 values.

Tracks are groups in the mixer: every effect plays on the `sfx` sub-track, which feeds the
main track. Changing the SFX volume is one number on that track, not one per sound. Music
or voice chat would get their own tracks and sliders.

## 3. Spatialization: where does it come from?

`Audio::play_3d(sound, position, volume)` computes two numbers from the listener (the
camera) and the source position:

**Distance attenuation.** A sound spreads its energy over a sphere whose area grows with
r^2, so its amplitude falls like 1/r: -6 dB per doubling of the distance. We use the
"inverse distance, clamped" model (OpenAL's default, used by most engines):

```
gain = 1                       if d <= min_distance   (2 m: no infinite loudness up close)
gain = min_distance / d        beyond it              (1/r)
       x linear fade to 0 over the last 25% before max_distance (120 m)
```

Past `max_distance` the sound is not played at all, which saves a voice.

**Panning.** Project the direction to the source onto the listener's right vector:
`pan = dot(normalize(source - ear), right)`, +1 fully right, -1 fully left. Stereo
cannot tell front from back, so a sound straight ahead and straight behind both pan to 0
(head-related transfer functions, HRTF, could fix that; later). We cap the pan at 0.8: a
sound only one ear hears is unnatural and unpleasant on headphones.

kira applies the pan with a **constant-power law**: left gain `sqrt(1 - m)`, right gain
`sqrt(m)` with `m = (pan + 1) / 2`. With a plain linear crossfade (`1 - m`, `m`) a sound in
the center would be at 0.5 + 0.5 amplitude, which *sounds* quieter than at either side;
with square roots the total power `left^2 + right^2` stays constant as it moves.

**Following the listener.** A rocket explosion lasts over a second; if you turn your head
meanwhile, it should move to the other ear. `Audio::set_listener` (once per frame)
recomputes gain and pan for every 3D sound still playing and sends them to kira with a
20 ms tween (next section).

**Doppler** (not done): a source approaching you is heard at a higher pitch, receding at a
lower one, `f' = f * c / (c - v_towards)` with `c` = 343 m/s. It needs source velocities
(rockets have them) and would be kira's `playback_rate`. At our speeds (rockets ~25 m/s:
about 7% pitch shift) it is a nice-to-have.

## 4. Latency, and why changes are tweened

**Latency** is the delay from "the game decided to play a sound" to "air moves". It adds up:

1. up to one game frame until our code runs (4-16 ms),
2. the command waits for the next callback (up to one buffer: ~5-10 ms),
3. the buffer itself plays out (~10 ms), plus the OS mixer (PipeWire/WASAPI: ~5-20 ms).

So 20-50 ms in total is normal. Smaller buffers mean lower latency but a higher risk of
underruns (each callback has less slack). kira uses cpal's default device configuration;
we have not tuned the buffer size.

This is also why **your own shot is played from the predicted shot** (`GameSound::OwnShot`,
pushed in `ClientCombat::on_predicted`), not from the server's confirmation: that would
add a whole network round trip (50-150 ms) on top. Hits are different: only the server
knows whether you hit (lag compensation, `07-weapons-and-lag-compensation.md`), so the hit
marker click waits for it, like the visual marker.

Parameter changes (volume, pan) happen at buffer boundaries. Jumping a sound's volume
from 1.0 to 0.2 between two samples is a step in the waveform, heard as a click
("zipper noise" when it happens repeatedly). A **tween** ramps the value over a few
milliseconds instead: we use 20 ms for re-spatialization and 50 ms for volume sliders.

## 5. Audio is never part of the deterministic simulation

The simulation (movement, combat) is deterministic: the same inputs give bit-identical
results on the client's prediction, the server, and every replay after a correction
(`04-game-loop-and-movement.md`, `06-netcode.md`). Audio must stay out of it:

- **It runs on its own clock.** The callback is driven by the sound card's crystal, not by
  our `Tick`. Two machines never agree on how many samples have played "by tick 1000", so
  anything the simulation read back from audio (has the sound finished? what is the
  current sample?) would differ between client and server.
- **Prediction replays ticks.** When the server corrects us, the client re-simulates up to
  ~15 ticks. If simulation code played sounds, every correction would replay footsteps
  and gunshots. So `GameSound::OwnShot` is only pushed for a *fresh* prediction
  (`on_predicted` is never called for replays), and footsteps are derived by *observing*
  the predicted state once per rendered frame (`lg_audio::footsteps`), never inside a tick.
- **The server has no ears.** It runs headless, often on machines without a sound card.
  `lg_audio` is a dependency of the client and the editor only; the server's
  `headless_deps` test fails if `lg_audio`, `kira` or `cpal` ever appear in its
  dependency tree.

The direction of data flow is one way: simulation -> events -> audio. Nothing flows back.

## 6. No device? Silence, not a crash

`Audio::new()` never fails. Without an output device (CI machines, a server, a broken
driver), or with `LIGHTGO_MUTE=1`, it logs why and returns the **silent backend**: the
same API, every call a no-op. Callers never write `if let Some(audio)`. Sounds are still
decoded on `load`, so a corrupt file is reported even on CI. A panic inside the backend's
startup is caught too: a sound driver bug must never take the game down.

The client logs which backend it got:

```
INFO lg_audio] Audio: kira/cpal (Alsa: Default Audio Device)
INFO lg_audio] Audio: 9/9 sounds loaded from assets/sounds
```

## 7. The placeholder sounds

`assets/sounds/*.wav` (rifle shot, rocket launch, explosion, hit marker, hurt, footstep,
jump, land, respawn; ~180 KB in total) are **generated**, not downloaded:
`cargo run -p lg_audio --example gen_sounds`. Recipes are in `synth.rs`, from three
ingredients:

- **noise** (a seeded xorshift random generator): the hiss of a shot, the rumble of an
  explosion;
- **oscillators** (`sin(2 pi f t)`, with the phase accumulated so frequency sweeps are
  smooth): the hit marker tick, the jump "hup";
- **envelopes** (volume over time; fast attack, exponential decay) and a one-pole
  **low-pass filter** (`y += a (x - y)`), which turns white hiss into a deep thump.

Math goes through `libm`, so the bytes are identical on every OS; a test regenerates them
and fails if the committed files drift from the recipes. The format is mono 16-bit PCM at
22 050 Hz: half of CD quality is plenty for short effects, and mono is what positional
sounds want (the mixer decides left/right).

## 8. What plays when

| Event | Source | 2D/3D |
|---|---|---|
| your shot | predicted shot (`GameSound::OwnShot`) | 2D |
| others' shots | their fire counter, at the interpolated time we *see* them fire | 3D at their eye |
| explosions | server event | 3D |
| hit marker / damage taken | server events | 2D |
| respawn | own combat state | 2D |
| footsteps / jump / land | predicted movement, `FootstepTracker` | 2D |

**Footsteps** (`footsteps.rs`): while on the ground, horizontal distance is accumulated and
every 1.8 m (a running stride) is one step, so cadence follows speed: walking is slower
than running, standing is silent. Leaving the ground with upward speed is a jump (walking
off a ledge is not); touching down after 0.2 s or more in the air is a landing (stair
bumps are not). A jump of more than 3 m in one frame is a teleport (respawn, a correction
snap) and plays nothing.

## 9. Settings

`client_settings.json` in the user config folder (see `lg_core::config`):

```json
{ "audio": { "master": 0.8, "sfx": 1.0 } }
```

Values are 0..1 (clamped). The file is shared with the graphics options; saving those
keeps the `audio` section. `LIGHTGO_MUTE=1` opens no device at all. The editor's Play mode
reads the same section and only opens the device on the first Play.

## 10. Next steps

- Other players' footsteps (from their replicated position and on-ground flag), so you can
  hear someone sneaking up.
- Occlusion: a ray cast from the listener to the source; if a wall is in the way, lower the
  volume and apply a low-pass filter (walls absorb high frequencies more).
- Reverb (a kira effect on a send track), different per room.
- Doppler for rockets, HRTF for front/back.
- An in-game volume menu (the settings file is the only UI for now).
