//! `cargo semver-checks` integration.

use std::path::Path;
use std::process::Command;

use semver::Version;

use crate::rust::{RustError, command_failed};

/// Outcome of running `cargo semver-checks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No SemVer-breaking API changes were detected.
    Compatible,
    /// SemVer-breaking API changes were detected.
    Breaking,
}

/// Run `cargo semver-checks` for `package` in `repo_root`.
pub fn run(
    repo_root: &Path,
    package: &str,
    baseline_rev: Option<&str>,
    baseline_version: Option<&Version>,
) -> Result<Outcome, RustError> {
    run_with_cargo(
        Path::new("cargo"),
        repo_root,
        package,
        baseline_rev,
        baseline_version,
    )
}

/// Run `cargo semver-checks` using an explicit `cargo` binary path.
pub fn run_with_cargo(
    cargo_bin: &Path,
    repo_root: &Path,
    package: &str,
    baseline_rev: Option<&str>,
    baseline_version: Option<&Version>,
) -> Result<Outcome, RustError> {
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
        Some(0) => Ok(Outcome::Compatible),
        Some(1) => Ok(Outcome::Breaking),
        _ => Err(command_failed("cargo semver-checks", &output)),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    fn write_executable_script(path: &Path, content: &str) {
        // Create the executable in a child process so no concurrent
        // test thread can inherit a writable fd across fork (ETXTBSY).
        let status = Command::new("sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "--"])
            .arg(path)
            .arg(content)
            .status()
            .expect("create executable script");
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn invokes_semver_checks_with_expected_arguments() -> Result<(), RustError> {
        let dir = TempDir::new()?;
        let log_file = dir.path().join("calls.log");
        let fake_cargo = dir.path().join("fake-cargo");
        let script = textwrap::dedent(&format!(
            r#"
            #!/bin/sh
            printf '%s\n' "$*" >> '{}'
            exit 0
            "#,
            log_file.display()
        ));
        write_executable_script(&fake_cargo, script.trim_start_matches('\n'));

        assert_eq!(
            run_with_cargo(
                &fake_cargo,
                dir.path(),
                "sendoff",
                Some("0.0.1"),
                Some(&Version::new(0, 0, 1)),
            )?,
            Outcome::Compatible
        );

        let fail1_cargo = dir.path().join("fake-cargo-1");
        write_executable_script(&fail1_cargo, "#!/bin/sh\nexit 1\n");
        assert_eq!(
            run_with_cargo(
                &fail1_cargo,
                dir.path(),
                "sendoff",
                None,
                Some(&Version::new(0, 0, 1)),
            )?,
            Outcome::Breaking
        );

        let fail2_cargo = dir.path().join("fake-cargo-2");
        write_executable_script(&fail2_cargo, "#!/bin/sh\necho 'tool error' >&2\nexit 2\n");
        assert!(matches!(
            run_with_cargo(&fail2_cargo, dir.path(), "sendoff", Some("0.0.1"), None),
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
