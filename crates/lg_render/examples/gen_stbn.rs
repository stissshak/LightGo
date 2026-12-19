//! Writes the spatiotemporal blue noise texture the reflection rays use
//! (`crates/lg_render/data/stbn/stbn_vec2_64x64x32.bin`; see `lg_render::blue_noise`).
//!
//! ```sh
//! cargo run --release -p lg_render --example gen_stbn [rounds]
//! ```

use lg_render::blue_noise;

fn main() -> std::io::Result<()> {
    let rounds = std::env::args()
        .nth(1)
        .and_then(|r| r.parse().ok())
        .unwrap_or(blue_noise::DEFAULT_ROUNDS);
    let start = std::time::Instant::now();
    let data = blue_noise::generate(blue_noise::DEFAULT_SEED, rounds);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("data/stbn/stbn_vec2_64x64x32.bin");
    std::fs::write(&path, &data)?;
    println!(
        "wrote {} ({} bytes, {rounds} rounds) in {:.1} s",
        path.display(),
        data.len(),
        start.elapsed().as_secs_f32()
    );
    Ok(())
}
