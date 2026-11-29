//! `Cargo.toml` and `Cargo.lock` version updates.

use std::fs;
use std::path::Path;
use std::process::Command;

use semver::Version;
use thiserror::Error;
use toml_edit::{DocumentMut, Item};

use crate::rust::{RustError, command_failed};

/// Error returned when parsing or editing a `Cargo.toml` manifest.
#[derive(Debug, Error)]
pub enum ManifestError {
    /// Failed to parse TOML syntax.
    #[error(transparent)]
    Parse(toml_edit::TomlError),
    /// Manifest has no `[package]` table.
    #[error("missing [package] table")]
    MissingPackageTable,
    /// `[package]` has no `version` entry.
    #[error("missing [package].version")]
    MissingVersion,
    /// `[package].version` is not a string literal (for example,
    /// workspace-inherited `version.workspace = true`).
    #[error("[package].version is not a string literal")]
    NonStringVersion,
}

fn update_cargo_toml_content(raw: &str, new_version: &Version) -> Result<String, ManifestError> {
    let mut doc: DocumentMut = raw.parse().map_err(ManifestError::Parse)?;

    let Some(package) = doc.get_mut("package").and_then(Item::as_table_mut) else {
        return Err(ManifestError::MissingPackageTable);
    };
    let Some(version_item) = package.get_mut("version") else {
        return Err(ManifestError::MissingVersion);
    };
    let Some(existing_value) = version_item.as_value_mut() else {
        return Err(ManifestError::NonStringVersion);
    };
    if !existing_value.is_str() {
        return Err(ManifestError::NonStringVersion);
    }

    let decor = existing_value.decor().clone();
    let mut replacement = toml_edit::Value::from(new_version.to_string());
    *replacement.decor_mut() = decor;
    *existing_value = replacement;

    Ok(doc.to_string())
}

/// Update `[package].version` in `manifest_path` while preserving
/// existing TOML formatting and comments.
pub fn update_cargo_toml(manifest_path: &Path, new_version: &Version) -> Result<(), RustError> {
    let raw = fs::read_to_string(manifest_path)?;
    let updated =
        update_cargo_toml_content(&raw, new_version).map_err(|source| RustError::Manifest {
            path: manifest_path.to_path_buf(),
            source,
        })?;
    fs::write(manifest_path, updated)?;
    Ok(())
}

/// Refresh `Cargo.lock` when `lockfile_tracked` is `true` and
/// `Cargo.lock` exists in `repo_root`.
pub fn refresh_cargo_lock(repo_root: &Path, lockfile_tracked: bool) -> Result<bool, RustError> {
    if !lockfile_tracked {
        return Ok(false);
    }
    let lock_path = repo_root.join("Cargo.lock");
    if !lock_path.is_file() {
        return Ok(false);
    }

    let before = fs::read(&lock_path)?;
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--offline"])
        .current_dir(repo_root)
        .output()?;

    if !output.status.success() {
        return Err(command_failed("cargo metadata --offline", &output));
    }

    let after = fs::read(&lock_path)?;
    Ok(before != after)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;

    fn create_crate(dir: &Path, name: &str, version: &str) {
        fs::create_dir_all(dir.join("src")).expect("create src dir");
        let manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n");
        fs::write(dir.join("Cargo.toml"), manifest).expect("write Cargo.toml");
        fs::write(dir.join("src/lib.rs"), "").expect("write src/lib.rs");
    }

    #[test]
    fn update_cargo_toml_preserves_comments_and_multiline_strings() -> Result<(), RustError> {
        let dir = TempDir::new()?;
        let manifest = dir.path().join("Cargo.toml");
        let original = "\
[package]
name = \"demo\"
# Keep this comment right above version.
version = \"0.1.0\" # inline comment
description = \"\"\"
A multi-line description
that must stay intact.
\"\"\"
edition = \"2021\"
";
        fs::write(&manifest, original)?;

        update_cargo_toml(&manifest, &Version::new(0, 2, 0))?;
        let updated = fs::read_to_string(&manifest)?;
        assert_eq!(
            updated,
            "\
[package]
name = \"demo\"
# Keep this comment right above version.
version = \"0.2.0\" # inline comment
description = \"\"\"
A multi-line description
that must stay intact.
\"\"\"
edition = \"2021\"
"
        );
        Ok(())
    }

    #[test]
    fn refresh_cargo_lock_updates_tracked_lockfile() -> Result<(), RustError> {
        let dir = TempDir::new()?;
        create_crate(dir.path(), "lock-demo", "0.1.0");

        // Generate an initial Cargo.lock offline.
        let status = Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(dir.path())
            .status()?;
        assert!(status.success());

        update_cargo_toml(&dir.path().join("Cargo.toml"), &Version::new(0, 2, 0))?;
        assert!(!refresh_cargo_lock(dir.path(), false)?);
        assert!(refresh_cargo_lock(dir.path(), true)?);
        let lock_text = fs::read_to_string(dir.path().join("Cargo.lock"))?;
        assert!(lock_text.contains("version = \"0.2.0\""));
        assert!(!refresh_cargo_lock(dir.path(), true)?);
        Ok(())
    }
}
