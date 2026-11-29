//! `cargo publish` invocation.

use std::path::Path;
use std::process::Command;

use crate::rust::registry::{DEFAULT_REGISTRY_URL, sparse_index_base_url};
use crate::rust::{RustError, command_failed};

/// Publish `package` from `repo_root` via `cargo publish`.
pub fn publish_crate(
    repo_root: &Path,
    package: &str,
    registry_url: &str,
    token: Option<&str>,
) -> Result<(), RustError> {
    publish_crate_with_cargo(Path::new("cargo"), repo_root, package, registry_url, token)
}

/// Publish `package` using an explicit `cargo` binary path.
pub fn publish_crate_with_cargo(
    cargo_bin: &Path,
    repo_root: &Path,
    package: &str,
    registry_url: &str,
    token: Option<&str>,
) -> Result<(), RustError> {
    let mut cmd = Command::new(cargo_bin);
    cmd.args(["publish", "--package", package])
        .current_dir(repo_root);

    let normalized = registry_url.trim().trim_end_matches('/');
    if !normalized.is_empty() && normalized != DEFAULT_REGISTRY_URL {
        let index_arg = if normalized.starts_with("sparse+") {
            String::from(normalized)
        } else {
            format!("sparse+{}", sparse_index_base_url(normalized))
        };
        cmd.args(["--index", &index_arg]);
    }

    if let Some(registry_token) = token {
        cmd.env("CARGO_REGISTRY_TOKEN", registry_token);
    }

    let output = cmd.output()?;

    if !output.status.success() {
        return Err(command_failed("cargo publish", &output));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn invokes_publish_with_expected_arguments() -> Result<(), RustError> {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new()?;
        let log_file = dir.path().join("calls.log");
        let fake_cargo = dir.path().join("fake-cargo");
        let script = format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$CARGO_REGISTRY_TOKEN\" \"$*\" >> '{}'\nexit 0\n",
            log_file.display()
        );
        fs::write(&fake_cargo, script)?;
        fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755))?;

        publish_crate_with_cargo(
            &fake_cargo,
            dir.path(),
            "sendoff",
            "https://staging.crates.io",
            Some("secret-tok"),
        )?;

        let logged = fs::read_to_string(&log_file)?;
        assert_eq!(
            logged,
            "secret-tok|publish --package sendoff --index sparse+https://index.staging.crates.io/\n"
        );
        Ok(())
    }
}
