# LightGo level conventions (cheat sheet)

Served by `lightgo-mcp` as `lightgo://level-conventions`. The full manual is
`lightgo://guide`; value shapes are in `lightgo://catalog`. Every number below comes from
the `MoveConfig` defaults and was measured with the real movement code at 64 ticks/s
(`apps/mcp/tests/guide.rs` keeps them true).

## Units and axes

- Meters, seconds. Angles: radians inside components, but tools accept degrees with
  `{"yaw_pitch_roll_deg": [yaw, pitch, roll]}` wherever a rotation is expected.
- **+Y is up.** The floor's top surface is **y = 0**.
- **Yaw 0 looks toward -Z**; positive yaw turns left (counter-clockwise seen from above);
  at yaw 0, +X is to the player's right. In words: -Z = north / forward, +X = east.
- The simulation runs at **64 ticks per second**.

## The player

| quantity | value |
|---|---|
| collision box (standing) | 0.8 x 1.8 x 0.8 m (half width 0.4 m); position = feet = bottom center |
| collision box (crouched) | 0.8 x 1.2 x 0.8 m |
| eye height | 1.65 m above the feet (crouched 1.05 m); feet hover 0.01 m above the ground |
| run speed | 7 m/s (crouched 3.15 m/s) |
| gravity / jump take-off speed | 20 m/s² / 6.32 m/s |
| jump apex | 1.0 m; a flat jump lasts 0.625 s (40 ticks) |

## What a player can reach

| obstacle | limit (measured) | design with |
|---|---|---|
| step walked up automatically | **0.45 m** (0.46 m blocks) | 0.3 m steps |
| ledge climbed with a running jump | **1.0 m** (1.01 m fails) | at most 0.9 m |
| gap crossed with a running jump (same height, edge to edge) | **5.2 m** (5.3 m fails) | at most 4 m |
| headroom to walk standing (floor top to ceiling bottom) | **1.81 m** | at least 2.2 m (doors), 3 m (rooms) |
| headroom to pass crouched | 1.21 m | at least 1.4 m |
| corridor width | 0.8 m | at least 1.2 m |

Crouching does not raise the feet (crouch-jumping does not reach higher ledges). There are
no slopes: every collider is an axis-aligned box. Stairs are stacked boxes.

## Meshes (default mesh library)

All eight meshes are the same **unit cube centered on its origin (-0.5..0.5)**, each with
its own material color (linear RGB):

| mesh | color |
|---|---|
| `floor_cube/0` | grey (0.45, 0.45, 0.45) |
| `wall_cube/0` | sand (0.70, 0.62, 0.50) |
| `pillar_cube/0` | blue (0.20, 0.30, 0.60) |
| `stairs_cube/0` | orange (0.80, 0.42, 0.12) |
| `platform_cube/0` | yellow (0.75, 0.65, 0.18) |
| `ledge_cube/0` | red (0.70, 0.12, 0.10) |
| `crate_cube/0` | brown (0.42, 0.26, 0.10) |
| `corridor_cube/0` | green (0.22, 0.50, 0.25) |

No other mesh names exist (new meshes cannot be added through tools). In live mode
`status` lists the names the app actually loaded. Any color: add `MaterialOverride`.

## A level piece

One entity per box: `Transform` + `StaticMesh` + `BoxCollider`, with a unique name.

```json
{"name": "platform", "components": {
  "Transform": {"translation": [8, 0.75, -8], "scale": [4, 1.5, 4]},
  "StaticMesh": {"mesh": "platform_cube/0"},
  "BoxCollider": {}}}
```

- To place a box with corners `min`, `max`: **translation = (min + max) / 2, scale =
  max - min**. Example: x 6..10, y 0..1.5, z -10..-6 gives translation `[8, 0.75, -8]`,
  scale `[4, 1.5, 4]`.
- `BoxCollider {}` (center 0, half extents 0.5) is exactly the unit-cube mesh, so it
  matches the visual at any scale. Do not change it unless you want an invisible wall or
  a walk-through piece on purpose.
- Rotation: leave it at identity. Collision is axis-aligned; a 90° turn about Y is exact,
  any other angle makes the collider the (bigger) box around the rotated box.

## Repeated pieces: prefabs

Anything that appears more than twice (pillars, crate stacks, doorways) should be a
**prefab** (`prefabs/<name>.prefab.json`): build one copy, `create_prefab_from_entities`,
then `instantiate_prefab` the others (guide section 4.12). Edit one instance and
`apply_overrides_to_prefab` to change all of them. Instance entities are named
`<instance>/<member>` and follow the same rules as any piece (collider, mesh, placement);
move a whole instance by its root's `Transform`.

## Rules for a playable level

1. **Floor top at y = 0**, covering the whole play area, at least 0.2 m thick
   (e.g. translation `[0, -0.25, 0]`, scale `[40, 0.5, 40]`).
2. **Stay inside x and z -20..20** (the test level's extent; spawn and respawn searches use
   radii up to 17 m), and below ~10 m height.
3. **Keep the spawn area clear:** nothing solid within **5 m of the origin** (x, z) between
   y = 0 and y = 2, and floor under all of it. The offline client spawns the player at the
   origin facing -Z; online, players spawn on a ring of radius 1.25 to 4.5 m.
4. **Close the edges with walls** (e.g. 3 to 4 m high, 0.5 m thick). There is no kill
   plane: a player who walks off the floor falls forever.
5. Every visible solid piece has a `BoxCollider`; every collider is visible (has a
   `StaticMesh`) unless invisible walls are intended.
6. Raised areas need a way up: steps of at most 0.45 m (use 0.3 m), or a jump of at most
   1.0 m (use 0.9 m) from a standing surface.
7. Names are unique and readable (`wall_north`, `step_3`, `platform_east`).
8. Scene files are **offline levels**: `LIGHTGO_LEVEL=scenes/x.json cargo run --release -p
   client`. The dedicated server and online play load glTF levels only.
