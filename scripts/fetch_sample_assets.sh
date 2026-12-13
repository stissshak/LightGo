#!/usr/bin/env sh
# Download a few well-known glTF PBR test models from the Khronos glTF-Sample-Assets
# repository into assets/external/ (git-ignored: these binaries are never committed).
# Licenses and attributions: assets/external/LICENSES.md.
#
# Usage (from anywhere in the repository):  sh scripts/fetch_sample_assets.sh
# Windows: scripts/fetch_sample_assets.ps1 does the same.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/assets/external"
BASE="https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/main/Models"

fetch() { # url file
    if [ -s "$2" ]; then
        echo "  have $2"
        return
    fi
    mkdir -p "$(dirname "$2")"
    echo "  get  $1"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 -o "$2.part" "$1"
    else
        wget -q -O "$2.part" "$1"
    fi
    mv "$2.part" "$2"
}

# model  variant-folder  files...
model() {
    name="$1"; variant="$2"; shift 2
    echo "$name"
    fetch "$BASE/$name/metadata.json" "$DEST/$name/metadata.json"
    for f in "$@"; do
        fetch "$BASE/$name/$variant/$f" "$DEST/$name/$variant/$f"
    done
}

model DamagedHelmet glTF-Binary DamagedHelmet.glb
model MetalRoughSpheres glTF-Binary MetalRoughSpheres.glb
model AlphaBlendModeTest glTF-Binary AlphaBlendModeTest.glb
FH=FlightHelmet_Materials
model FlightHelmet glTF FlightHelmet.gltf FlightHelmet.bin \
    ${FH}_GlassPlasticMat_BaseColor.png ${FH}_GlassPlasticMat_Normal.png ${FH}_GlassPlasticMat_OcclusionRoughMetal.png \
    ${FH}_LeatherPartsMat_BaseColor.png ${FH}_LeatherPartsMat_Normal.png ${FH}_LeatherPartsMat_OcclusionRoughMetal.png \
    ${FH}_LensesMat_BaseColor.png ${FH}_LensesMat_Normal.png ${FH}_LensesMat_OcclusionRoughMetal.png \
    ${FH}_MetalPartsMat_BaseColor.png ${FH}_MetalPartsMat_Normal.png ${FH}_MetalPartsMat_OcclusionRoughMetal.png \
    ${FH}_RubberWoodMat_BaseColor.png ${FH}_RubberWoodMat_Normal.png ${FH}_RubberWoodMat_OcclusionRoughMetal.png

echo "Done. See assets/external/LICENSES.md; try: LIGHTGO_LEVEL=scenes/pbr_demo.json cargo run -p client"
