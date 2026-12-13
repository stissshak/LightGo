# Download a few well-known glTF PBR test models from the Khronos glTF-Sample-Assets
# repository into assets\external\ (git-ignored: these binaries are never committed).
# Licenses and attributions: assets\external\LICENSES.md.
#
# Usage (PowerShell, from anywhere):  powershell -ExecutionPolicy Bypass -File scripts\fetch_sample_assets.ps1
# Linux/macOS: scripts/fetch_sample_assets.sh does the same.
$ErrorActionPreference = 'Stop'
# Older Windows PowerShell defaults to TLS 1.0, which GitHub refuses.
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$Root = Split-Path -Parent $PSScriptRoot
$Dest = Join-Path $Root 'assets\external'
$Base = 'https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/main/Models'

function Fetch($Url, $File) {
    if ((Test-Path $File) -and ((Get-Item $File).Length -gt 0)) {
        Write-Host "  have $File"
        return
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $File) | Out-Null
    Write-Host "  get  $Url"
    # -UseBasicParsing: works without Internet Explorer's engine (Server Core, PS 5.1).
    Invoke-WebRequest -Uri $Url -OutFile "$File.part" -UseBasicParsing
    Move-Item -Force "$File.part" $File
}

function Model($Name, $Variant, [string[]]$Files) {
    Write-Host $Name
    Fetch "$Base/$Name/metadata.json" (Join-Path $Dest "$Name\metadata.json")
    foreach ($f in $Files) {
        Fetch "$Base/$Name/$Variant/$f" (Join-Path $Dest "$Name\$Variant\$f")
    }
}

Model 'DamagedHelmet' 'glTF-Binary' @('DamagedHelmet.glb')
Model 'MetalRoughSpheres' 'glTF-Binary' @('MetalRoughSpheres.glb')
Model 'AlphaBlendModeTest' 'glTF-Binary' @('AlphaBlendModeTest.glb')
$fh = 'FlightHelmet_Materials'
$files = @('FlightHelmet.gltf', 'FlightHelmet.bin')
foreach ($mat in 'GlassPlasticMat', 'LeatherPartsMat', 'LensesMat', 'MetalPartsMat', 'RubberWoodMat') {
    foreach ($map in 'BaseColor', 'Normal', 'OcclusionRoughMetal') {
        $files += "${fh}_${mat}_${map}.png"
    }
}
Model 'FlightHelmet' 'glTF' $files

Write-Host 'Done. See assets\external\LICENSES.md; try: $env:LIGHTGO_LEVEL="scenes/pbr_demo.json"; cargo run -p client'
