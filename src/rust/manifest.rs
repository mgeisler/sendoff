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
    /// `[package].version` is missing or not a string literal.
    #[error("missing or non-string [package].version")]
    InvalidVersion,
}

fn update_cargo_toml_content(raw: &str, new_version: &Version) -> Result<String, ManifestError> {
    let mut doc: DocumentMut = raw.parse().map_err(ManifestError::Parse)?;

    let Some(existing_value) = doc
        .get_mut("package")
        .and_then(Item::as_table_mut)
        .and_then(|pkg| pkg.get_mut("version"))
        .and_then(Item::as_value_mut)
        .filter(|val| val.is_str())
    else {
        return Err(ManifestError::InvalidVersion);
    };

    let decor = existing_value.decor().clone();
    let mut replacement = toml_edit::Value::from(new_version.to_string());
    *replacement.decor_mut() = decor;
    *existing_value = replacement;

    Ok(doc.to_string())
}

/// Update `[package].version` in `manifest_path` while preserving
/// existing TOML formatting and comments.
pub fn update_version(manifest_path: &Path, new_version: &Version) -> Result<(), RustError> {
    let raw = fs::read_to_string(manifest_path)?;
    let updated =
        update_cargo_toml_content(&raw, new_version).map_err(|source| RustError::Manifest {
            path: manifest_path.to_path_buf(),
            source,
        })?;
    fs::write(manifest_path, updated)?;
    Ok(())
}

/// Refresh `Cargo.lock` when it exists in `repo_root`.
pub fn refresh_lockfile(repo_root: &Path) -> Result<bool, RustError> {
    let lock_path = repo_root.join("Cargo.lock");
    if !lock_path.is_file() {
        return Ok(false);
    }

    let before = fs::read(&lock_path)?;
    // `cargo metadata` (without `--no-deps`) refreshes `Cargo.lock`
    // to match the bumped `[package].version` offline.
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
        let manifest = textwrap::dedent(&format!(
            r#"
            [package]
            name = "{name}"
            version = "{version}"
            edition = "2021"
            "#,
        ));
        fs::write(dir.join("Cargo.toml"), manifest).expect("write Cargo.toml");
        fs::write(dir.join("src/lib.rs"), "").expect("write src/lib.rs");
    }

    #[test]
    fn update_cargo_toml_preserves_comments_and_multiline_strings() -> Result<(), RustError> {
        let dir = TempDir::new()?;
        let manifest = dir.path().join("Cargo.toml");
        let original = textwrap::dedent(
            r#"
            [package]
            name = "demo"
            # Keep this comment right above version.
            version = "0.1.0" # inline comment
            description = """
            A multi-line description
            that must stay intact.
            """
            edition = "2021"
            "#,
        );
        fs::write(&manifest, original)?;

        update_version(&manifest, &Version::new(0, 2, 0))?;
        let updated = fs::read_to_string(&manifest)?;
        assert_eq!(
            updated,
            textwrap::dedent(
                r#"
                [package]
                name = "demo"
                # Keep this comment right above version.
                version = "0.2.0" # inline comment
                description = """
                A multi-line description
                that must stay intact.
                """
                edition = "2021"
                "#,
            ),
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

        update_version(&dir.path().join("Cargo.toml"), &Version::new(0, 2, 0))?;
        assert!(refresh_lockfile(dir.path())?);
        let lock_text = fs::read_to_string(dir.path().join("Cargo.lock"))?;
        assert!(lock_text.contains(r#"version = "0.2.0""#));
        assert!(!refresh_lockfile(dir.path())?);
        Ok(())
    }
}
