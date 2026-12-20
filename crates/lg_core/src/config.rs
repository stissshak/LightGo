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
//! A **packaged game** (`crate::package`) keeps its files in a subfolder named after its
//! id (`~/.config/lightgo/my_game/client_settings.json`): two games made with LightGo on
//! one machine must not share (and overwrite) each other's settings. Developer builds keep
//! the shared folder above.
//!
//! [`user_data_dir`] is the matching folder for files that are not settings: a packaged
//! game's log file and crash reports (`crate::ship`).
//!
//! | OS      | data folder                                                |
//! |---------|------------------------------------------------------------|
//! | Windows | `%LOCALAPPDATA%\LightGo\<id>\`                          |
//! | Linux   | `$XDG_DATA_HOME/lightgo/<id>/` (default `~/.local/share/lightgo/<id>/`) |
//! | macOS   | `~/Library/Application Support/LightGo/<id>/`              |
//!
//! Why environment variables and not a crate like `dirs`: those three rules are all it
//! would do for us, and every dependency is code to audit and compile.

use std::path::PathBuf;

/// The path of settings file `file_name`: the `override_env` variable if set (and not
/// empty), else `file_name` in the user's config folder (table above). `None` if there
/// is no config folder (no `HOME` / `APPDATA`).
#[must_use]
pub fn user_config_file(file_name: &str, override_env: &str) -> Option<PathBuf> {
    if let Some(p) = var(override_env) {
        return Some(p);
    }
    let dir = config_base()?;
    let dir = match crate::package::current() {
        Some(pkg) => dir.join(&pkg.manifest.id),
        None => dir,
    };
    Some(dir.join(file_name))
}

/// The folder for a game's non-settings files (logs, crash reports): see the module
/// docs' second table. `id` is the game's id (`PackageManifest::id`). `None` without a
/// home folder.
#[must_use]
pub fn user_data_dir(id: &str) -> Option<PathBuf> {
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
            .or_else(|| var("APPDATA"))
            .map(|d| d.join("LightGo"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support/LightGo"))
    } else {
        var("XDG_DATA_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".local/share")))
            .map(|d| d.join("lightgo"))
    };
    base.map(|b| b.join(crate::package::safe_id(id)))
}

fn var(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The shared settings folder (first table of the module docs).
fn config_base() -> Option<PathBuf> {
    if cfg!(windows) {
        var("APPDATA").map(|d| d.join("LightGo"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support/LightGo"))
    } else {
        var("XDG_CONFIG_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("lightgo"))
    }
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
        if let Some(d) = user_data_dir("My Game") {
            assert!(d.ends_with("my_game"), "{}", d.display());
        }
    }
}
