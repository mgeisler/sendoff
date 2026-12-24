//! `sendoff prepare` workflow orchestration.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use semver::Version;
use thiserror::Error;

use crate::changelog::{self, ChangelogError, PullRequestEntry};
use crate::git::{GitError, GitRepo};
use crate::github::{GitHubClient, GitHubError, PullRequest, RepoId};
use crate::rust::{RustError, RustProject, registry, semver_checks};
use crate::version::{self, BumpLevel, TagTemplate, VersionError, VersionTarget};

/// Error returned by `prepare`.
#[derive(Debug, Error)]
pub enum PrepareError {
    /// Repository slug could not be determined from CLI, env, or
    /// `origin` remote.
    #[error(
        "could not determine GitHub repository; pass --repo owner/name or set GITHUB_REPOSITORY"
    )]
    MissingRepository,
    /// `HEAD` is detached and no explicit version target was given.
    #[error("HEAD is detached; pass an explicit version target or check out a release-* branch")]
    DetachedHeadWithoutTarget,
    /// Neither `--git-name`/`--git-email`, `--actor`, nor local Git
    /// identity is configured.
    #[error("Git author identity is not configured; pass --actor or --git-name and --git-email")]
    MissingGitIdentity,
    /// Generic mode (`--ecosystem none`) requires an existing matching
    /// version tag when no prior version is known.
    #[error("no existing version tag matching tag-template {0:?} found in repository")]
    NoExistingVersionTag(String),
    /// Target release tag already exists in Git.
    #[error("release tag {0:?} already exists")]
    TagAlreadyExists(String),
    /// Target version already exists in the package registry.
    #[error("version {version} of {name} is already published in registry")]
    VersionAlreadyPublished {
        /// Crate or package name.
        name: String,
        /// Version already present in the registry.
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
pub struct PrepareOptions {
    /// Repository working tree path.
    pub repo_root: PathBuf,
    /// Explicit release target (`1.2.3`, `patch`, `minor`, `major`,
    /// `next`), or `None` to infer from `release-*`.
    pub target: Option<VersionTarget>,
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
    /// Optional release date override (`YYYY-MM-DD`).
    pub date: Option<String>,
    /// Registry base URL for checking existing crate versions.
    pub registry_url: String,
    /// Whether to update `README.md` dependency snippets and
    /// `docs.rs` URLs.
    pub update_readme: bool,
    /// GitHub actor login used to resolve Git commit authorship.
    pub actor: Option<String>,
    /// Explicit Git `user.name` override.
    pub git_name: Option<String>,
    /// Explicit Git `user.email` override.
    pub git_email: Option<String>,
    /// Optional `$GITHUB_OUTPUT` file path to append outputs to.
    pub github_output: Option<PathBuf>,
}

/// Result produced by [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareOutcome {
    /// `true` when a new release was prepared; `false` for a no-op or
    /// stabilization PR append.
    pub prepared: bool,
    /// Package or repository name.
    pub name: String,
    /// Version prior to `prepare`.
    pub old_version: Version,
    /// Target version after `prepare`.
    pub new_version: Version,
    /// Extracted changelog body when `prepared` is `true`.
    pub changelog: Option<String>,
}

impl fmt::Display for PrepareOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prepared {
            write!(
                f,
                "Prepared {} {} -> {}",
                self.name, self.old_version, self.new_version
            )
        } else {
            write!(
                f,
                "No release changes prepared for {} ({})",
                self.name, self.new_version
            )
        }
    }
}

enum ResolvedProject {
    Rust(RustProject),
    Generic { name: String, old_version: Version },
}

impl ResolvedProject {
    fn name(&self) -> &str {
        match self {
            Self::Rust(project) => &project.package().name,
            Self::Generic { name, .. } => name,
        }
    }

    fn old_version(&self) -> &Version {
        match self {
            Self::Rust(project) => &project.package().version,
            Self::Generic { old_version, .. } => old_version,
        }
    }
}

/// Execute `sendoff prepare` against `options` using `github`.
pub fn run(
    options: &PrepareOptions,
    github: &GitHubClient,
) -> Result<PrepareOutcome, PrepareError> {
    let git = GitRepo::open(&options.repo_root)?;
    let repo = resolve_repo_id(options.repo.as_ref(), &git)?;

    configure_git_identity(
        &git,
        github,
        options.actor.as_deref(),
        options.git_name.as_deref(),
        options.git_email.as_deref(),
    )?;

    let tags = git.list_tags()?;
    let project = discover_project(options, &git, &repo, &tags)?;
    let name = String::from(project.name());
    let old_version = project.old_version().clone();

    let current_branch = git.current_branch()?;
    let target = match &options.target {
        Some(target) => target.clone(),
        None => {
            let branch = current_branch
                .as_deref()
                .ok_or(PrepareError::DetachedHeadWithoutTarget)?;
            VersionTarget::from_release_branch(branch)?
        }
    };

    let next_bump = if matches!(target, VersionTarget::Bump(BumpLevel::Next)) {
        let old_tag = version::find_tag(&options.tag_template, &name, &old_version, &tags)?;
        match &project {
            ResolvedProject::Rust(_) => {
                match semver_checks::run(git.root(), &name, Some(&old_tag), Some(&old_version))? {
                    semver_checks::Outcome::Compatible => Some(BumpLevel::Patch),
                    semver_checks::Outcome::Breaking => {
                        Some(version::breaking_bump_level(&old_version))
                    }
                }
            }
            ResolvedProject::Generic { .. } => Some(BumpLevel::Patch),
        }
    } else {
        None
    };

    let new_version = target.resolve(&old_version, next_bump);
    if old_version == new_version {
        return handle_existing_version(
            options,
            &git,
            github,
            &repo,
            current_branch,
            &name,
            &old_version,
        );
    }

    let old_tag = version::find_tag(&options.tag_template, &name, &old_version, &tags)?;
    let new_tag = options.tag_template.render(&name, &new_version);
    if git.tag_commit(&new_tag)?.is_some() {
        return Err(PrepareError::TagAlreadyExists(new_tag));
    }

    if matches!(project, ResolvedProject::Rust(_))
        && registry::version_exists(&options.registry_url, &name, &new_version)?
    {
        return Err(PrepareError::VersionAlreadyPublished {
            name,
            version: new_version,
        });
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

    let on_release_branch = current_branch
        .as_deref()
        .is_some_and(|branch| branch.starts_with("release-"));
    if !on_release_branch {
        let release_branch = format!("release-{new_version}");
        git.create_branch(&release_branch, None)?;
    }

    let prs = collect_merged_prs(&git, github, &repo, &base_branch, &old_tag)?;
    let draft_body = changelog::format_draft_body(&prs);
    let date = match &options.date {
        Some(date) => date.clone(),
        None => utc_today_iso_date(),
    };

    let changelog_abs = git.root().join(&options.changelog_file);
    let existing_changelog = read_file(&changelog_abs)?;
    let updated_changelog = changelog::update(
        &existing_changelog,
        &new_version.to_string(),
        Some(&date),
        &draft_body,
        &options.changelog_heading_level,
    )?;
    write_file(&changelog_abs, &updated_changelog)?;
    git.stage_and_commit(
        &[options.changelog_file.as_path()],
        &format!("Update changelog for version {new_version}"),
    )?;

    if let ResolvedProject::Rust(rust_project) = &project {
        let lockfile_tracked = git.is_tracked(Path::new("Cargo.lock"))?;
        let modified =
            rust_project.bump_version(&new_version, lockfile_tracked, options.update_readme)?;
        let mut refs = Vec::with_capacity(modified.len());
        for path in &modified {
            refs.push(path.as_path());
        }
        git.stage_and_commit(&refs, &format!("Bump version to {new_version}"))?;
    }

    let extracted = changelog::extract(
        &updated_changelog,
        &new_version.to_string(),
        &options.changelog_heading_level,
    )?;

    let outcome = PrepareOutcome {
        prepared: true,
        name,
        old_version,
        new_version,
        changelog: Some(extracted),
    };
    write_github_output(options.github_output.as_deref(), &outcome)?;
    Ok(outcome)
}

fn handle_existing_version(
    options: &PrepareOptions,
    git: &GitRepo,
    github: &GitHubClient,
    repo: &RepoId,
    current_branch: Option<String>,
    name: &str,
    version: &Version,
) -> Result<PrepareOutcome, PrepareError> {
    if let Some(branch) = current_branch.as_deref() {
        if branch.starts_with("release-") {
            let head_sha = git.head_sha()?;
            let pulls = github.list_commit_pulls(repo, &head_sha)?;
            if let Some(pr) = find_merged_pr_for_branch(&pulls, branch) {
                let entry = changelog::format_pr_entry(&PullRequestEntry {
                    number: pr.number,
                    url: pr.html_url.clone(),
                    title: pr.title.clone(),
                });
                let changelog_abs = git.root().join(&options.changelog_file);
                let existing = read_file(&changelog_abs)?;
                let updated = changelog::append_to_version(
                    &existing,
                    &version.to_string(),
                    &entry,
                    &options.changelog_heading_level,
                )?;
                write_file(&changelog_abs, &updated)?;
                git.stage_and_commit(
                    &[options.changelog_file.as_path()],
                    &format!("Update changelog for #{}", pr.number),
                )?;
            }
        }
    }

    let outcome = PrepareOutcome {
        prepared: false,
        name: String::from(name),
        old_version: version.clone(),
        new_version: version.clone(),
        changelog: None,
    };
    write_github_output(options.github_output.as_deref(), &outcome)?;
    Ok(outcome)
}

fn find_merged_pr_for_branch<'a>(
    pulls: &'a [PullRequest],
    branch: &str,
) -> Option<&'a PullRequest> {
    pulls
        .iter()
        .find(|pr| pr.merged_at.is_some() && pr.base.ref_name == branch)
}

fn collect_merged_prs(
    git: &GitRepo,
    github: &GitHubClient,
    repo: &RepoId,
    base_branch: &str,
    old_tag: &str,
) -> Result<Vec<PullRequestEntry>, PrepareError> {
    let mb = git.merge_base(old_tag, "HEAD")?;
    let merged_after_iso = git.commit_timestamp_iso(&mb)?;
    let items = github.search_merged_prs(repo, base_branch, &merged_after_iso)?;

    let mut entries = Vec::new();
    for item in items {
        let pr = github.get_pull_request(repo, item.number)?;
        if pr.head.ref_name.starts_with("release-") {
            continue;
        }
        if let Some(merge_sha) = &pr.merge_commit_sha {
            if matches!(git.is_ancestor(merge_sha, old_tag), Ok(true)) {
                continue;
            }
        }
        entries.push(PullRequestEntry {
            number: pr.number,
            url: pr.html_url,
            title: pr.title,
        });
    }
    Ok(entries)
}

fn discover_project(
    options: &PrepareOptions,
    git: &GitRepo,
    repo: &RepoId,
    tags: &[String],
) -> Result<ResolvedProject, PrepareError> {
    if git.root().join("Cargo.toml").is_file() {
        let project = RustProject::discover(git.root(), options.package.as_deref())?;
        return Ok(ResolvedProject::Rust(project));
    }

    let name = match &options.package {
        Some(package) => package.clone(),
        None => repo.name.clone(),
    };
    let mut best_version: Option<Version> = None;
    for tag in tags {
        if let Some(parsed) = options.tag_template.parse_version(&name, tag) {
            match &best_version {
                None => best_version = Some(parsed),
                Some(current) if &parsed > current => best_version = Some(parsed),
                Some(_) => {}
            }
        }
    }
    let Some(old_version) = best_version else {
        return Err(PrepareError::NoExistingVersionTag(String::from(
            options.tag_template.as_str(),
        )));
    };
    Ok(ResolvedProject::Generic { name, old_version })
}

fn resolve_repo_id(explicit: Option<&RepoId>, git: &GitRepo) -> Result<RepoId, PrepareError> {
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
    Err(PrepareError::MissingRepository)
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

fn configure_git_identity(
    git: &GitRepo,
    github: &GitHubClient,
    actor: Option<&str>,
    git_name: Option<&str>,
    git_email: Option<&str>,
) -> Result<(), PrepareError> {
    if let (Some(name), Some(email)) = (git_name, git_email) {
        git.configure_identity(name, email)?;
        return Ok(());
    }

    let resolved_actor = match actor {
        Some(a) if !a.trim().is_empty() => Some(String::from(a.trim())),
        _ => std::env::var("GITHUB_ACTOR")
            .ok()
            .filter(|a| !a.trim().is_empty()),
    };

    if let Some(login) = resolved_actor {
        let user = github.get_user(&login)?;
        let (default_name, default_email) = user.git_identity();
        let name = git_name.unwrap_or(&default_name);
        let email = git_email.unwrap_or(&default_email);
        git.configure_identity(name, email)?;
        return Ok(());
    }

    if git.has_identity()? {
        return Ok(());
    }

    Err(PrepareError::MissingGitIdentity)
}

fn read_file(path: &Path) -> Result<String, PrepareError> {
    fs::read_to_string(path).map_err(|source| PrepareError::FileIo {
        path: path.to_path_buf(),
        source,
    })
}

fn write_file(path: &Path, content: &str) -> Result<(), PrepareError> {
    fs::write(path, content).map_err(|source| PrepareError::FileIo {
        path: path.to_path_buf(),
        source,
    })
}

fn write_github_output(path: Option<&Path>, outcome: &PrepareOutcome) -> Result<(), PrepareError> {
    let Some(output_path) = path else {
        return Ok(());
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(output_path)
        .map_err(|source| PrepareError::FileIo {
            path: output_path.to_path_buf(),
            source,
        })?;

    write_kv(
        &mut file,
        "prepared",
        &outcome.prepared.to_string(),
        output_path,
    )?;
    write_kv(&mut file, "name", &outcome.name, output_path)?;
    write_kv(
        &mut file,
        "old-version",
        &outcome.old_version.to_string(),
        output_path,
    )?;
    write_kv(
        &mut file,
        "new-version",
        &outcome.new_version.to_string(),
        output_path,
    )?;
    if let Some(changelog) = &outcome.changelog {
        write_kv(&mut file, "changelog", changelog, output_path)?;
    }
    Ok(())
}

fn write_kv(file: &mut fs::File, key: &str, value: &str, path: &Path) -> Result<(), PrepareError> {
    let result = if value.contains('\n') {
        let delimiter = unique_delimiter(value);
        writeln!(file, "{key}<<{delimiter}\n{value}\n{delimiter}")
    } else {
        writeln!(file, "{key}={value}")
    };
    result.map_err(|source| PrepareError::FileIo {
        path: path.to_path_buf(),
        source,
    })
}

fn unique_delimiter(value: &str) -> String {
    let mut delimiter = String::from("SENDOFF_EOF");
    while value.contains(&delimiter) {
        delimiter.push('_');
    }
    delimiter
}

fn utc_today_iso_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

// Howard Hinnant's Euclidean civil-from-days conversion (days since
// 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::thread;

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

    fn spawn_sparse_index_server(status_line: &str, body: &str) -> String {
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
    }

    #[cfg(unix)]
    impl MultiRouteFakeGh {
        fn new(routes: &[(&str, serde_json::Value)]) -> anyhow::Result<Self> {
            let dir = TempDir::new()?;
            let mut case_arms = String::new();
            for (idx, (pattern, body)) in routes.iter().enumerate() {
                let fixture = dir.path().join(format!("route-{idx}.json"));
                fs::write(&fixture, body.to_string())?;
                case_arms.push_str(&format!("    {pattern}) cat '{}' ;;\n", fixture.display()));
            }
            let bin = dir.path().join("fake-gh");
            let script = format!(
                "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n{case_arms}    *) echo \"HTTP 404 Not Found: $last\" >&2; exit 1 ;;\nesac\n"
            );
            let status = Command::new("sh")
                .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "--"])
                .arg(&bin)
                .arg(&script)
                .status()?;
            assert!(status.success());
            Ok(Self { _dir: dir, bin })
        }

        fn client(&self) -> GitHubClient {
            GitHubClient::with_gh_bin(&self.bin, Some(String::from("tok")))
        }
    }

    struct TestRepo {
        _root: TempDir,
        work: PathBuf,
        git: GitRepo,
    }

    impl TestRepo {
        fn new_rust_crate(name: &str, version: &str) -> anyhow::Result<Self> {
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
            git.configure_identity("Setup", "setup@example.com")?;

            fs::create_dir_all(work.join("src"))?;
            fs::write(
                work.join("Cargo.toml"),
                textwrap::dedent(&format!(
                    r#"
                    [package]
                    name = "{name}"
                    version = "{version}"
                    edition = "2021"
                    "#,
                )),
            )?;
            fs::write(work.join("src/lib.rs"), "")?;
            fs::write(
                work.join("README.md"),
                textwrap::dedent(&format!(
                    r#"
                    # {name}

                    ```toml
                    [dependencies]
                    {name} = "{version}"
                    ```
                    "#,
                )),
            )?;
            fs::write(
                work.join("CHANGELOG.md"),
                textwrap::dedent(&format!(
                    r#"
                    # Changelog

                    ## Version {version} (2026-10-01)

                    - Initial release.
                    "#,
                )),
            )?;
            let status = Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(&work)
                .status()?;
            assert!(status.success());

            git.stage_and_commit(
                &[
                    Path::new("Cargo.toml"),
                    Path::new("Cargo.lock"),
                    Path::new("src/lib.rs"),
                    Path::new("README.md"),
                    Path::new("CHANGELOG.md"),
                ],
                "Initial release",
            )?;
            git_in(&work, &["branch", "-M", "main"]);
            git.push_branch("origin", "main")?;
            git_in(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            git.create_and_push_tag("origin", version, &git.head_sha()?)?;

            Ok(Self {
                _root: root,
                work,
                git,
            })
        }
    }

    fn base_options(repo_root: &Path, registry_url: String) -> PrepareOptions {
        PrepareOptions {
            repo_root: repo_root.to_path_buf(),
            target: None,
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
            date: Some(String::from("2026-11-22")),
            registry_url,
            update_readme: true,
            actor: Some(String::from("alice")),
            git_name: None,
            git_email: None,
            github_output: None,
        }
    }

    #[test]
    fn parses_github_remote_urls() {
        assert_eq!(
            parse_github_remote_url("https://github.com/mgeisler/sendoff.git"),
            Some(RepoId {
                owner: String::from("mgeisler"),
                name: String::from("sendoff"),
            })
        );
        assert_eq!(
            parse_github_remote_url("git@github.com:mgeisler/sendoff.git"),
            Some(RepoId {
                owner: String::from("mgeisler"),
                name: String::from("sendoff"),
            })
        );
        assert_eq!(parse_github_remote_url("/tmp/local-remote.git"), None);
    }

    #[test]
    fn converts_epoch_days_to_utc_date() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_779), (2026, 11, 22));
    }

    #[cfg(unix)]
    #[test]
    fn prepare_drafts_changelog_bumps_version_and_writes_github_output() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_rust_crate("demo", "0.1.0")?;
        let old_sha = test_repo.git.head_sha()?;

        // Add a post-release feature commit on main, then create release-minor.
        fs::write(test_repo.work.join("src/lib.rs"), "pub fn hi() {}\n")?;
        test_repo
            .git
            .stage_and_commit(&[Path::new("src/lib.rs")], "Add hi")?;
        test_repo.git.push_branch("origin", "main")?;
        let feature_sha = test_repo.git.head_sha()?;
        test_repo.git.create_branch("release-minor", None)?;

        let gh = MultiRouteFakeGh::new(&[
            (
                "/users/alice",
                json!({
                    "id": 7,
                    "login": "alice",
                    "name": "Alice",
                    "email": null,
                }),
            ),
            (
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
                "/search/issues",
                json!([
                    {
                        "items": [
                            {
                                "number": 1,
                                "title": "Old release PR",
                                "html_url": "https://github.com/mgeisler/demo/pull/1",
                            },
                            {
                                "number": 2,
                                "title": "Release 0.1.0",
                                "html_url": "https://github.com/mgeisler/demo/pull/2",
                            },
                            {
                                "number": 3,
                                "title": "Add hi function",
                                "html_url": "https://github.com/mgeisler/demo/pull/3",
                            }
                        ]
                    }
                ]),
            ),
            (
                "/repos/mgeisler/demo/pulls/1",
                json!({
                    "number": 1,
                    "title": "Old PR",
                    "body": null,
                    "html_url": "https://github.com/mgeisler/demo/pull/1",
                    "state": "closed",
                    "merged_at": "2026-09-30T00:00:00Z",
                    "merge_commit_sha": old_sha,
                    "head": { "ref": "old-feature", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
            (
                "/repos/mgeisler/demo/pulls/2",
                json!({
                    "number": 2,
                    "title": "Release 0.1.0",
                    "body": null,
                    "html_url": "https://github.com/mgeisler/demo/pull/2",
                    "state": "closed",
                    "merged_at": "2026-10-01T00:00:00Z",
                    "merge_commit_sha": feature_sha,
                    "head": { "ref": "release-0.1.0", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
            (
                "/repos/mgeisler/demo/pulls/3",
                json!({
                    "number": 3,
                    "title": "Add hi function",
                    "body": null,
                    "html_url": "https://github.com/mgeisler/demo/pull/3",
                    "state": "closed",
                    "merged_at": "2026-11-20T00:00:00Z",
                    "merge_commit_sha": feature_sha,
                    "head": { "ref": "hi", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
        ])?;

        let output_file = test_repo.work.join(".git/github_output");
        let mut opts = base_options(
            &test_repo.work,
            spawn_sparse_index_server("404 Not Found", ""),
        );
        opts.github_output = Some(output_file.clone());

        let outcome = run(&opts, &gh.client())?;
        assert_eq!(
            outcome,
            PrepareOutcome {
                prepared: true,
                name: String::from("demo"),
                old_version: Version::new(0, 1, 0),
                new_version: Version::new(0, 2, 0),
                changelog: Some(String::from(
                    "- [#3](https://github.com/mgeisler/demo/pull/3): Add hi function"
                )),
            }
        );

        let log = git_in(&test_repo.work, &["log", "-n", "2", "--format=%s"]);
        assert_eq!(
            log,
            "Bump version to 0.2.0\nUpdate changelog for version 0.2.0"
        );
        let author = git_in(&test_repo.work, &["log", "-n", "1", "--format=%an <%ae>"]);
        assert_eq!(author, "Alice <7+alice@users.noreply.github.com>");

        let cargo_toml = fs::read_to_string(test_repo.work.join("Cargo.toml"))?;
        assert!(cargo_toml.contains(r#"version = "0.2.0""#));
        let cargo_lock = fs::read_to_string(test_repo.work.join("Cargo.lock"))?;
        assert!(cargo_lock.contains(r#"version = "0.2.0""#));
        let readme = fs::read_to_string(test_repo.work.join("README.md"))?;
        assert!(readme.contains(r#"demo = "0.2.0""#));

        let gh_out = fs::read_to_string(&output_file)?;
        assert!(gh_out.contains("prepared=true\n"));
        assert!(gh_out.contains("name=demo\n"));
        assert!(gh_out.contains("old-version=0.1.0\n"));
        assert!(gh_out.contains("new-version=0.2.0\n"));
        assert!(gh_out.contains(
            "changelog=- [#3](https://github.com/mgeisler/demo/pull/3): Add hi function\n"
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prepare_appends_stabilization_pr_and_skips_direct_maintainer_push() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_rust_crate("demo", "0.2.0")?;
        test_repo.git.create_branch("release-0.2.0", None)?;

        // Direct maintainer push (no associated merged PR into release-0.2.0).
        fs::write(test_repo.work.join("src/lib.rs"), "// curated\n")?;
        test_repo
            .git
            .stage_and_commit(&[Path::new("src/lib.rs")], "Curate release")?;
        let direct_sha = test_repo.git.head_sha()?;

        let gh_direct = MultiRouteFakeGh::new(&[
            (
                "/users/alice",
                json!({ "id": 7, "login": "alice", "name": "Alice", "email": null }),
            ),
            (
                &format!("/repos/mgeisler/demo/commits/{direct_sha}/pulls"),
                json!([]),
            ),
        ])?;

        let opts = base_options(
            &test_repo.work,
            spawn_sparse_index_server("404 Not Found", ""),
        );
        let direct_outcome = run(&opts, &gh_direct.client())?;
        assert_eq!(
            direct_outcome,
            PrepareOutcome {
                prepared: false,
                name: String::from("demo"),
                old_version: Version::new(0, 2, 0),
                new_version: Version::new(0, 2, 0),
                changelog: None,
            }
        );
        assert_eq!(
            git_in(&test_repo.work, &["log", "-n", "1", "--format=%s"]),
            "Curate release"
        );

        // Stabilization PR merged into release-0.2.0.
        fs::write(test_repo.work.join("src/lib.rs"), "// fix\n")?;
        test_repo
            .git
            .stage_and_commit(&[Path::new("src/lib.rs")], "Merge PR #9")?;
        let pr_sha = test_repo.git.head_sha()?;

        let gh_stab = MultiRouteFakeGh::new(&[
            (
                "/users/alice",
                json!({ "id": 7, "login": "alice", "name": "Alice", "email": null }),
            ),
            (
                &format!("/repos/mgeisler/demo/commits/{pr_sha}/pulls"),
                json!([{
                    "number": 9,
                    "title": "Fix edge case",
                    "body": null,
                    "html_url": "https://github.com/mgeisler/demo/pull/9",
                    "state": "closed",
                    "merged_at": "2026-11-21T00:00:00Z",
                    "merge_commit_sha": pr_sha,
                    "head": { "ref": "fix-edge", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "release-0.2.0", "sha": "def", "repo": { "id": 1 } },
                }]),
            ),
        ])?;

        let stab_outcome = run(&opts, &gh_stab.client())?;
        assert!(!stab_outcome.prepared);
        assert_eq!(
            git_in(&test_repo.work, &["log", "-n", "1", "--format=%s"]),
            "Update changelog for #9"
        );
        let changelog = fs::read_to_string(test_repo.work.join("CHANGELOG.md"))?;
        assert!(
            changelog.contains("- [#9](https://github.com/mgeisler/demo/pull/9): Fix edge case")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prepare_fails_closed_when_tag_or_registry_version_already_exists() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_rust_crate("demo", "0.1.0")?;
        test_repo.git.create_branch("release-0.2.0", None)?;

        let gh = MultiRouteFakeGh::new(&[(
            "/users/alice",
            json!({ "id": 7, "login": "alice", "name": "Alice", "email": null }),
        )])?;

        // Registry already has 0.2.0.
        let opts = base_options(
            &test_repo.work,
            spawn_sparse_index_server("200 OK", r#"{"name":"demo","vers":"0.2.0"}"#),
        );
        assert!(matches!(
            run(&opts, &gh.client()),
            Err(PrepareError::VersionAlreadyPublished { .. })
        ));

        // Git tag 0.2.0 already exists.
        let head = test_repo.git.head_sha()?;
        test_repo
            .git
            .create_and_push_tag("origin", "0.2.0", &head)?;
        let opts_tag = base_options(
            &test_repo.work,
            spawn_sparse_index_server("404 Not Found", ""),
        );
        assert!(matches!(
            run(&opts_tag, &gh.client()),
            Err(PrepareError::TagAlreadyExists(tag)) if tag == "0.2.0"
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prepare_creates_release_branch_on_dispatch_writes_multiline_output_and_respects_no_readme()
    -> anyhow::Result<()> {
        let test_repo = TestRepo::new_rust_crate("demo", "0.1.0")?;
        fs::write(test_repo.work.join("src/lib.rs"), "pub fn a() {}\n")?;
        test_repo
            .git
            .stage_and_commit(&[Path::new("src/lib.rs")], "Add a")?;
        let sha_a = test_repo.git.head_sha()?;

        fs::write(test_repo.work.join("src/lib.rs"), "pub fn b() {}\n")?;
        test_repo
            .git
            .stage_and_commit(&[Path::new("src/lib.rs")], "Add b")?;
        let sha_b = test_repo.git.head_sha()?;
        test_repo.git.push_branch("origin", "main")?;

        let gh = MultiRouteFakeGh::new(&[
            (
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
                "/search/issues",
                json!([{
                    "items": [
                        {
                            "number": 10,
                            "title": "Add a",
                            "html_url": "https://github.com/mgeisler/demo/pull/10",
                        },
                        {
                            "number": 11,
                            "title": "Add b",
                            "html_url": "https://github.com/mgeisler/demo/pull/11",
                        }
                    ]
                }]),
            ),
            (
                "/repos/mgeisler/demo/pulls/10",
                json!({
                    "number": 10,
                    "title": "Add a",
                    "body": null,
                    "html_url": "https://github.com/mgeisler/demo/pull/10",
                    "state": "closed",
                    "merged_at": "2026-11-10T00:00:00Z",
                    "merge_commit_sha": sha_a,
                    "head": { "ref": "feat-a", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
            (
                "/repos/mgeisler/demo/pulls/11",
                json!({
                    "number": 11,
                    "title": "Add b",
                    "body": null,
                    "html_url": "https://github.com/mgeisler/demo/pull/11",
                    "state": "closed",
                    "merged_at": "2026-11-11T00:00:00Z",
                    "merge_commit_sha": sha_b,
                    "head": { "ref": "feat-b", "sha": "abc", "repo": { "id": 1 } },
                    "base": { "ref": "main", "sha": "def", "repo": { "id": 1 } },
                }),
            ),
        ])?;

        let output_file = test_repo.work.join(".git/github_output");
        let mut opts = base_options(
            &test_repo.work,
            spawn_sparse_index_server("404 Not Found", ""),
        );
        opts.target = Some(VersionTarget::Bump(BumpLevel::Patch));
        opts.dispatch_branch = Some(String::from("main"));
        opts.update_readme = false;
        opts.actor = None;
        opts.git_name = Some(String::from("Release Bot"));
        opts.git_email = Some(String::from("bot@example.com"));
        opts.github_output = Some(output_file.clone());

        let outcome = run(&opts, &gh.client())?;
        assert!(outcome.prepared);
        assert_eq!(outcome.new_version, Version::new(0, 1, 1));
        assert_eq!(
            test_repo.git.current_branch()?.as_deref(),
            Some("release-0.1.1")
        );

        let readme = fs::read_to_string(test_repo.work.join("README.md"))?;
        assert!(readme.contains(r#"demo = "0.1.0""#));
        let author = git_in(&test_repo.work, &["log", "-n", "1", "--format=%an <%ae>"]);
        assert_eq!(author, "Release Bot <bot@example.com>");

        let gh_out = fs::read_to_string(&output_file)?;
        assert!(gh_out.contains(
            "changelog<<SENDOFF_EOF\n\
             - [#10](https://github.com/mgeisler/demo/pull/10): Add a\n\
             - [#11](https://github.com/mgeisler/demo/pull/11): Add b\n\
             SENDOFF_EOF\n"
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prepare_fails_with_hint_when_old_tag_uses_different_template() -> anyhow::Result<()> {
        let test_repo = TestRepo::new_rust_crate("demo", "0.1.0")?;
        let head = test_repo.git.head_sha()?;
        git_in(&test_repo.work, &["tag", "-d", "0.1.0"]);
        test_repo
            .git
            .create_and_push_tag("origin", "v0.1.0", &head)?;
        test_repo.git.create_branch("release-minor", None)?;

        let gh = MultiRouteFakeGh::new(&[(
            "/users/alice",
            json!({ "id": 7, "login": "alice", "name": "Alice", "email": null }),
        )])?;
        let opts = base_options(
            &test_repo.work,
            spawn_sparse_index_server("404 Not Found", ""),
        );
        let err = run(&opts, &gh.client()).expect_err("missing 0.1.0 tag should fail");
        assert!(matches!(
            err,
            PrepareError::Version(VersionError::MissingTag {
                expected,
                hint: Some(hint),
            }) if expected == "0.1.0" && hint.contains("v{version}")
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prepare_supports_generic_mode_and_custom_tag_template() -> anyhow::Result<()> {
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
        git.configure_identity("Setup", "setup@example.com")?;
        fs::write(
            work.join("CHANGELOG.md"),
            "# Changelog\n\n## Version 1.0.0 (2026-10-01)\n\n- First.\n",
        )?;
        git.stage_and_commit(&[Path::new("CHANGELOG.md")], "Initial")?;
        git_in(&work, &["branch", "-M", "main"]);
        git.push_branch("origin", "main")?;
        git_in(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git.create_and_push_tag("origin", "v1.0.0", &git.head_sha()?)?;
        git.create_branch("release-minor", None)?;

        let gh = MultiRouteFakeGh::new(&[
            (
                "/users/alice",
                json!({ "id": 7, "login": "alice", "name": "Alice", "email": null }),
            ),
            (
                "/repos/mgeisler/docs-only",
                json!({
                    "id": 2,
                    "name": "docs-only",
                    "full_name": "mgeisler/docs-only",
                    "default_branch": "main",
                    "html_url": "https://github.com/mgeisler/docs-only",
                }),
            ),
            ("/search/issues", json!([{ "items": [] }])),
        ])?;

        let mut opts = base_options(&work, String::from("https://crates.io"));
        opts.repo = Some(RepoId {
            owner: String::from("mgeisler"),
            name: String::from("docs-only"),
        });
        opts.tag_template = TagTemplate::new("v{version}")?;

        let outcome = run(&opts, &gh.client())?;
        assert_eq!(
            outcome,
            PrepareOutcome {
                prepared: true,
                name: String::from("docs-only"),
                old_version: Version::new(1, 0, 0),
                new_version: Version::new(1, 1, 0),
                changelog: Some(String::new()),
            }
        );
        assert_eq!(
            git_in(&work, &["log", "-n", "1", "--format=%s"]),
            "Update changelog for version 1.1.0"
        );
        Ok(())
    }
}
