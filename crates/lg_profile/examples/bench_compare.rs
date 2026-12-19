//! Compare two benchmark reports side by side.
//!
//! ```sh
//! cargo run -p lg_profile --example bench_compare -- target/bench/before.json target/bench/after.json
//! cargo run -p lg_profile --example bench_compare -- a.json b.json --threshold 5
//! ```
//!
//! Prints every frame statistic and GPU pass of both reports with the change in percent,
//! flagging changes beyond the threshold (default 3%: run-to-run noise is usually 1-3%,
//! so smaller differences are not worth believing without repeated runs).

use std::process::ExitCode;

use lg_profile::bench::{BenchReport, compare};

fn main() -> ExitCode {
    let mut paths = Vec::new();
    let mut threshold = 3.0;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--threshold" {
            match args.next().and_then(|v| v.parse::<f64>().ok()) {
                Some(t) => threshold = t,
                None => {
                    eprintln!("--threshold needs a number (percent)");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            paths.push(arg);
        }
    }
    let [a, b] = paths.as_slice() else {
        eprintln!("usage: bench_compare <a.json> <b.json> [--threshold <percent>]");
        return ExitCode::FAILURE;
    };
    let load = |p: &str| -> Result<BenchReport, String> {
        let text = std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?;
        BenchReport::from_json(&text).map_err(|e| format!("{p}: {e}"))
    };
    match (load(a), load(b)) {
        (Ok(a), Ok(b)) => {
            print!("{}", compare(&a, &b, threshold));
            ExitCode::SUCCESS
        }
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
