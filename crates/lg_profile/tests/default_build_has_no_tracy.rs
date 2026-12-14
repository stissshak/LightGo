//! Profiling is opt-in: a default build of the apps must not contain the Tracy client
//! (C++ code, a network listener, a background thread). Checked on the real dependency
//! graph with `cargo tree` for every binary, so a dependency that turns `profile` on by
//! accident (a `features = ["profile"]` in a library's manifest) is caught.

use std::process::Command;

fn tree(package: &str, features: &[&str]) -> String {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut args = vec![
        "tree",
        "--offline",
        "-p",
        package,
        "-e",
        "normal",
        "--prefix",
        "none",
        "-f",
        "{p}",
    ];
    args.extend_from_slice(features);
    let out = Command::new(cargo)
        .args(&args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree -p {package} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn has_tracy(tree: &str) -> bool {
    tree.lines().any(|l| l.starts_with("tracy-client"))
}

#[test]
fn default_builds_have_no_tracy() {
    for package in ["client", "server", "editor", "lg_profile"] {
        let t = tree(package, &[]);
        assert!(
            t.contains("lg_profile"),
            "sanity: {package} uses lg_profile:\n{t}"
        );
        assert!(
            !has_tracy(&t),
            "{package} depends on tracy-client by default:\n{t}"
        );
    }
}

#[test]
fn profile_feature_brings_tracy() {
    // Only resolves the graph (no build), so it is cheap; `--offline` works once the
    // lock file and the crate sources are there (CI fetches them in its build step).
    let t = tree("lg_profile", &["--features", "profile"]);
    assert!(
        has_tracy(&t),
        "the profile feature must enable tracy-client:\n{t}"
    );
}
