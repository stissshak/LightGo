//! `lightgo`: the engine's command line tool. One command so far:
//!
//! ```sh
//! cargo run -p lightgo-cli -- new ../my_game [--name "My Game"]
//!     [--engine-path PATH | --git URL [--branch B | --tag T | --rev R]]
//! ```
//!
//! See `lightgo_cli` (src/lib.rs) and docs/learn/21-game-projects.md.

use anyhow::{Result, bail};

const USAGE: &str = "usage: lightgo new <path> [--name NAME] \
    [--engine-path PATH | --git URL [--branch B | --tag T | --rev R]]\n\
    Creates a standalone game project that uses the LightGo engine (by default: the \
    engine checkout this tool was built from, as a path dependency).";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("new") => {
            let req = lightgo_cli::parse_new(&args[1..])?;
            let files = lightgo_cli::generate(&req)?;
            let dir = files
                .first()
                .and_then(|f| f.parent())
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            println!("Created {dir}:");
            for f in &files {
                println!("  {}", f.display());
            }
            println!(
                "\nNext:\n  cd {dir}\n  cargo run              # play\n  \
                 cargo run -- editor    # edit scenes/main.json\n  \
                 cargo run -- server    # dedicated server\n\
                 The first build compiles the engine (a few minutes)."
            );
            Ok(())
        }
        Some("--help" | "-h" | "help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command {other:?}\n{USAGE}"),
    }
}
