//! Calibration profiles: each one keeps its own recordings (`calibration.bin`) and the detector
//! trained from them (`tabnet.bin`), so one player can keep several guitars, or several attempts,
//! and switch between them.
//!
//! Layout inside the config folder: `profiles/<name>/{calibration.bin,tabnet.bin}` and a small
//! `active_profile` file with the chosen name. Files from before profiles existed (`tabnet.bin`,
//! `calibration.bin` in the config folder itself) move into a profile called "My guitar" the first
//! time anything asks.

use std::path::{Path, PathBuf};

pub const DEFAULT_NAME: &str = "My guitar";
const MODEL: &str = "tabnet.bin";
const RECORDINGS: &str = "calibration.bin";

fn dir_in(root: &Path) -> PathBuf {
    root.join("profiles")
}

/// A name that is safe as a folder name; None when nothing usable is left.
pub fn clean_name(raw: &str) -> Option<String> {
    let s: String = raw.trim().chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '(' | ')')).collect();
    let s = s.trim().trim_matches('.').trim().to_string();
    let s: String = s.chars().take(40).collect();
    (!s.is_empty()).then_some(s)
}

/// Move the files that predate profiles into the default profile.
fn migrate_in(root: &Path) {
    let (m, r) = (root.join(MODEL), root.join(RECORDINGS));
    if !m.exists() && !r.exists() {
        return;
    }
    let d = dir_in(root).join(DEFAULT_NAME);
    if std::fs::create_dir_all(&d).is_err() {
        return;
    }
    for (from, name) in [(m, MODEL), (r, RECORDINGS)] {
        if from.exists() {
            let _ = std::fs::rename(&from, d.join(name));
        }
    }
    let _ = std::fs::write(root.join("active_profile"), DEFAULT_NAME);
}

pub fn names_in(root: &Path) -> Vec<String> {
    migrate_in(root);
    let mut v: Vec<String> = std::fs::read_dir(dir_in(root))
        .map(|d| d.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    v.sort_by_key(|n| n.to_lowercase());
    v
}

pub fn active_in(root: &Path) -> String {
    migrate_in(root);
    let names = names_in(root);
    let chosen = std::fs::read_to_string(root.join("active_profile")).ok().map(|s| s.trim().to_string());
    match chosen {
        Some(n) if names.contains(&n) => n,
        _ => names.first().cloned().unwrap_or_else(|| DEFAULT_NAME.to_string()),
    }
}

pub fn set_active_in(root: &Path, name: &str) -> Result<(), String> {
    if !names_in(root).iter().any(|n| n == name) {
        return Err(format!("There is no instrument called “{name}”."));
    }
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    std::fs::write(root.join("active_profile"), name).map_err(|e| e.to_string())
}

pub fn create_in(root: &Path, raw: &str) -> Result<String, String> {
    let name = clean_name(raw).ok_or("Give the instrument a name (letters, numbers, spaces).")?;
    if names_in(root).iter().any(|n| n.to_lowercase() == name.to_lowercase()) {
        return Err(format!("An instrument called “{name}” already exists."));
    }
    std::fs::create_dir_all(dir_in(root).join(&name)).map_err(|e| e.to_string())?;
    Ok(name)
}

/// A new profile that starts as a copy of `from` (recordings and trained detector).
pub fn duplicate_in(root: &Path, from: &str, raw: &str) -> Result<String, String> {
    let name = create_in(root, raw)?;
    for f in [MODEL, RECORDINGS] {
        let src = dir_in(root).join(from).join(f);
        if src.exists() {
            std::fs::copy(&src, dir_in(root).join(&name).join(f)).map_err(|e| e.to_string())?;
        }
    }
    Ok(name)
}

/// Give a profile a new name; it stays the active one if it was.
pub fn rename_in(root: &Path, from: &str, raw: &str) -> Result<String, String> {
    let name = clean_name(raw).ok_or("Give the instrument a name (letters, numbers, spaces).")?;
    let was_active = active_in(root) == from;
    if name != from && names_in(root).iter().any(|n| n.to_lowercase() == name.to_lowercase()) {
        return Err(format!("An instrument called “{name}” already exists."));
    }
    if name != from {
        std::fs::rename(dir_in(root).join(from), dir_in(root).join(&name)).map_err(|e| e.to_string())?;
    }
    if was_active {
        let _ = std::fs::write(root.join("active_profile"), &name);
    }
    Ok(name)
}

/// Remove a profile; the last one cannot be removed. Returns the profile now active.
pub fn delete_in(root: &Path, name: &str) -> Result<String, String> {
    let names = names_in(root);
    if names.len() <= 1 {
        return Err("The only instrument cannot be deleted.".into());
    }
    if !names.iter().any(|n| n == name) {
        return Err(format!("There is no instrument called “{name}”."));
    }
    std::fs::remove_dir_all(dir_in(root).join(name)).map_err(|e| e.to_string())?;
    let now = active_in(root);
    let _ = std::fs::write(root.join("active_profile"), &now);
    Ok(now)
}

pub fn file_in(root: &Path, name: &str, model: bool) -> PathBuf {
    dir_in(root).join(name).join(if model { MODEL } else { RECORDINGS })
}

// ---- the real config folder ----

fn root() -> PathBuf {
    crate::paths::config_dir()
}

pub fn names() -> Vec<String> {
    names_in(&root())
}

pub fn active() -> String {
    active_in(&root())
}

pub fn set_active(name: &str) -> Result<(), String> {
    set_active_in(&root(), name)
}

pub fn create(name: &str) -> Result<String, String> {
    create_in(&root(), name)
}

pub fn rename(from: &str, name: &str) -> Result<String, String> {
    rename_in(&root(), from, name)
}

pub fn duplicate(from: &str, name: &str) -> Result<String, String> {
    duplicate_in(&root(), from, name)
}

pub fn delete(name: &str) -> Result<String, String> {
    delete_in(&root(), name)
}

/// Whether the profile has a detector trained on its recordings.
pub fn has_model(name: &str) -> bool {
    file_in(&root(), name, true).exists()
}

/// The active profile's files; the folder is made when something is written (see `ensure_dir`).
pub fn model_path() -> PathBuf {
    file_in(&root(), &active(), true)
}

pub fn recordings_path() -> PathBuf {
    file_in(&root(), &active(), false)
}

pub fn ensure_dir() {
    let _ = std::fs::create_dir_all(dir_in(&root()).join(active()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gfx-profiles-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn old_files_become_the_default_profile() {
        let r = temp("migrate");
        std::fs::write(r.join(MODEL), b"net").unwrap();
        std::fs::write(r.join(RECORDINGS), b"rec").unwrap();
        assert_eq!(names_in(&r), vec![DEFAULT_NAME.to_string()]);
        assert_eq!(active_in(&r), DEFAULT_NAME);
        assert_eq!(std::fs::read(file_in(&r, DEFAULT_NAME, true)).unwrap(), b"net");
        assert!(!r.join(MODEL).exists());
    }

    #[test]
    fn profiles_are_created_switched_copied_and_deleted() {
        let r = temp("crud");
        let a = create_in(&r, "  Strat / 2020 ").unwrap();
        assert_eq!(a, "Strat  2020");
        assert!(create_in(&r, "strat  2020").is_err(), "names are unique, ignoring case");
        assert!(create_in(&r, "///").is_err());
        let b = create_in(&r, "Bass").unwrap();
        set_active_in(&r, &b).unwrap();
        assert_eq!(active_in(&r), "Bass");
        std::fs::write(file_in(&r, &a, false), b"rec").unwrap();
        let c = duplicate_in(&r, &a, "Strat copy").unwrap();
        assert_eq!(std::fs::read(file_in(&r, &c, false)).unwrap(), b"rec");
        assert_eq!(delete_in(&r, "Bass").unwrap(), "Strat  2020", "falls back to another profile");
        assert!(set_active_in(&r, "Bass").is_err());
        delete_in(&r, &c).unwrap();
        assert_eq!(rename_in(&r, &a, "Telecaster").unwrap(), "Telecaster");
        assert_eq!(active_in(&r), "Telecaster", "the active profile keeps being active when renamed");
        assert_eq!(std::fs::read(file_in(&r, "Telecaster", false)).unwrap(), b"rec");
        assert!(delete_in(&r, "Telecaster").is_err(), "the last profile stays");
    }
}
