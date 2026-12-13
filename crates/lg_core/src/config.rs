//! Where per-user settings files live (the editor's snap steps, the client's graphics
//! options): a small JSON file in the user's config folder, not in the project, because
//! they are personal choices like a key binding, not part of a level.
//!
//! | OS      | folder                                                 |
//! |---------|--------------------------------------------------------|
//! | Windows | `%APPDATA%\LightGo\`                                   |
//! | Linux   | `$XDG_CONFIG_HOME/lightgo/` (default `~/.config/lightgo/`) |
//! | macOS   | `~/Library/Application Support/LightGo/`               |
//!
//! Each file also has an environment variable that overrides its full path (tests,
//! automation, several profiles side by side).
//!
//! Why environment variables and not a crate like `dirs`: those three rules are all it
//! would do for us, and every dependency is code to audit and compile.

use std::path::PathBuf;

/// The path of settings file `file_name`: the `override_env` variable if set (and not
/// empty), else `file_name` in the user's config folder (table above). `None` if there
/// is no config folder (no `HOME` / `APPDATA`).
#[must_use]
pub fn user_config_file(file_name: &str, override_env: &str) -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = var(override_env) {
        return Some(p);
    }
    let dir = if cfg!(windows) {
        var("APPDATA").map(|d| d.join("LightGo"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support/LightGo"))
    } else {
        var("XDG_CONFIG_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("lightgo"))
    };
    dir.map(|d| d.join(file_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_is_kept_and_an_unset_override_is_ignored() {
        // The override variable of this test is never set: the default folder is used,
        // which exists on every CI and dev machine (HOME or APPDATA).
        if let Some(p) = user_config_file("x_settings.json", "LIGHTGO_TEST_UNSET_VARIABLE") {
            assert!(p.ends_with("x_settings.json"), "{}", p.display());
        }
    }
}
