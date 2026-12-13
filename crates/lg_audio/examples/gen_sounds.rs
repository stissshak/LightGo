//! Writes LightGo's placeholder sound effects to `assets/sounds/*.wav` (or the folder
//! given as the first argument). Deterministic: rerunning it produces identical files.
//!
//! ```text
//! cargo run -p lg_audio --example gen_sounds
//! ```
//!
//! Recipes: `lg_audio::synth`. A test (`committed_files_match_the_generator`) fails if
//! the committed files and the recipes drift apart.

fn main() -> std::io::Result<()> {
    let dir = std::env::args_os().nth(1).map_or_else(
        || std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds"),
        std::path::PathBuf::from,
    );
    for path in lg_audio::synth::write_all(&dir)? {
        let len = std::fs::metadata(&path)?.len();
        println!("{} ({:.1} KB)", path.display(), len as f64 / 1024.0);
    }
    Ok(())
}
