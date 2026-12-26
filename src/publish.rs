//! `sendoff publish` workflow orchestration.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use semver::Version;
use thiserror::Error;

use crate::changelog::{self, ChangelogError};
use crate::git::{GitError, GitRepo};
use crate::github::{CreateRelease, GitHubClient, GitHubError, PullRequest, RepoId};
use crate::rust::{self, RustError, RustProject, registry};
use crate::version::{self, ReleaseNameTemplate, TagTemplate, VersionError, VersionTarget};

/// Error returned by `publish`.
#[derive(Debug, Error)]
pub enum PublishError {
    /// Repository slug could not be determined from CLI, env, or
    /// `origin` remote.
    #[error(
        "could not determine GitHub repository; pass --repo owner/name or set GITHUB_REPOSITORY"
    )]
    MissingRepository,
    /// Current checkout is detached when automatic release PR
    /// verification requires a base branch name.
    #[error("HEAD is detached; check out a branch, pass --base, or pass --force")]
    DetachedHead,
    /// Tag-only mode could not determine a concrete SemVer version.
    #[error("could not determine release version for {0:?}; pass an explicit version")]
    UnknownVersion(String),
    /// Git tag already exists at a commit different from the target
    /// release commit.
    #[error("release tag {tag:?} points to {actual}, expected {expected}")]
    TagCommitMismatch {
        /// Rendered Git tag name.
        tag: String,
        /// Expected target commit SHA.
        expected: String,
        /// Actual commit SHA pointed to by the existing tag.
        actual: String,
    },
    /// Git tag or GitHub Release already exists while the crate
    /// version is missing from the registry.
    #[error(
        "out-of-sync release state for {package} {version}: missing from registry while {}",
        format_existing_artifacts(*tag_exists, *release_exists)
    )]
    OutOfSyncState {
        /// Crate name.
        package: String,
        /// Crate version.
        version: Version,
        /// Whether the Git tag already exists.
        tag_exists: bool,
        /// Whether the GitHub Release already exists.
        release_exists: bool,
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

fn format_existing_artifacts(tag_exists: bool, release_exists: bool) -> &'static str {
    match (tag_exists, release_exists) {
        (true, true) => "Git tag and GitHub Release already exist",
        (true, false) => "Git tag already exists",
        (false, true) => "GitHub Release already exists",
        (false, false) => "no release artifacts exist",
    }
}

/// Configuration for [`run`].
#[derive(Debug, Clone)]
pub struct PublishOptions {
    /// Repository working tree path.
    pub repo_root: PathBuf,
    /// Explicit version for tag-only repositories.
    pub version: Option<Version>,
    /// Package name when disambiguating workspaces or using
    /// tag-only mode.
    pub package: Option<String>,
    /// Explicit GitHub `owner/name` repository slug.
    pub repo: Option<RepoId>,
    /// Base branch override used by the release PR safety guard.
    pub base: Option<String>,
    /// Git tag template.
    pub tag_template: TagTemplate,
    /// GitHub Release title template.
    pub release_name_template: ReleaseNameTemplate,
    /// Changelog file path relative to `repo_root`.
    pub changelog_file: PathBuf,
    /// Markdown heading prefix for version entries.
    pub changelog_heading_level: String,
    /// Crate registry base URL.
    pub registry_url: String,
    /// Optional Cargo registry token passed to `cargo publish`.
    pub cargo_token: Option<String>,
    /// Bypass the merged release PR safety guard (for manual
    /// dispatch or local `--force` publishing).
    pub force: bool,
    /// Allow auto-publishing merged `release-*` PRs from forks.
    pub allow_fork_release_prs: bool,
    /// Optional `$GITHUB_OUTPUT` file path to append outputs to.
    pub github_output: Option<PathBuf>,
}

/// Result produced by [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    /// `true` when any release artifact (crate, Git tag, or GitHub
    /// Release) was published or created.
    pub published: bool,
    /// `true` when `cargo publish` was executed.
    pub crate_published: bool,
    /// `true` when the Git tag was created and pushed.
    pub tag_created: bool,
    /// `true` when the GitHub Release was created.
    pub release_created: bool,
    /// Target release version when publishing was evaluated.
    pub version: Option<Version>,
    /// Rendered Git tag when publishing was evaluated.
    pub tag: Option<String>,
    /// GitHub Release web URL when available.
    pub release_url: Option<String>,
}

impl fmt::Display for PublishOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.published {
            let tag = self.tag.as_deref().unwrap_or("unknown");
            if let Some(url) = &self.release_url {
                write!(f, "Published release {tag}: {url}")
            } else {
                write!(f, "Published release {tag}")
            }
        } else if let Some(tag) = &self.tag {
            write!(f, "Release {tag} is already published")
        } else {
            write!(f, "Skipped publish: commit is not a merged release PR")
        }
    }
}

/// Execute `sendoff publish` against `options` using `github`.
pub fn run(
    options: &PublishOptions,
    github: &GitHubClient,
) -> Result<PublishOutcome, PublishError> {
    run_with_cargo(options, github, Path::new("cargo"))
}

fn run_with_cargo(
    options: &PublishOptions,
    github: &GitHubClient,
    cargo_bin: &Path,
) -> Result<PublishOutcome, PublishError> {
    let git = GitRepo::open(&options.repo_root)?;
    let repo = resolve_repo_id(options.repo.as_ref(), &git)?;
    let head_sha = git.head_sha()?;

    let (target_sha, release_pr) = if options.force {
        (head_sha, None)
    } else {
        let base_branch = match &options.base {
            Some(branch) => branch.clone(),
            None => match git.current_branch()? {
                Some(branch) => branch,
                None => return Err(PublishError::DetachedHead),
            },
        };
        let pulls = github.list_commit_pulls(&repo, &head_sha)?;
        let matching =
            find_qualifying_release_pr(&pulls, &base_branch, options.allow_fork_release_prs);
        let Some(pr) = matching else {
            let outcome = PublishOutcome {
                published: false,
                crate_published: false,
                tag_created: false,
                release_created: false,
                version: None,
                tag: None,
                release_url: None,
            };
            write_github_output(options.github_output.as_deref(), &outcome)?;
            return Ok(outcome);
        };

        let refspec = format!("refs/pull/{}/head", pr.number);
        git.fetch_ref("origin", &refspec)?;
        git.checkout_detached(&pr.head.sha)?;
        (pr.head.sha.clone(), Some(pr))
    };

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
        let version =
            resolve_generic_version(options.version.as_ref(), release_pr.as_ref(), &name)?;
        (name, version)
    };

    let tags = git.list_tags()?;
    let mismatched_tags =
        version::detect_mismatched_version_tags(&options.tag_template, &name, &tags);
    if !mismatched_tags.is_empty() {
        return Err(PublishError::Version(VersionError::TagFormatMismatch {
            expected_template: options.tag_template.to_string(),
            mismatched_tags,
        }));
    }

    let changelog_abs = git.root().join(&options.changelog_file);
    let changelog_raw =
        fs::read_to_string(&changelog_abs).map_err(|source| PublishError::FileIo {
            path: changelog_abs.clone(),
            source,
        })?;
    let release_notes = changelog::extract(
        &changelog_raw,
        &version.to_string(),
        &options.changelog_heading_level,
    )?;

    let tag = options.tag_template.render(&name, &version);
    let tag_commit = git.tag_commit(&tag)?;
    if let Some(actual) = &tag_commit {
        if actual != &target_sha {
            return Err(PublishError::TagCommitMismatch {
                tag,
                expected: target_sha,
                actual: actual.clone(),
            });
        }
    }
    let tag_exists = tag_commit.is_some();

    let existing_release = github.get_release_by_tag(&repo, &tag)?;
    let release_exists = existing_release.is_some();

    let registry_exists = if is_rust {
        registry::version_exists(&options.registry_url, &name, &version)?
    } else {
        true
    };

    if is_rust && !registry_exists && (tag_exists || release_exists) {
        return Err(PublishError::OutOfSyncState {
            package: name,
            version,
            tag_exists,
            release_exists,
        });
    }

    if registry_exists && tag_exists && release_exists {
        let outcome = PublishOutcome {
            published: false,
            crate_published: false,
            tag_created: false,
            release_created: false,
            version: Some(version),
            tag: Some(tag),
            release_url: existing_release.map(|r| r.html_url),
        };
        write_github_output(options.github_output.as_deref(), &outcome)?;
        return Ok(outcome);
    }

    let mut crate_published = false;
    if is_rust && !registry_exists {
        rust::publish::run_with_cargo(
            cargo_bin,
            git.root(),
            &name,
            &options.registry_url,
            options.cargo_token.as_deref(),
        )?;
        crate_published = true;
    }

    let mut tag_created = false;
    if !tag_exists {
        git.create_and_push_tag("origin", &tag, &target_sha)?;
        tag_created = true;
    }

    let mut release_created = false;
    let release_url = if let Some(release) = existing_release {
        Some(release.html_url)
    } else {
        let mut existing_versions = Vec::new();
        for existing_tag in &tags {
            if let Some(parsed) = options.tag_template.parse_version(&name, existing_tag) {
                existing_versions.push(parsed);
            }
        }
        let make_latest = version::is_latest_stable(&version, &existing_versions);
        let prerelease = !version.pre.is_empty();
        let release_name = options.release_name_template.render(&name, &version, &tag);
        let created = github.create_release(
            &repo,
            &CreateRelease {
                tag_name: &tag,
                target_commitish: &target_sha,
                name: &release_name,
                body: &release_notes,
                prerelease,
                make_latest,
            },
        )?;
        release_created = true;
        Some(created.html_url)
    };

    let outcome = PublishOutcome {
        published: crate_published || tag_created || release_created,
        crate_published,
        tag_created,
        release_created,
        version: Some(version),
        tag: Some(tag),
        release_url,
    };
    write_github_output(options.github_output.as_deref(), &outcome)?;
    Ok(outcome)
}

fn find_qualifying_release_pr(
    pulls: &[PullRequest],
    base_branch: &str,
    allow_fork_release_prs: bool,
) -> Option<PullRequest> {
    for pr in pulls {
        if pr.merged_at.is_none() {
            continue;
        }
        if pr.base.ref_name != base_branch {
            continue;
        }
        if !allow_fork_release_prs && !is_same_repository(pr) {
            continue;
        }
        if !pr.head.ref_name.starts_with("release-") {
            continue;
        }
        return Some(pr.clone());
    }
    None
}

fn is_same_repository(pr: &PullRequest) -> bool {
    match (&pr.head.repo, &pr.base.repo) {
        (Some(head_repo), Some(base_repo)) => head_repo.id == base_repo.id,
        _ => false,
    }
}

fn resolve_generic_version(
    explicit: Option<&Version>,
    release_pr: Option<&PullRequest>,
    name: &str,
) -> Result<Version, PublishError> {
    if let Some(version) = explicit {
        return Ok(version.clone());
    }
    if let Some(pr) = release_pr {
        if let Ok(VersionTarget::Explicit(version)) =
            VersionTarget::from_release_branch(&pr.head.ref_name)
        {
            return Ok(version);
        }
    }
    Err(PublishError::UnknownVersion(String::from(name)))
}

fn resolve_repo_id(explicit: Option<&RepoId>, git: &GitRepo) -> Result<RepoId, PublishError> {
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
    Err(PublishError::MissingRepository)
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

fn write_github_output(path: Option<&Path>, outcome: &PublishOutcome) -> Result<(), PublishError> {
    let Some(output_path) = path else {
        return Ok(());
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(output_path)
        .map_err(|source| PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;

    writeln!(file, "published={}", outcome.published).map_err(|source| PublishError::FileIo {
        path: output_path.to_path_buf(),
        source,
    })?;
    writeln!(file, "crate-published={}", outcome.crate_published).map_err(|source| {
        PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        }
    })?;
    writeln!(file, "tag-created={}", outcome.tag_created).map_err(|source| {
        PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        }
    })?;
    writeln!(file, "release-created={}", outcome.release_created).map_err(|source| {
        PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        }
    })?;
    if let Some(version) = &outcome.version {
        writeln!(file, "version={version}").map_err(|source| PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;
    }
    if let Some(tag) = &outcome.tag {
        writeln!(file, "tag={tag}").map_err(|source| PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;
    }
    if let Some(url) = &outcome.release_url {
        writeln!(file, "release-url={url}").map_err(|source| PublishError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::process::Command;
    use std::thread;

    use serde_json::{Value, json};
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

    fn spawn_sparse_registry(status_line: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp listener");
        let addr = listener.local_addr().expect("local addr");
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0_u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}")
    }

    #[cfg(unix)]
    struct MultiRouteFakeGh {
        _dir: TempDir,
        bin: PathBuf,
        methods_log: PathBuf,
        stdin_log: PathBuf,
    }

    #[cfg(unix)]
    impl MultiRouteFakeGh {
        fn new(routes: &[(&str, &str, i32, Value, &str)]) -> anyhow::Result<Self> {
            let dir = TempDir::new()?;
            let methods_log = dir.path().join("calls.log");
            let stdin_log = dir.path().join("stdin.log");
            let mut case_arms = String::new();
            for (idx, (method, pattern, exit_code, body, stderr)) in routes.iter().enumerate() {
                let stdout_file = dir.path().join(format!("route-{idx}.out"));
                let stderr_file = dir.path().join(format!("route-{idx}.err"));
                fs::write(&stdout_file, body.to_string())?;
                fs::write(&stderr_file, stderr)?;
                case_arms.push_str(&format!(
                    "    \"{method}:{pattern}\") cat '{}' ; cat '{}' >&2 ; exit {exit_code} ;;\n",
                    stdout_file.display(),
                    stderr_file.display()
                ));
            }
            let bin = dir.path().join("fake-gh");
            let script = format!(
                r#"#!/bin/sh
method=""
prev=""
has_input=0
for arg in "$@"; do
  if [ "$prev" = "--method" ]; then method="$arg"; fi
  if [ "$arg" = "--input" ]; then has_input=1; fi
  prev="$arg"
  last="$arg"
done
if [ "$has_input" -eq 1 ]; then cat > '{}'; fi
printf '%s %s\n' "$method" "$last" >> '{}'
case "$method:$last" in
{case_arms}    *) echo "HTTP 404 Not Found: $method $last" >&2; exit 1 ;;
esac
"#,
                stdin_log.display(),
                methods_log.display(),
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
                stdin_log,
            })
        }

        fn client(&self) -> GitHubClient {
            GitHubClient::with_gh_bin(&self.bin, Some(String::from("tok")))
        }

        fn calls(&self) -> anyhow::Result<Vec<String>> {
            if !self.methods_log.is_file() {
                return Ok(Vec::new());
            }
            let raw = fs::read_to_string(&self.methods_log)?;
            Ok(raw.lines().map(String::from).collect())
        }

        fn last_stdin_json(&self) -> anyhow::Result<Value> {
            let raw = fs::read_to_string(&self.stdin_log)?;
            Ok(serde_json::from_str(&raw)?)
        }
    }

    #[cfg(unix)]
    fn write_fake_cargo(dir: &Path, exit_code: i32, log: &Path) -> anyhow::Result<PathBuf> {
        let bin = dir.join("fake-cargo");
        let script = format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$CARGO_REGISTRY_TOKEN\" \"$*\" >> '{}'\nexit {exit_code}\n",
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
        release_head_sha: String,
        merge_sha: String,
    }

    impl TestRepo {
        fn new_merged_release(
            version: &str,
            prior_tags: &[&str],
            with_changelog_entry: bool,
        ) -> anyhow::Result<Self> {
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
                r#"[package]
name = "demo"
version = "0.1.0"
edition = "2021"
"#,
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
                "Initial commit",
            )?;
            git_in(&work, &["branch", "-M", "main"]);
            git.push_branch("origin", "main")?;
            git_in(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);

            let base_sha = git.head_sha()?;
            for prior_tag in prior_tags {
                git.create_and_push_tag("origin", prior_tag, &base_sha)?;
            }

            // Create release branch with bumped Cargo.toml and changelog.
            let branch_name = format!("release-{version}");
            git.create_branch(&branch_name, None)?;
            if with_changelog_entry {
                fs::write(
                    work.join("CHANGELOG.md"),
                    format!(
                        "# Changelog\n\n## Version {version} (2026-12-24)\n\n- Shipped {version}.\n\n## Version 0.1.0 (2026-10-01)\n\n- Initial.\n"
                    ),
                )?;
                git.stage_and_commit(&[Path::new("CHANGELOG.md")], "Update changelog")?;
            }
            fs::write(
                work.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"demo\"\nversion = \"{version}\"\nedition = \"2021\"\n"
                ),
            )?;
            git.stage_and_commit(&[Path::new("Cargo.toml")], "Bump version")?;
            let release_head_sha = git.head_sha()?;
            // Publish PR head ref on bare remote as GitHub does.
            git_in(
                &work,
                &[
                    "push",
                    "origin",
                    &format!("{release_head_sha}:refs/pull/42/head"),
                ],
            );

            // Advance main with a concurrent commit, then merge release
            // branch so merge_sha != release_head_sha.
            git_in(&work, &["checkout", "main"]);
            fs::write(work.join("CONCURRENT.txt"), "concurrent work\n")?;
            git.stage_and_commit(&[Path::new("CONCURRENT.txt")], "Concurrent commit")?;
            git_in(
                &work,
                &["merge", "--no-ff", "-m", "Merge release PR", &branch_name],
            );
            git.push_branch("origin", "main")?;
            let merge_sha = git.head_sha()?;

            Ok(Self {
                _root: root,
                remote,
                work,
                git,
                release_head_sha,
                merge_sha,
            })
        }
    }

    fn base_options(repo_root: &Path, registry_url: String) -> PublishOptions {
        PublishOptions {
            repo_root: repo_root.to_path_buf(),
            version: None,
            package: None,
            repo: Some(RepoId {
                owner: String::from("mgeisler"),
                name: String::from("demo"),
            }),
            base: None,
            tag_template: TagTemplate::default(),
            release_name_template: ReleaseNameTemplate::default(),
            changelog_file: PathBuf::from("CHANGELOG.md"),
            changelog_heading_level: String::from("##"),
            registry_url,
            cargo_token: Some(String::from("crate-tok")),
            force: false,
            allow_fork_release_prs: false,
            github_output: None,
        }
    }

    fn release_pr_json(
        head_ref: &str,
        head_sha: &str,
        base_ref: &str,
        merged_at: Option<&str>,
        head_repo_id: Option<u64>,
        base_repo_id: u64,
    ) -> Value {
        let head_repo = match head_repo_id {
            Some(id) => json!({ "id": id }),
            None => Value::Null,
        };
        json!({
            "number": 42,
            "title": "Release demo",
            "body": "Notes",
            "html_url": "https://github.com/mgeisler/demo/pull/42",
            "state": "closed",
            "merged_at": merged_at,
            "merge_commit_sha": null,
            "head": { "ref": head_ref, "sha": head_sha, "repo": head_repo },
            "base": { "ref": base_ref, "sha": "base", "repo": { "id": base_repo_id } },
        })
    }

    #[cfg(unix)]
    #[test]
    fn publishes_initial_zero_tag_release_at_pr_head_sha() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_merged_release("0.2.0", &[], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let registry_url = spawn_sparse_registry("404 Not Found", "");

        let commit_pulls_path =
            format!("/repos/mgeisler/demo/commits/{}/pulls", test_repo.merge_sha);
        let gh = MultiRouteFakeGh::new(&[
            (
                "GET",
                &commit_pulls_path,
                0,
                json!([release_pr_json(
                    "release-0.2.0",
                    &test_repo.release_head_sha,
                    "main",
                    Some("2026-12-24T12:00:00Z"),
                    Some(1),
                    1,
                )]),
                "",
            ),
            (
                "GET",
                "/repos/mgeisler/demo/releases/tags/0.2.0",
                1,
                Value::Null,
                "gh: Not Found (HTTP 404)",
            ),
            (
                "POST",
                "/repos/mgeisler/demo/releases",
                0,
                json!({
                    "id": 99,
                    "tag_name": "0.2.0",
                    "name": "demo 0.2.0",
                    "html_url": "https://github.com/mgeisler/demo/releases/tag/0.2.0",
                    "prerelease": false,
                    "draft": false,
                }),
                "",
            ),
        ])?;

        let output_file = test_repo.work.join(".git/github_output");
        let mut opts = base_options(&test_repo.work, registry_url);
        opts.github_output = Some(output_file.clone());

        let outcome = run_with_cargo(&opts, &gh.client(), &fake_cargo)?;
        assert_eq!(
            outcome,
            PublishOutcome {
                published: true,
                crate_published: true,
                tag_created: true,
                release_created: true,
                version: Some(Version::new(0, 2, 0)),
                tag: Some(String::from("0.2.0")),
                release_url: Some(String::from(
                    "https://github.com/mgeisler/demo/releases/tag/0.2.0"
                )),
            }
        );

        // Checked out and tagged the exact PR head SHA, not the merge commit.
        assert_eq!(test_repo.git.head_sha()?, test_repo.release_head_sha);
        assert_eq!(
            git_in(&test_repo.remote, &["rev-parse", "refs/tags/0.2.0"]),
            test_repo.release_head_sha
        );

        let release_payload = gh.last_stdin_json()?;
        assert_eq!(release_payload["tag_name"], "0.2.0");
        assert_eq!(
            release_payload["target_commitish"],
            test_repo.release_head_sha
        );
        assert_eq!(release_payload["name"], "demo 0.2.0");
        assert_eq!(release_payload["body"], "- Shipped 0.2.0.");
        assert_eq!(release_payload["prerelease"], false);
        assert_eq!(release_payload["make_latest"], "true");

        let logged_cargo = fs::read_to_string(&cargo_log)?;
        assert!(logged_cargo.starts_with("crate-tok|publish --package demo --index sparse+"));

        let gh_out = fs::read_to_string(&output_file)?;
        assert!(gh_out.contains("published=true\n"));
        assert!(gh_out.contains("crate-published=true\n"));
        assert!(gh_out.contains("tag-created=true\n"));
        assert!(gh_out.contains("release-created=true\n"));
        assert!(gh_out.contains("version=0.2.0\n"));
        assert!(gh_out.contains("tag=0.2.0\n"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn guard_skips_unmerged_wrong_base_fork_deleted_fork_and_non_release_prs() -> anyhow::Result<()>
    {
        let test_repo = TestRepo::new_merged_release("0.2.0", &["0.1.0"], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let commit_pulls_path =
            format!("/repos/mgeisler/demo/commits/{}/pulls", test_repo.merge_sha);

        let rejected_cases = vec![
            // Unmerged PR
            release_pr_json(
                "release-0.2.0",
                &test_repo.release_head_sha,
                "main",
                None,
                Some(1),
                1,
            ),
            // Wrong base branch
            release_pr_json(
                "release-0.2.0",
                &test_repo.release_head_sha,
                "1.x",
                Some("2026-12-24T12:00:00Z"),
                Some(1),
                1,
            ),
            // Fork PR (different repo ID)
            release_pr_json(
                "release-0.2.0",
                &test_repo.release_head_sha,
                "main",
                Some("2026-12-24T12:00:00Z"),
                Some(2),
                1,
            ),
            // Deleted fork (null head.repo)
            release_pr_json(
                "release-0.2.0",
                &test_repo.release_head_sha,
                "main",
                Some("2026-12-24T12:00:00Z"),
                None,
                1,
            ),
            // Ordinary feature PR (not release-*)
            release_pr_json(
                "feat-bump",
                &test_repo.release_head_sha,
                "main",
                Some("2026-12-24T12:00:00Z"),
                Some(1),
                1,
            ),
        ];

        let gh = MultiRouteFakeGh::new(&[(
            "GET",
            &commit_pulls_path,
            0,
            Value::Array(rejected_cases),
            "",
        )])?;

        let opts = base_options(&test_repo.work, String::from("http://127.0.0.1:1"));
        let outcome = run_with_cargo(&opts, &gh.client(), &fake_cargo)?;
        assert_eq!(
            outcome,
            PublishOutcome {
                published: false,
                crate_published: false,
                tag_created: false,
                release_created: false,
                version: None,
                tag: None,
                release_url: None,
            }
        );
        assert!(!cargo_log.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn allow_fork_release_prs_permits_merged_fork_release_pr() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_merged_release("0.2.0", &["0.1.0"], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let registry_url = spawn_sparse_registry("404 Not Found", "");
        let commit_pulls_path =
            format!("/repos/mgeisler/demo/commits/{}/pulls", test_repo.merge_sha);

        let gh = MultiRouteFakeGh::new(&[
            (
                "GET",
                &commit_pulls_path,
                0,
                json!([release_pr_json(
                    "release-0.2.0",
                    &test_repo.release_head_sha,
                    "main",
                    Some("2026-12-24T12:00:00Z"),
                    Some(999),
                    1,
                )]),
                "",
            ),
            (
                "GET",
                "/repos/mgeisler/demo/releases/tags/0.2.0",
                1,
                Value::Null,
                "gh: Not Found (HTTP 404)",
            ),
            (
                "POST",
                "/repos/mgeisler/demo/releases",
                0,
                json!({
                    "id": 99,
                    "tag_name": "0.2.0",
                    "name": "demo 0.2.0",
                    "html_url": "https://github.com/mgeisler/demo/releases/tag/0.2.0",
                    "prerelease": false,
                    "draft": false,
                }),
                "",
            ),
        ])?;

        let mut opts = base_options(&test_repo.work, registry_url);
        opts.allow_fork_release_prs = true;

        let outcome = run_with_cargo(&opts, &gh.client(), &fake_cargo)?;
        assert!(outcome.published);
        assert!(outcome.crate_published);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fails_preflight_on_missing_changelog_before_cargo_publish() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_merged_release("0.2.0", &["0.1.0"], false)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let gh = MultiRouteFakeGh::new(&[])?;

        let mut opts = base_options(&test_repo.work, String::from("http://127.0.0.1:1"));
        opts.force = true;

        assert!(matches!(
            run_with_cargo(&opts, &gh.client(), &fake_cargo),
            Err(PublishError::Changelog(
                ChangelogError::VersionNotFound { .. }
            ))
        ));
        assert!(!cargo_log.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fails_on_tag_format_mismatch_and_tag_commit_mismatch() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_merged_release("0.2.0", &["v0.1.0"], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let gh = MultiRouteFakeGh::new(&[])?;

        let mut opts = base_options(&test_repo.work, String::from("http://127.0.0.1:1"));
        opts.force = true;
        assert!(matches!(
            run_with_cargo(&opts, &gh.client(), &fake_cargo),
            Err(PublishError::Version(
                VersionError::TagFormatMismatch { .. }
            ))
        ));

        // Now use matching v{version} template, but point v0.2.0 at
        // a different commit than HEAD.
        test_repo
            .git
            .create_and_push_tag("origin", "v0.2.0", &test_repo.release_head_sha)?;
        opts.tag_template = TagTemplate::new("v{version}")?;
        assert!(matches!(
            run_with_cargo(&opts, &gh.client(), &fake_cargo),
            Err(PublishError::TagCommitMismatch { tag, .. }) if tag == "v0.2.0"
        ));
        assert!(!cargo_log.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fails_loudly_on_out_of_sync_artifacts_without_registry_version() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_merged_release("0.2.0", &["0.1.0"], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;

        // Case 1: GitHub Release exists, tag absent, crate missing from registry.
        let registry_1 = spawn_sparse_registry("404 Not Found", "");
        let gh_release_only = MultiRouteFakeGh::new(&[(
            "GET",
            "/repos/mgeisler/demo/releases/tags/0.2.0",
            0,
            json!({
                "id": 99,
                "tag_name": "0.2.0",
                "name": "demo 0.2.0",
                "html_url": "https://github.com/mgeisler/demo/releases/tag/0.2.0",
                "prerelease": false,
                "draft": false,
            }),
            "",
        )])?;
        let mut opts = base_options(&test_repo.work, registry_1);
        opts.force = true;
        assert!(matches!(
            run_with_cargo(&opts, &gh_release_only.client(), &fake_cargo),
            Err(PublishError::OutOfSyncState {
                tag_exists: false,
                release_exists: true,
                ..
            })
        ));
        assert!(!cargo_log.exists());

        // Case 2: Git tag exists at HEAD, GitHub Release absent, crate missing from registry.
        test_repo
            .git
            .create_and_push_tag("origin", "0.2.0", &test_repo.merge_sha)?;
        let registry_2 = spawn_sparse_registry("404 Not Found", "");
        let gh_tag_only = MultiRouteFakeGh::new(&[(
            "GET",
            "/repos/mgeisler/demo/releases/tags/0.2.0",
            1,
            Value::Null,
            "gh: Not Found (HTTP 404)",
        )])?;
        opts.registry_url = registry_2;
        assert!(matches!(
            run_with_cargo(&opts, &gh_tag_only.client(), &fake_cargo),
            Err(PublishError::OutOfSyncState {
                tag_exists: true,
                release_exists: false,
                ..
            })
        ));
        assert!(!cargo_log.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reconciles_missing_tag_and_release_when_crate_already_in_registry_and_sets_backport_make_latest()
    -> anyhow::Result<()> {
        let test_repo = TestRepo::new_merged_release("1.2.1", &["1.2.0", "2.0.0"], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        let registry_url = spawn_sparse_registry("200 OK", r#"{"name":"demo","vers":"1.2.1"}"#);

        let gh = MultiRouteFakeGh::new(&[
            (
                "GET",
                "/repos/mgeisler/demo/releases/tags/1.2.1",
                1,
                Value::Null,
                "gh: Not Found (HTTP 404)",
            ),
            (
                "POST",
                "/repos/mgeisler/demo/releases",
                0,
                json!({
                    "id": 100,
                    "tag_name": "1.2.1",
                    "name": "demo 1.2.1",
                    "html_url": "https://github.com/mgeisler/demo/releases/tag/1.2.1",
                    "prerelease": false,
                    "draft": false,
                }),
                "",
            ),
        ])?;

        let mut opts = base_options(&test_repo.work, registry_url);
        opts.force = true;
        let outcome = run_with_cargo(&opts, &gh.client(), &fake_cargo)?;
        assert_eq!(
            outcome,
            PublishOutcome {
                published: true,
                crate_published: false,
                tag_created: true,
                release_created: true,
                version: Some(Version::new(1, 2, 1)),
                tag: Some(String::from("1.2.1")),
                release_url: Some(String::from(
                    "https://github.com/mgeisler/demo/releases/tag/1.2.1"
                )),
            }
        );
        // cargo publish was NOT invoked.
        assert!(!cargo_log.exists());

        // Backport 1.2.1 behind 2.0.0 must set make_latest = "false".
        let payload = gh.last_stdin_json()?;
        assert_eq!(payload["make_latest"], "false");

        // Re-running once all three exist is a clean idempotent no-op.
        let registry_noop = spawn_sparse_registry("200 OK", r#"{"name":"demo","vers":"1.2.1"}"#);
        let gh_noop = MultiRouteFakeGh::new(&[(
            "GET",
            "/repos/mgeisler/demo/releases/tags/1.2.1",
            0,
            json!({
                "id": 100,
                "tag_name": "1.2.1",
                "name": "demo 1.2.1",
                "html_url": "https://github.com/mgeisler/demo/releases/tag/1.2.1",
                "prerelease": false,
                "draft": false,
            }),
            "",
        )])?;
        opts.registry_url = registry_noop;
        let noop_outcome = run_with_cargo(&opts, &gh_noop.client(), &fake_cargo)?;
        assert_eq!(
            noop_outcome,
            PublishOutcome {
                published: false,
                crate_published: false,
                tag_created: false,
                release_created: false,
                version: Some(Version::new(1, 2, 1)),
                tag: Some(String::from("1.2.1")),
                release_url: Some(String::from(
                    "https://github.com/mgeisler/demo/releases/tag/1.2.1"
                )),
            }
        );
        assert_eq!(
            gh_noop.calls()?,
            vec!["GET /repos/mgeisler/demo/releases/tags/1.2.1"]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reconciles_missing_release_when_registry_and_tag_exist_for_prerelease() -> anyhow::Result<()>
    {
        let test_repo = TestRepo::new_merged_release("2.0.0-rc.1", &["1.0.0"], true)?;
        let cargo_log = test_repo.work.join(".git/cargo.log");
        let fake_cargo = write_fake_cargo(test_repo.work.join(".git").as_path(), 0, &cargo_log)?;
        test_repo
            .git
            .create_and_push_tag("origin", "2.0.0-rc.1", &test_repo.merge_sha)?;
        let registry_url =
            spawn_sparse_registry("200 OK", r#"{"name":"demo","vers":"2.0.0-rc.1"}"#);

        let gh = MultiRouteFakeGh::new(&[
            (
                "GET",
                "/repos/mgeisler/demo/releases/tags/2.0.0-rc.1",
                1,
                Value::Null,
                "gh: Not Found (HTTP 404)",
            ),
            (
                "POST",
                "/repos/mgeisler/demo/releases",
                0,
                json!({
                    "id": 101,
                    "tag_name": "2.0.0-rc.1",
                    "name": "demo 2.0.0-rc.1",
                    "html_url": "https://github.com/mgeisler/demo/releases/tag/2.0.0-rc.1",
                    "prerelease": true,
                    "draft": false,
                }),
                "",
            ),
        ])?;

        let mut opts = base_options(&test_repo.work, registry_url);
        opts.force = true;
        let outcome = run_with_cargo(&opts, &gh.client(), &fake_cargo)?;
        assert_eq!(
            outcome,
            PublishOutcome {
                published: true,
                crate_published: false,
                tag_created: false,
                release_created: true,
                version: Some(Version::parse("2.0.0-rc.1")?),
                tag: Some(String::from("2.0.0-rc.1")),
                release_url: Some(String::from(
                    "https://github.com/mgeisler/demo/releases/tag/2.0.0-rc.1"
                )),
            }
        );
        assert!(!cargo_log.exists());

        let payload = gh.last_stdin_json()?;
        assert_eq!(payload["prerelease"], true);
        assert_eq!(payload["make_latest"], "false");
        Ok(())
    }
}
