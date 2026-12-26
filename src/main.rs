use std::path::PathBuf;
use std::{env, fs};

use anyhow::{Context, Result, bail};
use argh::FromArgs;
use semver::Version;
use sendoff::changelog;
use sendoff::github::{GitHubClient, RepoId};
use sendoff::prepare::{self, PrepareOptions};
use sendoff::propose::{self, ProposeOptions};
use sendoff::publish::{self, PublishOptions};
use sendoff::rust::registry;
use sendoff::version::{ReleaseNameTemplate, TagTemplate, VersionTarget};

/// GitHub-native release tool.
#[derive(FromArgs, Debug, PartialEq)]
struct Args {
    /// print version
    #[argh(switch)]
    version: bool,

    #[argh(subcommand)]
    command: Option<Command>,
}

#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand)]
enum Command {
    Changelog(ChangelogCommand),
    Prepare(Box<PrepareCommand>),
    Propose(Box<ProposeCommand>),
    Publish(Box<PublishCommand>),
}

/// Prepare a release branch, draft changelog, and version bump.
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "prepare")]
struct PrepareCommand {
    /// target version or bump level (patch, minor, major, next)
    #[argh(positional)]
    target: Option<VersionTarget>,

    /// package name in multi-crate workspaces or tag-only mode
    #[argh(option)]
    package: Option<String>,

    /// repository in owner/name format on GitHub
    #[argh(option)]
    repo: Option<RepoId>,

    /// target base branch override
    #[argh(option)]
    base: Option<String>,

    /// branch on which workflow_dispatch was triggered
    #[argh(option)]
    dispatch_branch: Option<String>,

    /// release tag template (default: {version})
    #[argh(option, default = "String::from(\"{version}\")")]
    tag_template: String,

    /// path to the changelog file (default: CHANGELOG.md)
    #[argh(option, default = "PathBuf::from(\"CHANGELOG.md\")")]
    changelog_file: PathBuf,

    /// heading prefix for version entries (default: ##)
    #[argh(option, default = "String::from(\"##\")")]
    changelog_heading_level: String,

    /// release date override (YYYY-MM-DD)
    #[argh(option)]
    date: Option<String>,

    /// crate registry base URL (default: https://crates.io)
    #[argh(option, default = "String::from(registry::DEFAULT_URL)")]
    registry_url: String,

    /// skip updating README.md dependency snippets and docs.rs URLs
    #[argh(switch)]
    no_readme: bool,

    /// actor login on GitHub used for commit authorship
    #[argh(option)]
    actor: Option<String>,

    /// author name override for Git commits
    #[argh(option)]
    git_name: Option<String>,

    /// author email override for Git commits
    #[argh(option)]
    git_email: Option<String>,

    /// token passed to gh api
    #[argh(option)]
    github_token: Option<String>,
}

/// Push the release branch and open or update a release pull request.
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "propose")]
struct ProposeCommand {
    /// package name in multi-crate workspaces or tag-only mode
    #[argh(option)]
    package: Option<String>,

    /// repository in owner/name format on GitHub
    #[argh(option)]
    repo: Option<RepoId>,

    /// target base branch override
    #[argh(option)]
    base: Option<String>,

    /// branch on which workflow_dispatch was triggered
    #[argh(option)]
    dispatch_branch: Option<String>,

    /// release tag template (default: {version})
    #[argh(option, default = "String::from(\"{version}\")")]
    tag_template: String,

    /// path to the changelog file (default: CHANGELOG.md)
    #[argh(option, default = "PathBuf::from(\"CHANGELOG.md\")")]
    changelog_file: PathBuf,

    /// heading prefix for version entries (default: ##)
    #[argh(option, default = "String::from(\"##\")")]
    changelog_heading_level: String,

    /// prior version from prepare used as semver-checks baseline
    #[argh(option)]
    old_version: Option<Version>,

    /// skip running cargo semver-checks
    #[argh(switch)]
    no_semver_checks: bool,

    /// token passed to gh api
    #[argh(option)]
    github_token: Option<String>,
}

/// Publish a merged release to the registry, Git tags, and GitHub.
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "publish")]
struct PublishCommand {
    /// explicit version for tag-only repositories
    #[argh(positional)]
    version: Option<Version>,

    /// package name in multi-crate workspaces or tag-only mode
    #[argh(option)]
    package: Option<String>,

    /// repository in owner/name format on GitHub
    #[argh(option)]
    repo: Option<RepoId>,

    /// base branch override for release PR verification
    #[argh(option)]
    base: Option<String>,

    /// release tag template (default: {version})
    #[argh(option, default = "String::from(\"{version}\")")]
    tag_template: String,

    /// release title template (default: {name} {version})
    #[argh(option, default = "String::from(\"{name} {version}\")")]
    release_name_template: String,

    /// path to the changelog file (default: CHANGELOG.md)
    #[argh(option, default = "PathBuf::from(\"CHANGELOG.md\")")]
    changelog_file: PathBuf,

    /// heading prefix for version entries (default: ##)
    #[argh(option, default = "String::from(\"##\")")]
    changelog_heading_level: String,

    /// crate registry base URL (default: https://crates.io)
    #[argh(option, default = "String::from(registry::DEFAULT_URL)")]
    registry_url: String,

    /// token passed to cargo publish via CARGO_REGISTRY_TOKEN
    #[argh(option)]
    cargo_token: Option<String>,

    /// bypass the merged release PR safety guard
    #[argh(switch)]
    force: bool,

    /// allow auto-publishing merged release PRs from forks
    #[argh(switch)]
    allow_fork_release_prs: bool,

    /// token passed to gh api
    #[argh(option)]
    github_token: Option<String>,
}

/// Extract or update changelog entries.
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "changelog")]
struct ChangelogCommand {
    #[argh(subcommand)]
    action: ChangelogAction,
}

#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand)]
enum ChangelogAction {
    Extract(ExtractCommand),
    Update(UpdateCommand),
}

/// Extract the release notes section for a version.
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "extract")]
struct ExtractCommand {
    /// version to extract (for example, 0.0.1)
    #[argh(positional)]
    version: Version,

    /// path to the changelog file (default: CHANGELOG.md)
    #[argh(option, default = "PathBuf::from(\"CHANGELOG.md\")")]
    file: PathBuf,

    /// heading prefix for version entries (default: ##)
    #[argh(option, default = "String::from(\"##\")")]
    heading_level: String,
}

/// Insert or update a version section in the changelog.
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "update")]
struct UpdateCommand {
    /// version to insert or update (for example, 0.1.0)
    #[argh(positional)]
    version: Version,

    /// release notes body
    #[argh(option)]
    body: String,

    /// release date (YYYY-MM-DD)
    #[argh(option)]
    date: Option<String>,

    /// path to the changelog file (default: CHANGELOG.md)
    #[argh(option, default = "PathBuf::from(\"CHANGELOG.md\")")]
    file: PathBuf,

    /// heading prefix for version entries (default: ##)
    #[argh(option, default = "String::from(\"##\")")]
    heading_level: String,
}

fn main() -> Result<()> {
    let args: Args = argh::from_env();
    let output = run(args)?;
    if !output.is_empty() {
        println!("{output}");
    }
    Ok(())
}

fn run(args: Args) -> Result<String> {
    if args.version {
        return Ok(format!("sendoff {}", env!("CARGO_PKG_VERSION")));
    }

    let Some(command) = args.command else {
        bail!("missing subcommand (try --help)");
    };

    match command {
        Command::Changelog(cmd) => match cmd.action {
            ChangelogAction::Extract(extract) => {
                let content = fs::read_to_string(&extract.file)
                    .with_context(|| format!("failed to read {}", extract.file.display()))?;
                Ok(changelog::extract(
                    &content,
                    &extract.version.to_string(),
                    &extract.heading_level,
                )?)
            }
            ChangelogAction::Update(update) => {
                let content = fs::read_to_string(&update.file)
                    .with_context(|| format!("failed to read {}", update.file.display()))?;
                let updated = changelog::update(
                    &content,
                    &update.version.to_string(),
                    update.date.as_deref(),
                    &update.body,
                    &update.heading_level,
                )?;
                fs::write(&update.file, updated)
                    .with_context(|| format!("failed to write {}", update.file.display()))?;
                Ok(String::new())
            }
        },
        Command::Prepare(cmd) => {
            let repo_root =
                env::current_dir().context("failed to determine current working directory")?;
            let tag_template = TagTemplate::new(cmd.tag_template)?;
            let github_output = env::var_os("GITHUB_OUTPUT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let token = cmd
                .github_token
                .or_else(|| env::var("GITHUB_TOKEN").ok().filter(|v| !v.is_empty()));
            let github = GitHubClient::new(token);
            let options = PrepareOptions {
                repo_root,
                target: cmd.target,
                package: cmd.package,
                repo: cmd.repo,
                base: cmd.base,
                dispatch_branch: cmd.dispatch_branch,
                tag_template,
                changelog_file: cmd.changelog_file,
                changelog_heading_level: cmd.changelog_heading_level,
                date: cmd.date,
                registry_url: cmd.registry_url,
                update_readme: !cmd.no_readme,
                actor: cmd.actor,
                git_name: cmd.git_name,
                git_email: cmd.git_email,
                github_output,
            };
            let outcome = prepare::run(&options, &github)?;
            Ok(outcome.to_string())
        }
        Command::Propose(cmd) => {
            let repo_root =
                env::current_dir().context("failed to determine current working directory")?;
            let tag_template = TagTemplate::new(cmd.tag_template)?;
            let github_output = env::var_os("GITHUB_OUTPUT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let token = cmd
                .github_token
                .or_else(|| env::var("GITHUB_TOKEN").ok().filter(|v| !v.is_empty()));
            let github = GitHubClient::new(token);
            let options = ProposeOptions {
                repo_root,
                package: cmd.package,
                repo: cmd.repo,
                base: cmd.base,
                dispatch_branch: cmd.dispatch_branch,
                tag_template,
                changelog_file: cmd.changelog_file,
                changelog_heading_level: cmd.changelog_heading_level,
                old_version: cmd.old_version,
                semver_checks: !cmd.no_semver_checks,
                github_output,
            };
            let outcome = propose::run(&options, &github)?;
            Ok(outcome.to_string())
        }
        Command::Publish(cmd) => {
            let repo_root =
                env::current_dir().context("failed to determine current working directory")?;
            let tag_template = TagTemplate::new(cmd.tag_template)?;
            let release_name_template = ReleaseNameTemplate::new(cmd.release_name_template)?;
            let github_output = env::var_os("GITHUB_OUTPUT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let token = cmd
                .github_token
                .or_else(|| env::var("GITHUB_TOKEN").ok().filter(|v| !v.is_empty()));
            let cargo_token = cmd.cargo_token.or_else(|| {
                env::var("CARGO_REGISTRY_TOKEN")
                    .ok()
                    .filter(|v| !v.is_empty())
            });
            let github = GitHubClient::new(token);
            let options = PublishOptions {
                repo_root,
                version: cmd.version,
                package: cmd.package,
                repo: cmd.repo,
                base: cmd.base,
                tag_template,
                release_name_template,
                changelog_file: cmd.changelog_file,
                changelog_heading_level: cmd.changelog_heading_level,
                registry_url: cmd.registry_url,
                cargo_token,
                force: cmd.force,
                allow_fork_release_prs: cmd.allow_fork_release_prs,
                github_output,
            };
            let outcome = publish::run(&options, &github)?;
            Ok(outcome.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_flag() {
        let args = Args::from_args(&["sendoff"], &["--version"]);
        assert_eq!(
            args,
            Ok(Args {
                version: true,
                command: None,
            })
        );
        if let Ok(parsed) = args {
            assert_eq!(
                run(parsed).map_err(|e| e.to_string()),
                Ok(String::from("sendoff 0.0.1"))
            );
        }
    }

    #[test]
    fn parses_changelog_extract_defaults() {
        let args = Args::from_args(&["sendoff"], &["changelog", "extract", "0.0.1"]);
        assert_eq!(
            args,
            Ok(Args {
                version: false,
                command: Some(Command::Changelog(ChangelogCommand {
                    action: ChangelogAction::Extract(ExtractCommand {
                        version: Version::new(0, 0, 1),
                        file: PathBuf::from("CHANGELOG.md"),
                        heading_level: String::from("##"),
                    }),
                })),
            })
        );
    }

    #[test]
    fn parses_changelog_update_options() {
        let args = Args::from_args(
            &["sendoff"],
            &[
                "changelog",
                "update",
                "0.1.0",
                "--body",
                "- Shipped.",
                "--date",
                "2026-11-22",
                "--file",
                "README.md",
                "--heading-level",
                "###",
            ],
        );
        assert_eq!(
            args,
            Ok(Args {
                version: false,
                command: Some(Command::Changelog(ChangelogCommand {
                    action: ChangelogAction::Update(UpdateCommand {
                        version: Version::new(0, 1, 0),
                        body: String::from("- Shipped."),
                        date: Some(String::from("2026-11-22")),
                        file: PathBuf::from("README.md"),
                        heading_level: String::from("###"),
                    }),
                })),
            })
        );
    }

    #[test]
    fn parses_prepare_defaults_and_options() {
        let defaults = Args::from_args(&["sendoff"], &["prepare"]);
        assert_eq!(
            defaults,
            Ok(Args {
                version: false,
                command: Some(Command::Prepare(Box::new(PrepareCommand {
                    target: None,
                    package: None,
                    repo: None,
                    base: None,
                    dispatch_branch: None,
                    tag_template: String::from("{version}"),
                    changelog_file: PathBuf::from("CHANGELOG.md"),
                    changelog_heading_level: String::from("##"),
                    date: None,
                    registry_url: String::from("https://crates.io"),
                    no_readme: false,
                    actor: None,
                    git_name: None,
                    git_email: None,
                    github_token: None,
                }))),
            })
        );

        let custom = Args::from_args(
            &["sendoff"],
            &[
                "prepare",
                "minor",
                "--repo",
                "mgeisler/sendoff",
                "--tag-template",
                "v{version}",
                "--no-readme",
            ],
        );
        assert_eq!(
            custom,
            Ok(Args {
                version: false,
                command: Some(Command::Prepare(Box::new(PrepareCommand {
                    target: Some(VersionTarget::Bump(sendoff::version::BumpLevel::Minor)),
                    package: None,
                    repo: Some(RepoId {
                        owner: String::from("mgeisler"),
                        name: String::from("sendoff"),
                    }),
                    base: None,
                    dispatch_branch: None,
                    tag_template: String::from("v{version}"),
                    changelog_file: PathBuf::from("CHANGELOG.md"),
                    changelog_heading_level: String::from("##"),
                    date: None,
                    registry_url: String::from("https://crates.io"),
                    no_readme: true,
                    actor: None,
                    git_name: None,
                    git_email: None,
                    github_token: None,
                }))),
            })
        );
    }

    #[test]
    fn parses_propose_defaults_and_options() {
        let defaults = Args::from_args(&["sendoff"], &["propose"]);
        assert_eq!(
            defaults,
            Ok(Args {
                version: false,
                command: Some(Command::Propose(Box::new(ProposeCommand {
                    package: None,
                    repo: None,
                    base: None,
                    dispatch_branch: None,
                    tag_template: String::from("{version}"),
                    changelog_file: PathBuf::from("CHANGELOG.md"),
                    changelog_heading_level: String::from("##"),
                    old_version: None,
                    no_semver_checks: false,
                    github_token: None,
                }))),
            })
        );

        let custom = Args::from_args(
            &["sendoff"],
            &[
                "propose",
                "--repo",
                "mgeisler/sendoff",
                "--old-version",
                "0.1.0",
                "--no-semver-checks",
            ],
        );
        assert_eq!(
            custom,
            Ok(Args {
                version: false,
                command: Some(Command::Propose(Box::new(ProposeCommand {
                    package: None,
                    repo: Some(RepoId {
                        owner: String::from("mgeisler"),
                        name: String::from("sendoff"),
                    }),
                    base: None,
                    dispatch_branch: None,
                    tag_template: String::from("{version}"),
                    changelog_file: PathBuf::from("CHANGELOG.md"),
                    changelog_heading_level: String::from("##"),
                    old_version: Some(Version::new(0, 1, 0)),
                    no_semver_checks: true,
                    github_token: None,
                }))),
            })
        );
    }

    #[test]
    fn parses_publish_defaults_and_options() {
        let defaults = Args::from_args(&["sendoff"], &["publish"]);
        assert_eq!(
            defaults,
            Ok(Args {
                version: false,
                command: Some(Command::Publish(Box::new(PublishCommand {
                    version: None,
                    package: None,
                    repo: None,
                    base: None,
                    tag_template: String::from("{version}"),
                    release_name_template: String::from("{name} {version}"),
                    changelog_file: PathBuf::from("CHANGELOG.md"),
                    changelog_heading_level: String::from("##"),
                    registry_url: String::from("https://crates.io"),
                    cargo_token: None,
                    force: false,
                    allow_fork_release_prs: false,
                    github_token: None,
                }))),
            })
        );

        let custom = Args::from_args(
            &["sendoff"],
            &[
                "publish",
                "0.2.0",
                "--repo",
                "mgeisler/sendoff",
                "--tag-template",
                "v{version}",
                "--release-name-template",
                "{name} ({tag})",
                "--registry-url",
                "https://staging.crates.io",
                "--force",
                "--allow-fork-release-prs",
            ],
        );
        assert_eq!(
            custom,
            Ok(Args {
                version: false,
                command: Some(Command::Publish(Box::new(PublishCommand {
                    version: Some(Version::new(0, 2, 0)),
                    package: None,
                    repo: Some(RepoId {
                        owner: String::from("mgeisler"),
                        name: String::from("sendoff"),
                    }),
                    base: None,
                    tag_template: String::from("v{version}"),
                    release_name_template: String::from("{name} ({tag})"),
                    changelog_file: PathBuf::from("CHANGELOG.md"),
                    changelog_heading_level: String::from("##"),
                    registry_url: String::from("https://staging.crates.io"),
                    cargo_token: None,
                    force: true,
                    allow_fork_release_prs: true,
                    github_token: None,
                }))),
            })
        );
    }
}
