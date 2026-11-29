//! Rust and Cargo project discovery and release operations.

pub mod manifest;
pub mod publish;
pub mod readme;
pub mod registry;
pub mod semver_checks;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};

use semver::Version;
use serde::Deserialize;
use thiserror::Error;

/// Error returned by Rust and Cargo operations.
#[derive(Debug, Error)]
pub enum RustError {
    /// An external `cargo` command exited with a non-zero status.
    #[error("`{command}` failed ({status}): {detail}")]
    CommandFailed {
        /// Command invoked.
        command: &'static str,
        /// Exit status returned by the process.
        status: ExitStatus,
        /// Trimmed stderr, or stdout if stderr is empty.
        detail: String,
    },
    /// Parsing `cargo metadata` JSON failed.
    #[error("failed to parse cargo metadata JSON: {0}")]
    MetadataJson(#[source] serde_json::Error),
    /// Package version in `cargo metadata` is not valid SemVer.
    #[error("invalid version {version:?} for package {package:?}: {source}")]
    InvalidVersion {
        /// Crate name.
        package: String,
        /// Raw version string from Cargo metadata.
        version: String,
        /// Underlying SemVer parse error.
        #[source]
        source: semver::Error,
    },
    /// Workspace has no publishable crates.
    #[error("no publishable crate found in Cargo workspace")]
    NoPublishableCrate,
    /// Workspace has multiple publishable crates and `--package` was
    /// not specified.
    #[error(
        "multiple publishable crates found ({}); pass --package to select one",
        .0.join(", ")
    )]
    AmbiguousWorkspace(Vec<String>),
    /// Explicitly requested `--package` was not found in workspace.
    #[error("package {0:?} not found in Cargo workspace")]
    PackageNotFound(String),
    /// Parsing or updating `Cargo.toml` failed.
    #[error("failed to update {}: {source}", .path.display())]
    Manifest {
        /// Path to the manifest file.
        path: PathBuf,
        /// Underlying manifest error.
        #[source]
        source: crate::rust::manifest::ManifestError,
    },
    /// Package registry returned an unexpected HTTP status.
    #[error("GET {url} returned HTTP {status}")]
    RegistryStatus {
        /// Request URL.
        url: String,
        /// HTTP status code returned by the registry.
        status: u16,
    },
    /// HTTP request to the package registry failed.
    #[error("HTTP request to {url} failed: {source}")]
    RegistryHttp {
        /// Request URL.
        url: String,
        /// Underlying HTTP client error.
        #[source]
        source: Box<ureq::Error>,
    },
    /// Parsing a sparse index entry failed.
    #[error("invalid sparse index JSON from {url}: {source}")]
    SparseIndexJson {
        /// Request URL.
        url: String,
        /// Underlying JSON parse error.
        #[source]
        source: serde_json::Error,
    },
    /// Filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub(crate) fn command_failed(command: &'static str, output: &Output) -> RustError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    RustError::CommandFailed {
        command,
        status: output.status,
        detail: String::from(detail),
    }
}

/// Discovered Cargo crate metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInfo {
    /// Crate name.
    pub name: String,
    /// Current crate version.
    pub version: Version,
    /// Path to the crate's `Cargo.toml`.
    pub manifest_path: PathBuf,
}

/// Discovered Rust/Cargo project handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustProject {
    repo_root: PathBuf,
    package: PackageInfo,
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_members: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
    version: String,
    manifest_path: PathBuf,
    publish: Option<Vec<String>>,
}

impl RustProject {
    /// Discover the target crate in `repo_root` via `cargo metadata`.
    pub fn discover(repo_root: &Path, package: Option<&str>) -> Result<Self, RustError> {
        let output = Command::new("cargo")
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(repo_root)
            .output()?;

        if !output.status.success() {
            return Err(command_failed("cargo metadata", &output));
        }

        let metadata: CargoMetadata =
            serde_json::from_slice(&output.stdout).map_err(RustError::MetadataJson)?;

        let mut workspace_packages = Vec::new();
        for pkg in &metadata.packages {
            if metadata.workspace_members.contains(&pkg.id) {
                workspace_packages.push(pkg);
            }
        }

        let selected = select_package(&workspace_packages, package)?;
        let version =
            Version::parse(&selected.version).map_err(|source| RustError::InvalidVersion {
                package: selected.name.clone(),
                version: selected.version.clone(),
                source,
            })?;

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            package: PackageInfo {
                name: selected.name.clone(),
                version,
                manifest_path: selected.manifest_path.clone(),
            },
        })
    }

    /// Return the repository root path.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Return the discovered crate metadata.
    pub fn package(&self) -> &PackageInfo {
        &self.package
    }

    /// Update `Cargo.toml`, optionally refresh a tracked `Cargo.lock`,
    /// and optionally update `README.md` version snippets.
    ///
    /// Returns the paths modified on disk relative to `repo_root`.
    pub fn bump_version(
        &self,
        new_version: &Version,
        lockfile_tracked: bool,
        update_readme_flag: bool,
    ) -> Result<Vec<PathBuf>, RustError> {
        let mut modified = Vec::new();

        crate::rust::manifest::update_cargo_toml(&self.package.manifest_path, new_version)?;
        let rel = self
            .package
            .manifest_path
            .strip_prefix(&self.repo_root)
            .unwrap_or(&self.package.manifest_path)
            .to_path_buf();
        modified.push(rel);

        if crate::rust::manifest::refresh_cargo_lock(&self.repo_root, lockfile_tracked)? {
            modified.push(PathBuf::from("Cargo.lock"));
        }

        if update_readme_flag
            && crate::rust::readme::update_readme(&self.repo_root, &self.package.name, new_version)?
        {
            modified.push(PathBuf::from("README.md"));
        }

        Ok(modified)
    }
}

fn select_package<'a>(
    workspace_packages: &[&'a CargoPackage],
    requested: Option<&str>,
) -> Result<&'a CargoPackage, RustError> {
    if let Some(name) = requested {
        for pkg in workspace_packages {
            if pkg.name == name {
                return Ok(*pkg);
            }
        }
        return Err(RustError::PackageNotFound(String::from(name)));
    }

    let mut publishable = Vec::new();
    for pkg in workspace_packages {
        let is_publishable = match &pkg.publish {
            None => true,
            Some(registries) => !registries.is_empty(),
        };
        if is_publishable {
            publishable.push(*pkg);
        }
    }

    match publishable.as_slice() {
        [] => Err(RustError::NoPublishableCrate),
        [single] => Ok(*single),
        many => {
            let mut names = Vec::with_capacity(many.len());
            for pkg in many {
                names.push(pkg.name.clone());
            }
            Err(RustError::AmbiguousWorkspace(names))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn create_crate(dir: &Path, name: &str, version: &str, publish: Option<bool>) {
        assert!(fs::create_dir_all(dir.join("src")).is_ok());
        let publish_line = match publish {
            Some(false) => "publish = false\n",
            _ => "",
        };
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n{publish_line}"
        );
        assert!(fs::write(dir.join("Cargo.toml"), manifest).is_ok());
        assert!(fs::write(dir.join("src/lib.rs"), "").is_ok());
    }

    #[test]
    fn discovers_single_crate_and_workspace_variants() -> Result<(), RustError> {
        let ws = TempDir::new()?;
        let root_toml = "\
[workspace]
members = [\"crates/pub-a\", \"crates/private-b\"]
resolver = \"2\"
";
        fs::write(ws.path().join("Cargo.toml"), root_toml)?;
        create_crate(&ws.path().join("crates/pub-a"), "pub-a", "1.2.3", None);
        create_crate(
            &ws.path().join("crates/private-b"),
            "private-b",
            "0.1.0",
            Some(false),
        );

        let discovered = RustProject::discover(ws.path(), None)?;
        assert_eq!(discovered.package().name, "pub-a");
        assert_eq!(discovered.package().version, Version::new(1, 2, 3));

        // Selecting an explicit package works even when publish = false.
        let explicit = RustProject::discover(ws.path(), Some("private-b"))?;
        assert_eq!(explicit.package().name, "private-b");

        assert!(matches!(
            RustProject::discover(ws.path(), Some("missing")),
            Err(RustError::PackageNotFound(_))
        ));

        // Making the second crate publishable makes workspace discovery ambiguous.
        create_crate(
            &ws.path().join("crates/private-b"),
            "private-b",
            "0.1.0",
            None,
        );
        assert!(matches!(
            RustProject::discover(ws.path(), None),
            Err(RustError::AmbiguousWorkspace(names))
                if names == vec![String::from("private-b"), String::from("pub-a")]
                    || names == vec![String::from("pub-a"), String::from("private-b")]
        ));
        Ok(())
    }

    #[test]
    fn errors_when_workspace_has_no_publishable_crates() -> Result<(), RustError> {
        let ws = TempDir::new()?;
        create_crate(ws.path(), "internal-only", "0.1.0", Some(false));
        assert!(matches!(
            RustProject::discover(ws.path(), None),
            Err(RustError::NoPublishableCrate)
        ));
        Ok(())
    }
}
