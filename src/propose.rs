//! `sendoff propose` workflow orchestration.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use semver::Version;
use thiserror::Error;

use crate::changelog::{self, ChangelogError};
use crate::git::{GitError, GitRepo};
use crate::github::{GitHubClient, GitHubError, RepoId};
use crate::rust::{RustError, RustProject, semver_checks};
use crate::version::{self, TagTemplate, VersionError, VersionTarget};

const ATTRIBUTION_FOOTER: &str = "Prepared with [sendoff](https://github.com/mgeisler/sendoff)";

/// Error returned by `propose`.
#[derive(Debug, Error)]
pub enum ProposeError {
    /// Current Git checkout is not on a `release-*` branch.
    #[error("current branch must start with \"release-\" to propose a release")]
    NotOnReleaseBranch,
    /// Repository slug could not be determined from CLI, env, or
    /// `origin` remote.
    #[error(
        "could not determine GitHub repository; pass --repo owner/name or set GITHUB_REPOSITORY"
    )]
    MissingRepository,
    /// Tag-only mode requires a `release-<version>` branch or an
    /// existing matching tag.
    #[error("could not determine target version for {0:?}")]
    UnknownTargetVersion(String),
    /// `cargo semver-checks` reported breaking API changes for the
    /// target version.
    #[error("cargo semver-checks failed for {package} {version}")]
    SemverCheckFailed {
        /// Crate name.
        package: String,
        /// Target crate version.
        version: Version,
    },
    /// Local Git operation failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// GitHub API operation failed.
    #[error(transparent)]
    GitHub(#[from] GitHubError),
    /// Version or tag template operation failed.
    #[error(transparent)]
    Version(#[from] VersionError),
    /// Changelog operation failed.
    #[error(transparent)]
    Changelog(#[from] ChangelogError),
    /// Rust/Cargo ecosystem operation failed.
    #[error(transparent)]
    Rust(#[from] RustError),
    /// Reading or writing a repository or output file failed.
    #[error("I/O error at {}: {source}", .path.display())]
    FileIo {
        /// File path associated with the failure.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

/// Configuration for [`run`].
#[derive(Debug, Clone)]
pub struct ProposeOptions {
    /// Repository working tree path.
    pub repo_root: PathBuf,
    /// Package name when disambiguating workspaces or using
    /// tag-only mode.
    pub package: Option<String>,
    /// Explicit GitHub `owner/name` repository slug.
    pub repo: Option<RepoId>,
    /// Explicit base branch override.
    pub base: Option<String>,
    /// Branch on which `workflow_dispatch` was triggered.
    pub dispatch_branch: Option<String>,
    /// Git tag template.
    pub tag_template: TagTemplate,
    /// Changelog file path relative to `repo_root`.
    pub changelog_file: PathBuf,
    /// Markdown heading prefix for version entries.
    pub changelog_heading_level: String,
    /// Optional prior version from `prepare` (`old-version`).
    pub old_version: Option<Version>,
    /// Whether to run `cargo semver-checks` for Rust crates.
    pub semver_checks: bool,
    /// Optional `$GITHUB_OUTPUT` file path to append outputs to.
    pub github_output: Option<PathBuf>,
}

/// Result produced by [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposeOutcome {
    /// `true` when the release branch was pushed and a PR was opened
    /// or updated; `false` when skipped as a no-op.
    pub proposed: bool,
    /// Pull request number when `proposed` is `true`.
    pub pull_request_number: Option<u64>,
    /// Pull request web URL when `proposed` is `true`.
    pub pull_request_url: Option<String>,
    /// Target base branch name.
    pub base_branch: Option<String>,
    /// Head `release-*` branch name.
    pub head_branch: String,
    /// Target release version.
    pub version: Version,
}

impl fmt::Display for ProposeOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let (true, Some(url)) = (self.proposed, &self.pull_request_url) {
            write!(f, "Proposed release {}: {url}", self.version)
        } else {
            write!(f, "No release proposed for {}", self.head_branch)
        }
    }
}

/// Execute `sendoff propose` against `options` using `github`.
pub fn run(
    options: &ProposeOptions,
    github: &GitHubClient,
) -> Result<ProposeOutcome, ProposeError> {
    run_with_cargo(options, github, Path::new("cargo"))
}

fn run_with_cargo(
    options: &ProposeOptions,
    github: &GitHubClient,
    cargo_bin: &Path,
) -> Result<ProposeOutcome, ProposeError> {
    let git = GitRepo::open(&options.repo_root)?;
    let repo = resolve_repo_id(options.repo.as_ref(), &git)?;

    let Some(head_branch) = git.current_branch()? else {
        return Err(ProposeError::NotOnReleaseBranch);
    };
    if !head_branch.starts_with("release-") {
        return Err(ProposeError::NotOnReleaseBranch);
    }

    let is_rust = git.root().join("Cargo.toml").is_file();
    let (name, version) = if is_rust {
        let project = RustProject::discover(git.root(), options.package.as_deref())?;
        (
            project.package().name.clone(),
            project.package().version.clone(),
        )
    } else {
        let name = match &options.package {
            Some(package) => package.clone(),
            None => repo.name.clone(),
        };
        let target = VersionTarget::from_release_branch(&head_branch)?;
        let version = match target {
            VersionTarget::Explicit(v) => v,
            VersionTarget::Bump(_) => return Err(ProposeError::UnknownTargetVersion(head_branch)),
        };
        (name, version)
    };

    if options
        .old_version
        .as_ref()
        .is_some_and(|old| old == &version)
    {
        let outcome = ProposeOutcome {
            proposed: false,
            pull_request_number: None,
            pull_request_url: None,
            base_branch: None,
            head_branch,
            version,
        };
        write_github_output(options.github_output.as_deref(), &outcome)?;
        return Ok(outcome);
    }

    if is_rust && options.semver_checks {
        let tags = git.list_tags()?;
        let (old_tag, old_ver) = resolve_baseline(
            &git,
            &options.tag_template,
            &name,
            &version,
            options.old_version.as_ref(),
            &tags,
        )?;
        if old_tag.is_some() || old_ver.is_some() {
            let check = semver_checks::run_with_cargo(
                cargo_bin,
                git.root(),
                &name,
                old_tag.as_deref(),
                old_ver.as_ref(),
            )?;
            if check == semver_checks::Outcome::Breaking {
                return Err(ProposeError::SemverCheckFailed {
                    package: name,
                    version,
                });
            }
        }
    }

    let head_sha = git.head_sha()?;
    let gh_repo = github.get_repository(&repo)?;
    let base_branch = git.resolve_base_branch(
        "origin",
        &gh_repo.default_branch,
        options.base.as_deref(),
        options.dispatch_branch.as_deref(),
        &head_sha,
    )?;

    let changelog_abs = git.root().join(&options.changelog_file);
    let changelog_raw =
        fs::read_to_string(&changelog_abs).map_err(|source| ProposeError::FileIo {
            path: changelog_abs.clone(),
            source,
        })?;
    let extracted = changelog::extract(
        &changelog_raw,
        &version.to_string(),
        &options.changelog_heading_level,
    )?;

    let title = format!("Release {name} {version}");
    let body = format_pr_body(&extracted);

    git.push_branch("origin", &head_branch)?;

    let existing = github.list_open_prs_for_head(&repo, &head_branch, &base_branch)?;
    let pr = if let Some(open_pr) = existing.first() {
        github.update_pull_request(&repo, open_pr.number, &title, &body)?
    } else {
        github.create_pull_request(&repo, &title, &head_branch, &base_branch, &body)?
    };

    let outcome = ProposeOutcome {
        proposed: true,
        pull_request_number: Some(pr.number),
        pull_request_url: Some(pr.html_url),
        base_branch: Some(base_branch),
        head_branch,
        version,
    };
    write_github_output(options.github_output.as_deref(), &outcome)?;
    Ok(outcome)
}

fn format_pr_body(changelog_section: &str) -> String {
    let trimmed = changelog_section.trim();
    if trimmed.is_empty() {
        String::from(ATTRIBUTION_FOOTER)
    } else {
        format!("{trimmed}\n\n{ATTRIBUTION_FOOTER}")
    }
}

fn resolve_baseline(
    git: &GitRepo,
    template: &TagTemplate,
    name: &str,
    new_version: &Version,
    explicit_old: Option<&Version>,
    tags: &[String],
) -> Result<(Option<String>, Option<Version>), ProposeError> {
    if let Some(old_ver) = explicit_old {
        let old_tag = version::find_tag(template, name, old_ver, tags)?;
        return Ok((Some(old_tag), Some(old_ver.clone())));
    }

    let mut best: Option<(Version, String)> = None;
    for tag in tags {
        let Some(ver) = template.parse_version(name, tag) else {
            continue;
        };
        if &ver >= new_version {
            continue;
        }
        if !matches!(git.is_ancestor(tag, "HEAD"), Ok(true)) {
            continue;
        }
        match &best {
            None => best = Some((ver, tag.clone())),
            Some((current, _)) if &ver > current => best = Some((ver, tag.clone())),
            Some(_) => {}
        }
    }

    match best {
        Some((ver, tag)) => Ok((Some(tag), Some(ver))),
        None => Ok((None, None)),
    }
}

fn resolve_repo_id(explicit: Option<&RepoId>, git: &GitRepo) -> Result<RepoId, ProposeError> {
    if let Some(repo) = explicit {
        return Ok(repo.clone());
    }
    if let Ok(env_repo) = std::env::var("GITHUB_REPOSITORY") {
        let trimmed = env_repo.trim();
        if !trimmed.is_empty() {
            return Ok(RepoId::from_str(trimmed)?);
        }
    }
    if let Some(url) = git.remote_url("origin")? {
        if let Some(repo) = parse_github_remote_url(&url) {
            return Ok(repo);
        }
    }
    Err(ProposeError::MissingRepository)
}

fn parse_github_remote_url(url: &str) -> Option<RepoId> {
    let trimmed = url.trim().trim_end_matches('/');
    let path = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))?;
    let slug = path.strip_suffix(".git").unwrap_or(path);
    RepoId::from_str(slug).ok()
}

fn write_github_output(path: Option<&Path>, outcome: &ProposeOutcome) -> Result<(), ProposeError> {
    let Some(output_path) = path else {
        return Ok(());
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(output_path)
        .map_err(|source| ProposeError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;

    writeln!(file, "proposed={}", outcome.proposed).map_err(|source| ProposeError::FileIo {
        path: output_path.to_path_buf(),
        source,
    })?;
    if let Some(num) = outcome.pull_request_number {
        writeln!(file, "pr-number={num}").map_err(|source| ProposeError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;
    }
    if let Some(url) = &outcome.pull_request_url {
        writeln!(file, "pr-url={url}").map_err(|source| ProposeError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("execute git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from(String::from_utf8_lossy(&out.stdout).trim())
    }

    #[cfg(unix)]
    struct MultiRouteFakeGh {
        _dir: TempDir,
        bin: PathBuf,
        methods_log: PathBuf,
    }

    #[cfg(unix)]
    impl MultiRouteFakeGh {
        fn new(routes: &[(&str, &str, serde_json::Value)]) -> anyhow::Result<Self> {
            let dir = TempDir::new()?;
            let methods_log = dir.path().join("calls.log");
            let mut case_arms = String::new();
            for (idx, (method, pattern, body)) in routes.iter().enumerate() {
                let fixture = dir.path().join(format!("route-{idx}.json"));
                fs::write(&fixture, body.to_string())?;
                case_arms.push_str(&format!(
                    "    \"{method}:{pattern}\") cat '{}' ;;\n",
                    fixture.display()
                ));
            }
            let bin = dir.path().join("fake-gh");
            let script = format!(
                "#!/bin/sh\nmethod=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--method\" ]; then method=\"$arg\"; fi\n  prev=\"$arg\"\n  last=\"$arg\"\ndone\nprintf '%s %s\\n' \"$method\" \"$last\" >> '{}'\ncase \"$method:$last\" in\n{case_arms}    *) echo \"HTTP 404 Not Found: $method $last\" >&2; exit 1 ;;\nesac\n",
                methods_log.display()
            );
            let status = Command::new("sh")
                .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "--"])
                .arg(&bin)
                .arg(&script)
                .status()?;
            assert!(status.success());
            Ok(Self {
                _dir: dir,
                bin,
                methods_log,
            })
        }

        fn client(&self) -> GitHubClient {
            GitHubClient::with_gh_bin(&self.bin, Some(String::from("tok")))
        }

        fn calls(&self) -> anyhow::Result<Vec<String>> {
            let raw = fs::read_to_string(&self.methods_log)?;
            Ok(raw.lines().map(String::from).collect())
        }
    }

    #[cfg(unix)]
    fn write_fake_cargo(dir: &Path, exit_code: i32, log: &Path) -> anyhow::Result<PathBuf> {
        let bin = dir.join("fake-cargo");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit {exit_code}\n",
            log.display()
        );
        let status = Command::new("sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "--"])
            .arg(&bin)
            .arg(&script)
            .status()?;
        assert!(status.success());
        Ok(bin)
    }

    struct TestRepo {
        _root: TempDir,
        remote: PathBuf,
        work: PathBuf,
        git: GitRepo,
    }

    impl TestRepo {
        fn new_prepared_release() -> anyhow::Result<Self> {
            let root = TempDir::new()?;
            let remote = root.path().join("remote.git");
            let work = root.path().join("work");
            fs::create_dir_all(&remote)?;
            git_in(&remote, &["init", "--bare", "--initial-branch=main"]);
            git_in(
                root.path(),
                &[
                    "clone",
                    remote.to_str().expect("UTF-8 remote path"),
                    work.to_str().expect("UTF-8 work path"),
                ],
            );

            let git = GitRepo::open(&work)?;
            git.configure_identity("Tester", "tester@example.com")?;

            fs::create_dir_all(work.join("src"))?;
            fs::write(
                work.join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )?;
            fs::write(work.join("src/lib.rs"), "")?;
            fs::write(
                work.join("CHANGELOG.md"),
                "# Changelog\n\n## Version 0.1.0 (2026-10-01)\n\n- Initial.\n",
            )?;
            git.stage_and_commit(
                &[
                    Path::new("Cargo.toml"),
                    Path::new("src/lib.rs"),
                    Path::new("CHANGELOG.md"),
                ],
                "Initial release",
            )?;
            git_in(&work, &["branch", "-M", "main"]);
            git.push_branch("origin", "main")?;
            git_in(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            git.create_and_push_tag("origin", "0.1.0", &git.head_sha()?)?;

            // Create release-0.2.0 branch with changelog + bumped version.
            git.create_branch("release-0.2.0", None)?;
            fs::write(
                work.join("CHANGELOG.md"),
                "# Changelog\n\n## Version 0.2.0 (2026-11-22)\n\n- New feature.\n\n## Version 0.1.0 (2026-10-01)\n\n- Initial.\n",
            )?;
            git.stage_and_commit(&[Path::new("CHANGELOG.md")], "Update changelog")?;
            fs::write(
                work.join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
            )?;
            git.stage_and_commit(&[Path::new("Cargo.toml")], "Bump version to 0.2.0")?;

            Ok(Self {
                _root: root,
                remote,
                work,
                git,
            })
        }
    }

    fn base_options(repo_root: &Path) -> ProposeOptions {
        ProposeOptions {
            repo_root: repo_root.to_path_buf(),
            package: None,
            repo: Some(RepoId {
                owner: String::from("mgeisler"),
                name: String::from("demo"),
            }),
            base: None,
            dispatch_branch: None,
            tag_template: TagTemplate::default(),
            changelog_file: PathBuf::from("CHANGELOG.md"),
            changelog_heading_level: String::from("##"),
            old_version: None,
            semver_checks: true,
            github_output: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn propose_runs_semver_checks_pushes_branch_and_opens_then_updates_pr() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_prepared_release()?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;

        let gh_create = MultiRouteFakeGh::new(&[
            (
                "GET",
                "/repos/mgeisler/demo",
                json!({
                    "id": 1,
                    "name": "demo",
                    "full_name": "mgeisler/demo",
                    "default_branch": "main",
                    "html_url": "https://github.com/mgeisler/demo",
                }),
            ),
            ("GET", "/repos/mgeisler/demo/pulls", json!([])),
            (
                "POST",
                "/repos/mgeisler/demo/pulls",
                json!({
                    "number": 42,
                    "title": "Release demo 0.2.0",
                    "body": "- New feature.\n\nPrepared with [sendoff](https://github.com/mgeisler/sendoff)",
                    "html_url": "https://github.com/mgeisler/demo/pull/42",
                    "state": "open",
                    "merged_at": null,
                    "merge_commit_sha": null,
                    "head": { "ref": "release-0.2.0", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
        ])?;

        let output_file = test_repo.work.join(".git/github_output");
        let mut opts = base_options(&test_repo.work);
        opts.github_output = Some(output_file.clone());

        let outcome = run_with_cargo(&opts, &gh_create.client(), &fake_cargo)?;
        assert_eq!(
            outcome,
            ProposeOutcome {
                proposed: true,
                pull_request_number: Some(42),
                pull_request_url: Some(String::from("https://github.com/mgeisler/demo/pull/42")),
                base_branch: Some(String::from("main")),
                head_branch: String::from("release-0.2.0"),
                version: Version::new(0, 2, 0),
            }
        );

        let cargo_args = fs::read_to_string(&cargo_log)?;
        assert_eq!(
            cargo_args,
            "semver-checks check-release --package demo --baseline-rev 0.1.0\n"
        );
        // Remote branch was pushed.
        let remote_ref = git_in(
            &test_repo.remote,
            &["rev-parse", "--verify", "refs/heads/release-0.2.0"],
        );
        assert_eq!(remote_ref, test_repo.git.head_sha()?);

        let gh_out = fs::read_to_string(&output_file)?;
        assert!(gh_out.contains("proposed=true\n"));
        assert!(gh_out.contains("pr-number=42\n"));
        assert!(gh_out.contains("pr-url=https://github.com/mgeisler/demo/pull/42\n"));

        // Re-running propose when PR #42 is already open updates it instead of creating a duplicate.
        let gh_update = MultiRouteFakeGh::new(&[
            (
                "GET",
                "/repos/mgeisler/demo",
                json!({
                    "id": 1,
                    "name": "demo",
                    "full_name": "mgeisler/demo",
                    "default_branch": "main",
                    "html_url": "https://github.com/mgeisler/demo",
                }),
            ),
            (
                "GET",
                "/repos/mgeisler/demo/pulls",
                json!([{
                    "number": 42,
                    "title": "Release demo 0.2.0",
                    "body": "Old body",
                    "html_url": "https://github.com/mgeisler/demo/pull/42",
                    "state": "open",
                    "merged_at": null,
                    "merge_commit_sha": null,
                    "head": { "ref": "release-0.2.0", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }]),
            ),
            (
                "PATCH",
                "/repos/mgeisler/demo/pulls/42",
                json!({
                    "number": 42,
                    "title": "Release demo 0.2.0",
                    "body": "Updated",
                    "html_url": "https://github.com/mgeisler/demo/pull/42",
                    "state": "open",
                    "merged_at": null,
                    "merge_commit_sha": null,
                    "head": { "ref": "release-0.2.0", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
        ])?;

        let update_outcome = run_with_cargo(&opts, &gh_update.client(), &fake_cargo)?;
        assert_eq!(update_outcome.pull_request_number, Some(42));
        assert_eq!(
            gh_update.calls()?,
            vec![
                "GET /repos/mgeisler/demo",
                "GET /repos/mgeisler/demo/pulls",
                "PATCH /repos/mgeisler/demo/pulls/42",
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn propose_fails_when_semver_checks_detects_breaking_change() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_prepared_release()?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 1, &cargo_log)?;
        let gh = MultiRouteFakeGh::new(&[])?;
        let opts = base_options(&test_repo.work);

        assert!(matches!(
            run_with_cargo(&opts, &gh.client(), &fake_cargo),
            Err(ProposeError::SemverCheckFailed { package, version })
                if package == "demo" && version == Version::new(0, 2, 0)
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn propose_is_noop_when_old_version_equals_new_version_and_requires_release_branch()
    -> anyhow::Result<()> {
        let test_repo = TestRepo::new_prepared_release()?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let gh = MultiRouteFakeGh::new(&[])?;

        let mut opts = base_options(&test_repo.work);
        opts.old_version = Some(Version::new(0, 2, 0));
        let outcome = run_with_cargo(&opts, &gh.client(), &fake_cargo)?;
        assert!(!outcome.proposed);
        assert_eq!(outcome.pull_request_number, None);

        git_in(&test_repo.work, &["checkout", "main"]);
        opts.old_version = None;
        assert!(matches!(
            run_with_cargo(&opts, &gh.client(), &fake_cargo),
            Err(ProposeError::NotOnReleaseBranch)
        ));
        Ok(())
    }
}
