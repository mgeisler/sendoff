//! Local Git CLI wrapper and base-branch resolution.

use std::ffi::OsStr;
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};

use thiserror::Error;

/// Error returned by local Git operations.
#[derive(Debug, Error)]
pub enum GitError {
    /// Target directory is not inside a Git working tree.
    #[error("{} is not a Git repository", .0.display())]
    NotARepository(PathBuf),
    /// A `git` subprocess exited with an unexpected status.
    #[error("git {} failed ({status}): {detail}", .args.join(" "))]
    CommandFailed {
        /// Command arguments passed to `git`.
        args: Vec<String>,
        /// Exit status returned by `git`.
        status: ExitStatus,
        /// Trimmed stderr, or stdout if stderr is empty.
        detail: String,
    },
    /// `git rev-list --count` returned a non-integer value.
    #[error("invalid commit count {value:?} for {range}: {source}")]
    InvalidCommitCount {
        /// Revision range passed to `git rev-list --count`.
        range: String,
        /// Raw output from Git.
        value: String,
        /// Underlying integer parse error.
        #[source]
        source: ParseIntError,
    },
    /// No non-release remote branch matches the release branch base.
    #[error("no matching base branch found on remote; pass --base to select one")]
    NoMatchingBaseBranch,
    /// Multiple non-release remote branches match equally closely.
    #[error(
        "multiple candidate base branches match ({}); pass --base to select one",
        .0.join(", ")
    )]
    AmbiguousBaseBranch(Vec<String>),
    /// Filesystem or process I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn command_failed<S: AsRef<OsStr>>(args: &[S], output: &Output) -> GitError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    let mut rendered_args = Vec::with_capacity(args.len());
    for arg in args {
        rendered_args.push(arg.as_ref().to_string_lossy().into_owned());
    }
    GitError::CommandFailed {
        args: rendered_args,
        status: output.status,
        detail: String::from(detail),
    }
}

/// Handle to a local Git repository working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    root: PathBuf,
}

impl GitRepo {
    /// Open the Git repository containing `path`.
    pub fn open(path: &Path) -> Result<Self, GitError> {
        let output = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(path)
            .output()?;
        if !output.status.success() {
            return Err(GitError::NotARepository(path.to_path_buf()));
        }
        let root_str = String::from_utf8_lossy(&output.stdout);
        Ok(Self {
            root: PathBuf::from(root_str.trim()),
        })
    }

    /// Return the repository working tree root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn run_raw<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output, GitError> {
        Ok(Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .output()?)
    }

    fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, GitError> {
        let output = self.run_raw(args)?;
        if !output.status.success() {
            return Err(command_failed(args, &output));
        }
        Ok(String::from(String::from_utf8_lossy(&output.stdout).trim()))
    }

    /// Set repository-local `user.name` and `user.email`.
    pub fn configure_identity(&self, name: &str, email: &str) -> Result<(), GitError> {
        self.run(&["config", "user.name", name])?;
        self.run(&["config", "user.email", email])?;
        Ok(())
    }

    /// Return `true` when both `user.name` and `user.email` are
    /// configured for this repository.
    pub fn has_identity(&self) -> Result<bool, GitError> {
        for key in ["user.name", "user.email"] {
            let args = ["config", "--get", key];
            let output = self.run_raw(&args)?;
            match output.status.code() {
                Some(0) => {
                    if String::from_utf8_lossy(&output.stdout).trim().is_empty() {
                        return Ok(false);
                    }
                }
                Some(1) => return Ok(false),
                _ => return Err(command_failed(&args, &output)),
            }
        }
        Ok(true)
    }

    /// Return the URL configured for `remote`, or `None` if no such
    /// remote exists.
    pub fn remote_url(&self, remote: &str) -> Result<Option<String>, GitError> {
        let args = ["remote", "get-url", remote];
        let output = self.run_raw(&args)?;
        if output.status.success() {
            let url = String::from_utf8_lossy(&output.stdout);
            let trimmed = url.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(String::from(trimmed)))
            }
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("No such remote") {
                Ok(None)
            } else {
                Err(command_failed(&args, &output))
            }
        }
    }

    /// Return the currently checked-out branch name, or `None` when
    /// `HEAD` is detached.
    pub fn current_branch(&self) -> Result<Option<String>, GitError> {
        let args = ["symbolic-ref", "--short", "-q", "HEAD"];
        let output = self.run_raw(&args)?;
        match output.status.code() {
            Some(0) => {
                let branch = String::from_utf8_lossy(&output.stdout);
                let trimmed = branch.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(String::from(trimmed)))
                }
            }
            Some(1) => Ok(None),
            _ => Err(command_failed(&args, &output)),
        }
    }

    /// Return the full commit SHA of `HEAD`.
    pub fn head_sha(&self) -> Result<String, GitError> {
        self.rev_parse("HEAD")
    }

    /// Resolve `rev` to its full object SHA.
    pub fn rev_parse(&self, rev: &str) -> Result<String, GitError> {
        self.run(&["rev-parse", rev])
    }

    /// List all local tag names.
    pub fn list_tags(&self) -> Result<Vec<String>, GitError> {
        let prefix = "refs/tags/";
        let raw = self.run(&["for-each-ref", "--format=%(refname)", prefix])?;
        let mut tags = Vec::new();
        for line in raw.lines() {
            if let Some(tag) = line.trim().strip_prefix(prefix) {
                if !tag.is_empty() {
                    tags.push(String::from(tag));
                }
            }
        }
        Ok(tags)
    }

    /// Return the commit SHA pointed to by `tag`, or `None` if the tag
    /// does not exist.
    pub fn tag_commit(&self, tag: &str) -> Result<Option<String>, GitError> {
        let spec = format!("refs/tags/{tag}^{{commit}}");
        let args = ["rev-parse", "-q", "--verify", &spec];
        let output = self.run_raw(&args)?;
        match output.status.code() {
            Some(0) => Ok(Some(String::from(
                String::from_utf8_lossy(&output.stdout).trim(),
            ))),
            Some(1) => Ok(None),
            _ => Err(command_failed(&args, &output)),
        }
    }

    /// Return `true` when `ancestor` is an ancestor of `descendant`.
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, GitError> {
        let args = ["merge-base", "--is-ancestor", ancestor, descendant];
        let output = self.run_raw(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(command_failed(&args, &output)),
        }
    }

    /// Return the merge-base commit SHA of `a` and `b`.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<String, GitError> {
        self.run(&["merge-base", a, b])
    }

    /// Return the committer timestamp of `rev` in strict ISO-8601
    /// format.
    pub fn commit_timestamp_iso(&self, rev: &str) -> Result<String, GitError> {
        self.run(&[
            "rev-list",
            "-n",
            "1",
            "--format=%cI",
            "--no-commit-header",
            rev,
        ])
    }

    /// Return `true` when `path` is tracked in Git.
    pub fn is_tracked(&self, path: &Path) -> Result<bool, GitError> {
        let args = [
            OsStr::new("ls-files"),
            OsStr::new("--error-unmatch"),
            path.as_os_str(),
        ];
        let output = self.run_raw(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(command_failed(&args, &output)),
        }
    }

    /// Stage `paths` and commit with `message` if staged changes exist.
    ///
    /// Returns `true` when a commit was created and `false` when
    /// nothing changed.
    pub fn stage_and_commit(&self, paths: &[&Path], message: &str) -> Result<bool, GitError> {
        if paths.is_empty() {
            return Ok(false);
        }
        let mut add_args = vec![OsStr::new("add"), OsStr::new("--")];
        for path in paths {
            add_args.push(path.as_os_str());
        }
        self.run(&add_args)?;

        let has_staged_changes = if self.has_head_commit()? {
            let diff_args = ["diff-index", "--quiet", "--cached", "HEAD", "--"];
            let diff_output = self.run_raw(&diff_args)?;
            match diff_output.status.code() {
                Some(0) => false,
                Some(1) => true,
                _ => return Err(command_failed(&diff_args, &diff_output)),
            }
        } else {
            !self.run(&["ls-files", "--cached"])?.is_empty()
        };

        if !has_staged_changes {
            return Ok(false);
        }
        self.run(&["commit", "-m", message])?;
        Ok(true)
    }

    fn has_head_commit(&self) -> Result<bool, GitError> {
        let args = ["rev-parse", "-q", "--verify", "HEAD^{commit}"];
        let output = self.run_raw(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(command_failed(&args, &output)),
        }
    }

    /// Create and check out `branch`, optionally starting from
    /// `start_point`.
    pub fn create_branch(&self, branch: &str, start_point: Option<&str>) -> Result<(), GitError> {
        match start_point {
            Some(base) => self.run(&["checkout", "-b", branch, base])?,
            None => self.run(&["checkout", "-b", branch])?,
        };
        Ok(())
    }

    /// Check out `rev` in detached `HEAD` mode.
    pub fn checkout_detached(&self, rev: &str) -> Result<(), GitError> {
        self.run(&["checkout", "--detach", rev])?;
        Ok(())
    }

    /// Fetch `refspec` from `remote`.
    pub fn fetch_ref(&self, remote: &str, refspec: &str) -> Result<(), GitError> {
        self.run(&["fetch", remote, refspec])?;
        Ok(())
    }

    /// Push local `branch` to `remote`.
    pub fn push_branch(&self, remote: &str, branch: &str) -> Result<(), GitError> {
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        self.run(&["push", remote, &refspec])?;
        Ok(())
    }

    /// Create a lightweight tag `tag` at `target` and push it to
    /// `remote`.
    pub fn create_and_push_tag(
        &self,
        remote: &str,
        tag: &str,
        target: &str,
    ) -> Result<(), GitError> {
        if self.tag_commit(tag)?.is_none() {
            self.run(&["tag", tag, target])?;
        }
        let refspec = format!("refs/tags/{tag}");
        self.run(&["push", remote, &refspec])?;
        Ok(())
    }

    /// List `(branch_name, tip_sha)` pairs for remote tracking
    /// branches under `remote`, excluding symbolic `HEAD`.
    pub fn remote_branch_tips(&self, remote: &str) -> Result<Vec<(String, String)>, GitError> {
        let prefix = format!("refs/remotes/{remote}/");
        let raw = self.run(&["for-each-ref", "--format=%(refname) %(objectname)", &prefix])?;
        let mut tips = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((full_ref, sha)) = trimmed.split_once(' ') else {
                continue;
            };
            let Some(branch) = full_ref.strip_prefix(&prefix) else {
                continue;
            };
            if branch == "HEAD" {
                continue;
            }
            tips.push((String::from(branch), String::from(sha)));
        }
        Ok(tips)
    }

    /// Count commits reachable from `descendant` but not `ancestor`.
    pub fn commit_distance(&self, ancestor: &str, descendant: &str) -> Result<usize, GitError> {
        let range = format!("{ancestor}..{descendant}");
        let raw = self.run(&["rev-list", "--count", &range])?;
        raw.parse::<usize>()
            .map_err(|source| GitError::InvalidCommitCount {
                range,
                value: raw,
                source,
            })
    }

    /// Resolve the target base branch for a release branch at
    /// `head_sha`.
    pub fn resolve_base_branch(
        &self,
        remote: &str,
        default_branch: &str,
        explicit_base: Option<&str>,
        dispatch_branch: Option<&str>,
        head_sha: &str,
    ) -> Result<String, GitError> {
        if let Some(base) = explicit_base {
            return Ok(String::from(base));
        }
        if let Some(dispatch) = dispatch_branch {
            return Ok(String::from(dispatch));
        }

        let tips = self.remote_branch_tips(remote)?;
        let mut best_score: Option<(usize, usize)> = None;
        let mut best_branches: Vec<String> = Vec::new();
        for (branch, tip) in tips {
            if branch.starts_with("release-") {
                continue;
            }
            let Ok(mb) = self.merge_base(&tip, head_sha) else {
                continue;
            };
            let dist_from_mb = self.commit_distance(&mb, head_sha)?;
            let dist_on_remote = self.commit_distance(&mb, &tip)?;
            let score = (dist_from_mb, dist_on_remote);
            match best_score {
                None => {
                    best_score = Some(score);
                    best_branches.push(branch);
                }
                Some(best) if score < best => {
                    best_score = Some(score);
                    best_branches.clear();
                    best_branches.push(branch);
                }
                Some(best) if score == best => {
                    best_branches.push(branch);
                }
                Some(_) => {}
            }
        }

        select_candidate(best_branches, default_branch)
    }
}

fn select_candidate(candidates: Vec<String>, default_branch: &str) -> Result<String, GitError> {
    for candidate in &candidates {
        if candidate == default_branch {
            return Ok(String::from(default_branch));
        }
    }
    match candidates.as_slice() {
        [] => Err(GitError::NoMatchingBaseBranch),
        [single] => Ok(single.clone()),
        _ => Err(GitError::AmbiguousBaseBranch(candidates)),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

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

    fn setup_remote_and_clone() -> Result<(TempDir, PathBuf, GitRepo), GitError> {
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
        let repo = GitRepo::open(&work)?;
        repo.configure_identity("Tester", "tester@example.com")?;
        fs::write(work.join("README.md"), "# Demo\n")?;
        assert!(repo.stage_and_commit(&[Path::new("README.md")], "Initial commit")?);
        git_in(&work, &["branch", "-M", "main"]);
        repo.push_branch("origin", "main")?;
        git_in(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        Ok((root, remote, repo))
    }

    #[test]
    fn configures_identity_commits_tags_and_queries_ancestry() -> Result<(), GitError> {
        let (_root, _remote, repo) = setup_remote_and_clone()?;
        assert_eq!(repo.current_branch()?.as_deref(), Some("main"));
        assert!(repo.is_tracked(Path::new("README.md"))?);
        assert!(!repo.is_tracked(Path::new("missing.txt"))?);

        let c1 = repo.head_sha()?;
        repo.create_and_push_tag("origin", "0.1.0", &c1)?;
        assert_eq!(repo.list_tags()?, vec!["0.1.0"]);
        assert_eq!(repo.tag_commit("0.1.0")?, Some(c1.clone()));
        assert_eq!(repo.tag_commit("0.2.0")?, None);

        // Second commit with no-op commit check.
        assert!(!repo.stage_and_commit(&[Path::new("README.md")], "Should not commit")?);
        fs::write(repo.root().join("README.md"), "# Demo v2\n")?;
        assert!(repo.stage_and_commit(&[Path::new("README.md")], "Second commit")?);
        let c2 = repo.head_sha()?;

        assert!(repo.is_ancestor(&c1, &c2)?);
        assert!(!repo.is_ancestor(&c2, &c1)?);
        assert_eq!(repo.merge_base(&c1, &c2)?, c1);
        assert_eq!(repo.commit_distance(&c1, &c2)?, 1);
        assert!(repo.commit_timestamp_iso(&c2)?.contains('T'));

        repo.checkout_detached(&c1)?;
        assert_eq!(repo.current_branch()?, None);
        assert_eq!(repo.head_sha()?, c1);
        Ok(())
    }

    #[test]
    fn resolves_base_branch_for_default_backport_tie_and_ambiguity() -> Result<(), GitError> {
        let (_root, _remote, repo) = setup_remote_and_clone()?;
        let base_sha = repo.head_sha()?;

        // Explicit and dispatch overrides take precedence.
        assert_eq!(
            repo.resolve_base_branch("origin", "main", Some("1.x"), Some("main"), &base_sha)?,
            "1.x"
        );
        assert_eq!(
            repo.resolve_base_branch("origin", "main", None, Some("1.x"), &base_sha)?,
            "1.x"
        );

        // Create maintenance branch 1.0.x at the same commit as main.
        repo.create_branch("1.0.x", Some(&base_sha))?;
        repo.push_branch("origin", "1.0.x")?;

        // Tie between main and 1.0.x favors default_branch ("main").
        assert_eq!(
            repo.resolve_base_branch("origin", "main", None, None, &base_sha)?,
            "main"
        );

        // Advance 1.0.x with a backport commit and branch release-1.0.1
        // from it (with 2 local release commits on top).
        fs::write(repo.root().join("fix.txt"), "backport fix\n")?;
        assert!(repo.stage_and_commit(&[Path::new("fix.txt")], "Backport fix")?);
        repo.push_branch("origin", "1.0.x")?;
        let backport_tip = repo.head_sha()?;
        assert_eq!(
            repo.resolve_base_branch("origin", "main", None, None, &backport_tip)?,
            "1.0.x"
        );

        repo.create_branch("release-1.0.1", Some(&backport_tip))?;
        fs::write(repo.root().join("CHANGELOG.md"), "## Version 1.0.1\n")?;
        assert!(repo.stage_and_commit(&[Path::new("CHANGELOG.md")], "Update changelog")?);
        fs::write(repo.root().join("bump.txt"), "1.0.1\n")?;
        assert!(repo.stage_and_commit(&[Path::new("bump.txt")], "Bump version")?);
        let rel_head = repo.head_sha()?;
        assert_eq!(
            repo.resolve_base_branch("origin", "main", None, None, &rel_head)?,
            "1.0.x"
        );

        // Push a second branch 1.0-alt at the same backport_tip to create
        // ambiguity without main.
        git_in(repo.root(), &["branch", "1.0-alt", &backport_tip]);
        repo.push_branch("origin", "1.0-alt")?;
        assert!(matches!(
            repo.resolve_base_branch("origin", "main", None, None, &rel_head),
            Err(GitError::AmbiguousBaseBranch(_))
        ));

        // Orphan branch matches no remote base branch.
        git_in(repo.root(), &["checkout", "--orphan", "release-orphan"]);
        fs::write(repo.root().join("orphan.txt"), "orphan\n")?;
        assert!(repo.stage_and_commit(&[Path::new("orphan.txt")], "Orphan")?);
        let orphan_sha = repo.head_sha()?;
        assert!(matches!(
            repo.resolve_base_branch("origin", "main", None, None, &orphan_sha),
            Err(GitError::NoMatchingBaseBranch)
        ));
        Ok(())
    }
}
