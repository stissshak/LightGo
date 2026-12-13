//! Build script: compiles every GLSL shader in `<workspace>/shaders/` to SPIR-V.
//!
//! GPUs do not run GLSL directly. Vulkan only accepts SPIR-V, a binary intermediate
//! language, so we compile with `glslc` (from Google's shaderc) at build time. The output
//! goes to Cargo's `OUT_DIR` and is embedded in the binary with `include_bytes!` (see
//! `src/vulkan/shader.rs`), so the game never has to find shader files on disk.
//!
//! The compiler is `glslc` from `PATH`, or whatever the `GLSLC` environment variable
//! points at.

use std::path::{Path, PathBuf};
use std::process::Command;

/// File extensions glslc understands as shader stages (the extension picks the stage).
const STAGE_EXTENSIONS: &[&str] = &[
    "vert", "frag", "comp", "geom", "tesc", "tese", "mesh", "task", "rgen", "rchit", "rahit",
    "rmiss", "rint", "rcall",
];

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let shader_dir = manifest_dir.join("../../shaders");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("set by cargo"));
    let glslc = std::env::var("GLSLC").unwrap_or_else(|_| "glslc".to_owned());
    let release = std::env::var("PROFILE").is_ok_and(|p| p == "release");

    println!("cargo:rerun-if-env-changed=GLSLC");
    // Watching the directory catches added/removed shaders; each file is watched below.
    println!("cargo:rerun-if-changed={}", shader_dir.display());

    let mut entries: Vec<PathBuf> = std::fs::read_dir(&shader_dir)
        .unwrap_or_else(|e| panic!("cannot read shader directory {}: {e}", shader_dir.display()))
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    for path in entries {
        // Every file (including shared `.glsl` include files) triggers a rebuild on change.
        println!("cargo:rerun-if-changed={}", path.display());
        let is_stage = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| STAGE_EXTENSIONS.contains(&e));
        if is_stage {
            compile(&glslc, &path, &shader_dir, &out_dir, release);
        }
    }
}

fn compile(glslc: &str, src: &Path, include_dir: &Path, out_dir: &Path, release: bool) {
    let file_name = src
        .file_name()
        .expect("shader has a file name")
        .to_string_lossy();
    // `rt_triangle.comp` -> `rt_triangle.comp.spv`
    let out = out_dir.join(format!("{file_name}.spv"));

    let mut cmd = Command::new(glslc);
    cmd.arg("--target-env=vulkan1.3")
        .arg("-Werror")
        .arg("-I")
        .arg(include_dir)
        // Optimize in release; keep debug info in debug builds (for RenderDoc/Nsight).
        .arg(if release { "-O" } else { "-g" })
        .arg("-o")
        .arg(&out)
        .arg(src);

    let output = match cmd.output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => panic!(
            "\n\nShader compiler `{glslc}` not found.\n\
             LightGo compiles its GLSL shaders to SPIR-V with glslc (part of shaderc).\n\
             Install it (Arch/Manjaro: `sudo pacman -S shaderc`, Debian/Ubuntu: \
             `sudo apt install glslc`, or the LunarG Vulkan SDK), or point the GLSLC \
             environment variable at the binary.\n\n"
        ),
        Err(err) => panic!("failed to run `{glslc}`: {err}"),
    };
    if !output.status.success() {
        panic!(
            "\n\nFailed to compile shader {}:\n{}{}\n",
            src.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
