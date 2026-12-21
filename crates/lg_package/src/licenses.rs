//! `THIRD_PARTY_LICENSES.txt`: the license notices of every crate compiled into the
//! shipped executables.
//!
//! Most Rust crates are MIT and/or Apache-2.0 licensed. Both licenses allow shipping
//! them in a closed game, on one condition: the copyright and license text travel with
//! the binary. So the package carries one file with all of them.
//!
//! Which crates? Exactly those in the build: `cargo tree -e normal` with the same package
//! and feature selection as the build ([`crate::project::BuildSpec::select_args`]), so
//! the editor's GUI crates are not listed for a game built without the editor, and
//! build-time-only crates (build scripts, proc macros' own dependencies are kept: they
//! do not end up in the binary but their output does, and listing them is harmless).
//! `cargo metadata` then tells where each crate's source is; we copy the files named
//! `LICENSE*`, `COPYING*`, `NOTICE*` from there, each distinct text once, with the list
//! of crates that use it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::build::TargetOs;
use crate::project::{BuildSpec, cargo};

/// One crate in the build.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CrateInfo {
    pub name: String,
    pub version: String,
    /// SPDX expression (`MIT OR Apache-2.0`), empty if the crate only has a license file.
    pub license: String,
    pub repository: String,
    /// A local path dependency (the engine's own crates, the game).
    pub is_path: bool,
}

/// The crates `cargo tree` lists for `spec` (normal dependencies only).
///
/// # Errors
/// If `cargo tree` fails.
pub fn crates_in_build(dir: &Path, spec: &BuildSpec, os: TargetOs) -> Result<Vec<CrateInfo>> {
    let mut args: Vec<String> = [
        "tree",
        "--offline",
        "-e",
        "normal",
        "--prefix",
        "none",
        "-f",
        "{p}\t{l}\t{r}",
    ]
    .map(str::to_owned)
    .into();
    args.extend(spec.select_args());
    if let Some(t) = os.cross_triple() {
        args.extend(["--target".to_owned(), t.to_owned()]);
    }
    let out = Command::new(cargo())
        .args(&args)
        .current_dir(dir)
        .output()
        .context("cannot run cargo tree")?;
    if !out.status.success() {
        bail!(
            "cargo tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(parse_tree(&String::from_utf8_lossy(&out.stdout)))
}

/// Parse `cargo tree -f "{p}\t{l}\t{r}" --prefix none` output (deduplicated, sorted).
#[must_use]
pub fn parse_tree(text: &str) -> Vec<CrateInfo> {
    let mut set = BTreeSet::new();
    for line in text.lines() {
        let mut cols = line.split('\t');
        let p = cols.next().unwrap_or_default().trim_end_matches(" (*)");
        let mut words = p.split_whitespace();
        let (Some(name), Some(version)) = (words.next(), words.next()) else {
            continue;
        };
        set.insert(CrateInfo {
            name: name.to_owned(),
            version: version.trim_start_matches('v').to_owned(),
            is_path: p.contains(" (/") || p.contains(":\\") || p.contains(" (."),
            license: cols.next().unwrap_or_default().trim().to_owned(),
            repository: cols
                .next()
                .unwrap_or_default()
                .trim()
                .trim_end_matches(" (*)")
                .to_owned(),
        });
    }
    set.into_iter().collect()
}

/// The license files in a crate's source folder.
fn license_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_uppercase())
                .unwrap_or_default();
            p.is_file()
                && (n.starts_with("LICENSE")
                    || n.starts_with("LICENCE")
                    || n.starts_with("COPYING")
                    || n.starts_with("NOTICE")
                    || n.starts_with("UNLICENSE"))
        })
        .collect();
    out.sort();
    out
}

/// Each crate's source folder, from `cargo metadata`.
fn source_dirs(meta: &Value) -> BTreeMap<(String, String), PathBuf> {
    meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let dir = Path::new(p["manifest_path"].as_str()?).parent()?.to_owned();
            Some((
                (
                    p["name"].as_str()?.to_owned(),
                    p["version"].as_str()?.to_owned(),
                ),
                dir,
            ))
        })
        .collect()
}

/// The notices file for `crates` (see the module docs). `game_package` (the game's own
/// crate) is left out; `engine_root` lets us add the engine's bundled data notices.
#[must_use]
pub fn format_notices(
    game: &str,
    game_package: &str,
    crates: &[CrateInfo],
    meta: &Value,
    engine_root: Option<&Path>,
) -> String {
    let dirs = source_dirs(meta);
    let (engine, others): (Vec<&CrateInfo>, Vec<&CrateInfo>) = crates
        .iter()
        .filter(|c| c.name != game_package)
        .partition(|c| c.is_path);
    let mut s = String::new();
    let _ = writeln!(s, "Third-party software in {game}");
    let _ = writeln!(s, "{}", "=".repeat(26 + game.len()));
    let _ = writeln!(
        s,
        "\n{game} is made with the LightGo engine and {} open source Rust crates. Their \
         licenses ask that these notices ship with the game.\n",
        others.len()
    );
    let _ = writeln!(s, "LightGo engine crates");
    let _ = writeln!(s, "---------------------");
    for c in &engine {
        let _ = writeln!(s, "{} {}  ({})", c.name, c.version, or_unknown(&c.license));
    }
    let _ = writeln!(s, "\nCrates");
    let _ = writeln!(s, "------");
    for c in &others {
        let _ = writeln!(
            s,
            "{} {}  ({})  {}",
            c.name,
            c.version,
            or_unknown(&c.license),
            c.repository
        );
    }
    // Distinct license texts, each with the crates that carry it.
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in crates.iter().filter(|c| c.name != game_package) {
        let Some(dir) = dirs.get(&(c.name.clone(), c.version.clone())) else {
            continue;
        };
        for f in license_files(dir) {
            if let Ok(t) = std::fs::read_to_string(&f) {
                texts
                    .entry(t.trim().to_owned())
                    .or_default()
                    .push(format!("{} {}", c.name, c.version));
            }
        }
    }
    let _ = writeln!(s, "\nLicense texts");
    let _ = writeln!(s, "-------------");
    for (text, users) in &texts {
        let _ = writeln!(s, "\n----- used by: {} -----\n", users.join(", "));
        let _ = writeln!(s, "{text}");
    }
    // Data compiled into the renderer.
    if let Some(root) = engine_root
        && engine.iter().any(|c| c.name == "lg_render")
        && let Ok(t) = std::fs::read_to_string(root.join("crates/lg_render/data/smaa/README.md"))
    {
        let _ = writeln!(s, "\n----- SMAA lookup textures (in lg_render) -----\n");
        let _ = writeln!(s, "{}", t.trim());
    }
    s
}

fn or_unknown(s: &str) -> &str {
    if s.is_empty() { "see license file" } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_tree_lines_parse() {
        let text = "my_game v0.1.0 (/p/my_game)\tMIT\t\n\
                    lightgo v0.1.0 (/e/crates/lightgo)\tMIT OR Apache-2.0\t\n\
                    anyhow v1.0.105\tMIT OR Apache-2.0\thttps://github.com/dtolnay/anyhow\n\
                    anyhow v1.0.105 (*)\tMIT OR Apache-2.0\thttps://github.com/dtolnay/anyhow\n";
        let crates = parse_tree(text);
        assert_eq!(crates.len(), 3, "{crates:?}");
        let anyhow = crates.iter().find(|c| c.name == "anyhow").unwrap();
        assert_eq!(anyhow.version, "1.0.105");
        assert!(!anyhow.is_path);
        assert!(crates.iter().find(|c| c.name == "lightgo").unwrap().is_path);
        let notices = format_notices("My Game", "my_game", &crates, &Value::Null, None);
        assert!(notices.contains("lightgo 0.1.0  (MIT OR Apache-2.0)"));
        assert!(
            notices
                .contains("anyhow 1.0.105  (MIT OR Apache-2.0)  https://github.com/dtolnay/anyhow")
        );
        assert!(
            !notices.contains("my_game 0.1.0"),
            "the game itself is not third party"
        );
    }
}
