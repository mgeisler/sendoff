//! `cargo semver-checks` integration.

use std::path::Path;
use std::process::Command;

use semver::Version;

use crate::rust::{RustError, command_failed};

/// Outcome of running `cargo semver-checks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemverCheckOutcome {
    /// No SemVer-breaking API changes were detected.
    Compatible,
    /// SemVer-breaking API changes were detected.
    Breaking,
}

/// Run `cargo semver-checks` for `package` in `repo_root`.
pub fn run_semver_checks(
    repo_root: &Path,
    package: &str,
    baseline_rev: Option<&str>,
    baseline_version: Option<&Version>,
) -> Result<SemverCheckOutcome, RustError> {
    run_semver_checks_with_cargo(
        Path::new("cargo"),
        repo_root,
        package,
        baseline_rev,
        baseline_version,
    )
}

/// Run `cargo semver-checks` using an explicit `cargo` binary path.
pub fn run_semver_checks_with_cargo(
    cargo_bin: &Path,
    repo_root: &Path,
    package: &str,
    baseline_rev: Option<&str>,
    baseline_version: Option<&Version>,
) -> Result<SemverCheckOutcome, RustError> {
    let mut cmd = Command::new(cargo_bin);
    cmd.args(["semver-checks", "check-release", "--package", package])
        .current_dir(repo_root);

    if let Some(rev) = baseline_rev {
        cmd.args(["--baseline-rev", rev]);
    } else if let Some(version) = baseline_version {
        let ver_str = version.to_string();
        cmd.args(["--baseline-version", &ver_str]);
    }

    let output = cmd.output()?;

    match output.status.code() {
        Some(0) => Ok(SemverCheckOutcome::Compatible),
        Some(1) => Ok(SemverCheckOutcome::Breaking),
        _ => Err(command_failed("cargo semver-checks", &output)),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn invokes_semver_checks_with_expected_arguments() -> Result<(), RustError> {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new()?;
        let log_file = dir.path().join("calls.log");
        let fake_cargo = dir.path().join("fake-cargo");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log_file.display()
        );
        fs::write(&fake_cargo, script)?;
        fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755))?;

        assert_eq!(
            run_semver_checks_with_cargo(
                &fake_cargo,
                dir.path(),
                "sendoff",
                Some("0.0.1"),
                Some(&Version::new(0, 0, 1)),
            )?,
            SemverCheckOutcome::Compatible
        );

        let fail1_cargo = dir.path().join("fake-cargo-1");
        fs::write(&fail1_cargo, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(&fail1_cargo, fs::Permissions::from_mode(0o755))?;
        assert_eq!(
            run_semver_checks_with_cargo(
                &fail1_cargo,
                dir.path(),
                "sendoff",
                None,
                Some(&Version::new(0, 0, 1)),
            )?,
            SemverCheckOutcome::Breaking
        );

        let fail2_cargo = dir.path().join("fake-cargo-2");
        fs::write(&fail2_cargo, "#!/bin/sh\necho 'tool error' >&2\nexit 2\n")?;
        fs::set_permissions(&fail2_cargo, fs::Permissions::from_mode(0o755))?;
        assert!(matches!(
            run_semver_checks_with_cargo(&fail2_cargo, dir.path(), "sendoff", Some("0.0.1"), None),
            Err(RustError::CommandFailed {
                command: "cargo semver-checks",
                ..
            })
        ));

        let logged = fs::read_to_string(&log_file)?;
        assert_eq!(
            logged,
            "semver-checks check-release --package sendoff --baseline-rev 0.0.1\n"
        );
        Ok(())
    }
}
