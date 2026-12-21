//! `lightgo`: the engine's command line tool.
//!
//! ```sh
//! cargo run -p lightgo-cli -- new ../my_game [--name "My Game"]
//!     [--engine-path PATH | --git URL [--branch B | --tag T | --rev R]]
//! cargo run -p lightgo-cli -- package [--release|--debug] [--target linux|windows]
//!     [--out dist/] [--server] [--all-assets] [--archive zip|tar.gz] [--remote]
//! ```
//!
//! See `lightgo_cli` (src/lib.rs) and docs/learn/21-game-projects.md.

use anyhow::{Result, bail};

const USAGE: &str = "usage:\n  \
    lightgo new <path> [--name NAME] [--engine-path PATH | --git URL [--branch B | --tag T | --rev R]]\n    \
    Creates a standalone game project that uses the LightGo engine (by default: the \
    engine checkout this tool was built from, as a path dependency).\n  \
    lightgo package [--release | --debug] [--target linux|windows] [--out DIR] [--server] \
    [--all-assets] [--archive zip|tar.gz] [--remote] [--project DIR] [--offline]\n    \
    Run in a game project: builds it for players (release, no editor) and writes \
    DIR/<Game>/ (default DIR: ./dist) with the executable, the data the game uses, \
    settings, README and license notices. --server adds a headless dedicated server, \
    --all-assets ships every data file, --remote lets the game accept `--remote` \
    (MCP control). See docs/learn/26-packaging.md.";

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
        Some("package") => {
            let opts = lightgo_cli::parse_package(&args[1..])?;
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let report = lg_package::package(
                &opts,
                &mut |e| match e {
                    lg_package::Event::Step(s) => eprintln!("==> {s}"),
                    lg_package::Event::Log(s) => eprintln!("    {s}"),
                    lg_package::Event::Warning(s) => eprintln!("warning: {s}"),
                },
                &cancel,
            )?;
            println!("{}", report.summary());
            Ok(())
        }
        Some("--help" | "-h" | "help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command {other:?}\n{USAGE}"),
    }
}
