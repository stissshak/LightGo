//! The game client's settings file: where it is, how it is read, how one part is saved.
//!
//! What the sections *mean* is not known here: the client owns `graphics`, `audio`, `input`
//! and `hud` (`lg_client::settings`), `lg_engine::Bindings` owns `bindings`. This module
//! sits in `lg_core` because the editor reads the same file (its Play mode uses the
//! player's volumes and key bindings) and cannot depend on the client.
//!
//! One JSON object, one entry ("section") per topic:
//!
//! ```json
//! { "audio": { "master": 0.8 }, "bindings": { "reload": ["KeyF"] } }
//! ```

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The settings file's name inside the config folder.
pub const FILE_NAME: &str = "client_settings.json";
/// Environment variable overriding the settings file path.
pub const PATH_ENV: &str = "LIGHTGO_CLIENT_SETTINGS";
/// The packaged game's default settings file (`<package>/settings.json`).
pub const PACKAGE_DEFAULTS_FILE: &str = "settings.json";

/// Where the player's settings file lives ([`crate::config`]), `None` without a config
/// folder.
#[must_use]
pub fn settings_path() -> Option<PathBuf> {
    crate::config::user_config_file(FILE_NAME, PATH_ENV)
}

/// The settings to read: the player's file merged over the package's defaults. `None` if
/// neither exists.
#[must_use]
pub fn settings_text() -> Option<String> {
    let user = settings_path().and_then(|p| std::fs::read_to_string(p).ok());
    let defaults = crate::package::root()
        .and_then(|r| std::fs::read_to_string(r.join(PACKAGE_DEFAULTS_FILE)).ok());
    merge_settings(defaults.as_deref(), user.as_deref())
}

/// `user`'s top-level sections over `defaults`' (both settings-file JSON texts; a broken
/// one counts as missing).
#[must_use]
pub fn merge_settings(defaults: Option<&str>, user: Option<&str>) -> Option<String> {
    let parse = |t: Option<&str>| {
        t.and_then(|t| serde_json::from_str::<Value>(t).ok())
            .filter(Value::is_object)
    };
    match (parse(defaults), parse(user)) {
        (None, None) => user.or(defaults).map(str::to_owned),
        (Some(d), None) => Some(d.to_string()),
        (None, Some(u)) => Some(u.to_string()),
        (Some(mut d), Some(u)) => {
            if let (Some(d), Some(u)) = (d.as_object_mut(), u.as_object()) {
                for (k, v) in u {
                    d.insert(k.clone(), v.clone());
                }
            }
            Some(d.to_string())
        }
    }
}

/// Replace one top-level `section` of the settings file at `path` with `value`, keeping
/// every other section (they are saved at different moments, and a section a newer version
/// added must survive an older client, too). Creates the folder.
///
/// A file that is not a JSON object cannot be merged with: it is copied to
/// `<name>.broken` (so a typo in a hand-edited file does not cost the player everything)
/// and a new one is started.
///
/// # Errors
/// If the folder cannot be created, or the file cannot be read or written.
pub fn save_section(path: &Path, section: &str, value: Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Follow a symlink (dotfile managers use them): the rename below would replace the
    // link itself with a normal file.
    let path = &path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let mut file = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) if v.is_object() => v,
            _ => {
                if !bytes.is_empty() {
                    let copy = with_suffix(path, ".broken");
                    log::warn!(
                        "{} is not a JSON object: starting a new one, the old text is in {}",
                        path.display(),
                        copy.display()
                    );
                    // Best effort: a settings file must never stop the game.
                    let _ = std::fs::write(copy, &bytes);
                }
                json!({})
            }
        },
        Err(e) if e.kind() == ErrorKind::NotFound => json!({}),
        // It exists but cannot be read: writing now would throw the other sections away.
        Err(e) => return Err(e),
    };
    file[section] = value;
    write_whole(path, &serde_json::to_string_pretty(&file)?)
}

/// Write `text` to `path` so that a reader (or a crash, or a power cut in the middle) sees
/// either the whole old file or the whole new one, never half: write a temporary file next
/// to it, then rename it over the old one. The rename is a single step for the file system;
/// writing into the old file is not, because that empties it first.
fn write_whole(path: &Path, text: &str) -> Result<()> {
    if std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) {
        // A rename would replace even a file the player made read-only on purpose.
        return Err(Error::new(ErrorKind::PermissionDenied, "read-only file"));
    }
    // The process id keeps two running clients from sharing one temporary file.
    let temp = with_suffix(path, &format!(".{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&temp, text) {
        let _ = std::fs::remove_file(&temp);
        // We may write this file but not create new ones in its folder: write it directly.
        // Not for other errors: on a full disk that would empty the old file.
        if e.kind() == ErrorKind::PermissionDenied {
            return std::fs::write(path, text);
        }
        return Err(e);
    }
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// `path` with `suffix` added to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder for one test.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lg_settings_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_section_is_replaced_and_the_others_stay() {
        let dir = temp_dir("sections");
        let path = dir.join("sub").join(FILE_NAME);
        save_section(&path, "audio", json!({"master": 0.5})).unwrap();
        save_section(&path, "bindings", json!({"jump": ["KeyJ"]})).unwrap();
        save_section(&path, "audio", json!({"master": 0.25})).unwrap();
        assert_eq!(
            read(&path),
            json!({"audio": {"master": 0.25}, "bindings": {"jump": ["KeyJ"]}})
        );
        // No temporary file is left behind.
        assert_eq!(files_in(path.parent().unwrap()), [FILE_NAME]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_file_is_set_aside() {
        for broken in ["{\"audio\": {\"mas", "[1, 2]", "\u{0}\u{1}"] {
            let dir = temp_dir("broken");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(FILE_NAME);
            std::fs::write(&path, broken).unwrap();
            save_section(&path, "hud", json!(1)).unwrap();
            assert_eq!(read(&path), json!({"hud": 1}));
            let copy = std::fs::read_to_string(dir.join(format!("{FILE_NAME}.broken"))).unwrap();
            assert_eq!(copy, broken);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_read_only_file_is_left_alone() {
        let dir = temp_dir("read_only");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, "{}").unwrap();
        let mut p = std::fs::metadata(&path).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&path, p.clone()).unwrap();
        assert!(save_section(&path, "hud", json!(1)).is_err());
        assert_eq!(read(&path), json!({}));
        // Windows cannot delete a read-only file.
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        std::fs::set_permissions(&path, p).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_stays_a_symlink() {
        let dir = temp_dir("symlink");
        std::fs::create_dir_all(&dir).unwrap();
        let (real, link) = (dir.join("real.json"), dir.join(FILE_NAME));
        std::fs::write(&real, "{\"audio\": 1}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        save_section(&link, "hud", json!(2)).unwrap();
        assert!(link.is_symlink());
        assert_eq!(read(&real), json!({"audio": 1, "hud": 2}));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn merging_replaces_whole_sections() {
        let defaults = r#"{"audio": {"master": 1}, "bindings": {"jump": ["KeyJ"]}}"#;
        let user = r#"{"bindings": {"reload": ["KeyF"]}}"#;
        let merged: Value =
            serde_json::from_str(&merge_settings(Some(defaults), Some(user)).unwrap()).unwrap();
        assert_eq!(
            merged,
            json!({"audio": {"master": 1}, "bindings": {"reload": ["KeyF"]}})
        );
        assert_eq!(merge_settings(None, None), None);
    }
}
