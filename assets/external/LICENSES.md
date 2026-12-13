# External sample assets: licenses and attribution

Everything in `assets/external/` except this file is **downloaded, not committed**
(`scripts/fetch_sample_assets.sh` / `.ps1`, git-ignored). The models come from the Khronos
[glTF-Sample-Assets](https://github.com/KhronosGroup/glTF-Sample-Assets) repository
(`Models/<name>/`); the license of each was checked in its `metadata.json` (also
downloaded next to the model) on 2026-12-13. They are used for local testing of the
renderer (`scenes/pbr_demo.json`), not shipped.

| Model | Files | License | Attribution |
|---|---|---|---|
| Flight Helmet | `FlightHelmet/glTF/` (`.gltf` + `.bin` + 15 PNG) | **CC0 1.0** (public domain) | Gary Hsu, 2018 (conversion from Maya). No attribution required; credited anyway. |
| Metal-Rough Spheres | `MetalRoughSpheres/glTF-Binary/MetalRoughSpheres.glb` | **CC BY 4.0** | © 2017 Analytical Graphics, Inc.; artist Ed Mackey. https://creativecommons.org/licenses/by/4.0/ |
| Alpha Blend Mode Test | `AlphaBlendModeTest/glTF-Binary/AlphaBlendModeTest.glb` | **CC BY 4.0** | © 2018 Analytical Graphics, Inc.; artist Ed Mackey. https://creativecommons.org/licenses/by/4.0/ |
| Damaged Helmet | `DamagedHelmet/glTF-Binary/DamagedHelmet.glb` | **CC BY 4.0** for the rebuild and glTF conversion (ctxwing, 2018), **based on an earlier version under CC BY-NC 4.0** (theblueturtle_, 2016) | "Damaged Helmet" by ctxwing (CC BY 4.0), after "Battle Damaged Sci-fi Helmet - PBR" by theblueturtle_ (CC BY-NC 4.0). |

**Caveat (Damaged Helmet):** the earlier version it derives from is *non-commercial*
(CC BY-NC 4.0). Fine for local development and screenshots of the engine; do **not** ship
it in a commercial product. The other three have no such restriction.

Not used: Sponza (Crytek's CRYENGINE limited license agreement, not an open license).
