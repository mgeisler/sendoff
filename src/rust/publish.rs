//! `cargo publish` invocation.

use std::path::Path;
use std::process::Command;

use crate::rust::{RustError, command_failed, registry};

/// Publish `package` from `repo_root` via `cargo publish`.
pub fn run(
    repo_root: &Path,
    package: &str,
    registry_url: &str,
    token: Option<&str>,
) -> Result<(), RustError> {
    run_with_cargo(Path::new("cargo"), repo_root, package, registry_url, token)
}

/// Publish `package` using an explicit `cargo` binary path.
pub fn run_with_cargo(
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
    if !normalized.is_empty() && normalized != registry::DEFAULT_URL {
        let index_arg = if normalized.starts_with("sparse+") {
            String::from(normalized)
        } else {
            format!("sparse+{}", registry::sparse_index_base_url(normalized))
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
        let dir = TempDir::new()?;
        let log_file = dir.path().join("calls.log");
        let fake_cargo = dir.path().join("fake-cargo");
        let script = textwrap::dedent(&format!(
            r#"
            #!/bin/sh
            printf '%s|%s\n' "$CARGO_REGISTRY_TOKEN" "$*" >> '{}'
            exit 0
            "#,
            log_file.display()
        ));
        let script = script.trim_start_matches('\n');
        // Create the executable in a child process so no concurrent
        // test thread can inherit a writable fd across fork (ETXTBSY).
        let status = Command::new("sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "--"])
            .arg(&fake_cargo)
            .arg(script)
            .status()?;
        assert!(status.success());

        run_with_cargo(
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
