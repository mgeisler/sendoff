//! SemVer targets, tag templates, and release-latest logic.

use std::fmt;
use std::str::FromStr;

use semver::Version;
use thiserror::Error;

/// Error returned by version and template operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VersionError {
    /// Target string is neither a bump keyword nor a SemVer version.
    #[error("invalid version target {0:?}: expected a SemVer version or patch/minor/major/next")]
    InvalidTarget(String),
    /// Branch name does not match `release-<target>`.
    #[error("invalid release branch {0:?}: expected release-<version|patch|minor|major|next>")]
    InvalidReleaseBranch(String),
    /// Tag template is missing `{version}`.
    #[error("invalid tag template {0:?}: must contain {{version}}")]
    InvalidTagTemplate(String),
    /// Release name template is empty.
    #[error("invalid release name template {0:?}: must not be empty")]
    InvalidReleaseNameTemplate(String),
    /// Expected release tag could not be found in the repository.
    #[error("release tag {expected:?} does not exist{}", format_hint(.hint))]
    MissingTag {
        /// Expected rendered tag name.
        expected: String,
        /// Optional diagnostic hint when another tag format was found.
        hint: Option<String>,
    },
    /// Existing repository tags use a different format than configured.
    #[error(
        "existing version tags ({}) do not match tag-template {expected_template:?}",
        .mismatched_tags.join(", ")
    )]
    TagFormatMismatch {
        /// Configured tag template.
        expected_template: String,
        /// Tags found that match another version-tag convention.
        mismatched_tags: Vec<String>,
    },
}

fn format_hint(hint: &Option<String>) -> String {
    match hint {
        Some(text) => format!(" ({text})"),
        None => String::new(),
    }
}

/// Symbolic SemVer bump level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpLevel {
    /// Increment patch component (`x.y.z -> x.y.(z+1)`).
    Patch,
    /// Increment minor component (`x.y.z -> x.(y+1).0`).
    Minor,
    /// Increment major component (`x.y.z -> (x+1).0.0`).
    Major,
    /// Select minimum bump required by API compatibility checks.
    Next,
}

impl FromStr for BumpLevel {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "patch" => Ok(Self::Patch),
            "minor" => Ok(Self::Minor),
            "major" => Ok(Self::Major),
            "next" => Ok(Self::Next),
            _ => Err(VersionError::InvalidTarget(String::from(s))),
        }
    }
}

/// Requested release version target.
///
/// ```
/// use std::str::FromStr;
///
/// use semver::Version;
/// use sendoff::version::{BumpLevel, VersionTarget};
///
/// assert_eq!(
///     VersionTarget::from_str("1.2.3")?,
///     VersionTarget::Explicit(Version::new(1, 2, 3)),
/// );
/// assert_eq!(
///     VersionTarget::from_str("minor")?,
///     VersionTarget::Bump(BumpLevel::Minor),
/// );
/// # Ok::<(), sendoff::version::VersionError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionTarget {
    /// Explicit SemVer version (for example `1.2.3`).
    Explicit(Version),
    /// Symbolic SemVer bump level.
    Bump(BumpLevel),
}

impl FromStr for VersionTarget {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(bump) = BumpLevel::from_str(s) {
            return Ok(Self::Bump(bump));
        }
        Version::parse(s)
            .map(Self::Explicit)
            .map_err(|_| VersionError::InvalidTarget(String::from(s)))
    }
}

impl VersionTarget {
    /// Parse a target from a `release-*` branch name.
    ///
    /// ```
    /// use semver::Version;
    /// use sendoff::version::{BumpLevel, VersionTarget};
    ///
    /// assert_eq!(
    ///     VersionTarget::from_release_branch("release-1.2.3")?,
    ///     VersionTarget::Explicit(Version::new(1, 2, 3)),
    /// );
    /// assert_eq!(
    ///     VersionTarget::from_release_branch("release-next")?,
    ///     VersionTarget::Bump(BumpLevel::Next),
    /// );
    /// # Ok::<(), sendoff::version::VersionError>(())
    /// ```
    pub fn from_release_branch(branch: &str) -> Result<Self, VersionError> {
        let Some(suffix) = branch.strip_prefix("release-") else {
            return Err(VersionError::InvalidReleaseBranch(String::from(branch)));
        };
        Self::from_str(suffix).map_err(|_| VersionError::InvalidReleaseBranch(String::from(branch)))
    }

    /// Resolve the concrete target version given `current` and an
    /// optional bump level computed for [`BumpLevel::Next`].
    ///
    /// ```
    /// use semver::Version;
    /// use sendoff::version::{BumpLevel, VersionTarget};
    ///
    /// let current = Version::new(1, 2, 3);
    /// assert_eq!(
    ///     VersionTarget::Bump(BumpLevel::Minor).resolve(&current, None),
    ///     Version::new(1, 3, 0),
    /// );
    /// assert_eq!(
    ///     VersionTarget::Bump(BumpLevel::Next).resolve(&current, Some(BumpLevel::Major)),
    ///     Version::new(2, 0, 0),
    /// );
    /// ```
    pub fn resolve(&self, current: &Version, next_bump: Option<BumpLevel>) -> Version {
        match self {
            Self::Explicit(version) => version.clone(),
            Self::Bump(level) => resolve_bump(current, *level, next_bump),
        }
    }
}

fn resolve_bump(current: &Version, level: BumpLevel, next_bump: Option<BumpLevel>) -> Version {
    let effective = match level {
        BumpLevel::Next => match next_bump {
            Some(BumpLevel::Next) | None => BumpLevel::Patch,
            Some(other) => other,
        },
        other => other,
    };

    match effective {
        BumpLevel::Patch => Version::new(current.major, current.minor, current.patch + 1),
        BumpLevel::Minor => Version::new(current.major, current.minor + 1, 0),
        BumpLevel::Major => Version::new(current.major + 1, 0, 0),
        BumpLevel::Next => Version::new(current.major, current.minor, current.patch + 1),
    }
}

/// Return the SemVer bump level required for a breaking API change
/// starting from `current`.
pub fn breaking_bump_level(current: &Version) -> BumpLevel {
    if current.major >= 1 {
        BumpLevel::Major
    } else if current.minor >= 1 {
        BumpLevel::Minor
    } else {
        BumpLevel::Patch
    }
}

/// Template used to format and match Git release tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagTemplate {
    template: String,
}

impl Default for TagTemplate {
    fn default() -> Self {
        Self {
            template: String::from("{version}"),
        }
    }
}

impl fmt::Display for TagTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.template)
    }
}

impl TagTemplate {
    /// Validate and construct a tag template.
    ///
    /// Requires `{version}` exactly once and also substitutes `{name}`.
    pub fn new(template: impl Into<String>) -> Result<Self, VersionError> {
        let template = template.into();
        if template.matches("{version}").count() != 1 {
            return Err(VersionError::InvalidTagTemplate(template));
        }
        Ok(Self { template })
    }

    /// Return the raw template string.
    pub fn as_str(&self) -> &str {
        &self.template
    }

    /// Render the Git tag for `name` and `version`.
    ///
    /// ```
    /// use semver::Version;
    /// use sendoff::version::TagTemplate;
    ///
    /// let tmpl = TagTemplate::new("{name}-{version}")?;
    /// assert_eq!(tmpl.render("sendoff", &Version::new(1, 2, 3)), "sendoff-1.2.3");
    /// # Ok::<(), sendoff::version::VersionError>(())
    /// ```
    pub fn render(&self, name: &str, version: &Version) -> String {
        self.template
            .replace("{name}", name)
            .replace("{version}", &version.to_string())
    }

    /// Parse a SemVer version out of `tag` if it matches this template
    /// for package `name`.
    ///
    /// # Examples
    ///
    /// ```
    /// use semver::Version;
    /// use sendoff::version::TagTemplate;
    ///
    /// let tmpl = TagTemplate::new("v{version}")?;
    /// assert_eq!(tmpl.parse_version("sendoff", "v1.2.3"), Some(Version::new(1, 2, 3)));
    /// assert_eq!(tmpl.parse_version("sendoff", "1.2.3"), None);
    ///
    /// let tmpl = TagTemplate::new("{name}-{version}")?;
    /// assert_eq!(tmpl.parse_version("foo", "foo-0.4.0"), Some(Version::new(0, 4, 0)));
    /// # Ok::<(), sendoff::version::VersionError>(())
    /// ```
    pub fn parse_version(&self, name: &str, tag: &str) -> Option<Version> {
        let expanded_name = self.template.replace("{name}", name);
        let (prefix, suffix) = expanded_name.split_once("{version}")?;
        let version_str = tag.strip_prefix(prefix)?.strip_suffix(suffix)?;
        Version::parse(version_str).ok()
    }
}

/// Template used to format GitHub Release titles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseNameTemplate {
    template: String,
}

impl Default for ReleaseNameTemplate {
    fn default() -> Self {
        Self {
            template: String::from("{name} {version}"),
        }
    }
}

impl fmt::Display for ReleaseNameTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.template)
    }
}

impl ReleaseNameTemplate {
    /// Validate and construct a release title template.
    ///
    /// Substitutes `{name}`, `{version}`, and `{tag}`.
    pub fn new(template: impl Into<String>) -> Result<Self, VersionError> {
        let template = template.into();
        if template.trim().is_empty() {
            return Err(VersionError::InvalidReleaseNameTemplate(template));
        }
        Ok(Self { template })
    }

    /// Render the release title for `name`, `version`, and `tag`.
    ///
    /// ```
    /// use semver::Version;
    /// use sendoff::version::ReleaseNameTemplate;
    ///
    /// let tmpl = ReleaseNameTemplate::default();
    /// assert_eq!(
    ///     tmpl.render("sendoff", &Version::new(1, 2, 3), "v1.2.3"),
    ///     "sendoff 1.2.3",
    /// );
    /// ```
    pub fn render(&self, name: &str, version: &Version, tag: &str) -> String {
        self.template
            .replace("{tag}", tag)
            .replace("{name}", name)
            .replace("{version}", &version.to_string())
    }
}

/// Common release tag formats inspected when diagnosing missing or
/// mismatched repository tags.
const KNOWN_TAG_SHAPES: &[&str] = &[
    "{version}",
    "v{version}",
    "{name}-{version}",
    "{name}-v{version}",
    "{name}/{version}",
    "{name}/v{version}",
];

/// Find the expected release tag for `version` in `existing_tags`,
/// failing with a `tag-template` hint if another tag shape exists for
/// `version`.
///
/// ```
/// use semver::Version;
/// use sendoff::version::{TagTemplate, find_tag};
///
/// let tmpl = TagTemplate::default();
/// let tags = vec![String::from("0.1.0"), String::from("0.2.0")];
/// assert_eq!(find_tag(&tmpl, "sendoff", &Version::new(0, 2, 0), &tags)?, "0.2.0");
/// # Ok::<(), sendoff::version::VersionError>(())
/// ```
pub fn find_tag(
    template: &TagTemplate,
    name: &str,
    version: &Version,
    existing_tags: &[String],
) -> Result<String, VersionError> {
    let expected = template.render(name, version);
    if existing_tags.iter().any(|tag| tag == &expected) {
        return Ok(expected);
    }

    let mut hint = None;
    for &shape in KNOWN_TAG_SHAPES {
        if shape == template.as_str() {
            continue;
        }
        let candidate_template = TagTemplate {
            template: String::from(shape),
        };
        let candidate_tag = candidate_template.render(name, version);
        if existing_tags.iter().any(|tag| tag == &candidate_tag) {
            hint = Some(format!(
                "found tag {candidate_tag:?}; consider setting tag-template to {shape:?}"
            ));
            break;
        }
    }

    Err(VersionError::MissingTag { expected, hint })
}

/// Detect existing version-like tags that do not match `template`.
///
/// Returns an empty vector when `existing_tags` is empty or when at
/// least one tag already matches `template`.
///
/// ```
/// use sendoff::version::{TagTemplate, detect_mismatched_version_tags};
///
/// let tmpl = TagTemplate::default();
/// let tags = vec![String::from("v0.1.0"), String::from("notes")];
/// assert_eq!(
///     detect_mismatched_version_tags(&tmpl, "sendoff", &tags),
///     vec![String::from("v0.1.0")],
/// );
/// ```
pub fn detect_mismatched_version_tags(
    template: &TagTemplate,
    name: &str,
    existing_tags: &[String],
) -> Vec<String> {
    if existing_tags.is_empty() {
        return Vec::new();
    }
    for tag in existing_tags {
        if template.parse_version(name, tag).is_some() {
            return Vec::new();
        }
    }

    let mut mismatched = Vec::new();
    for tag in existing_tags {
        for &shape in KNOWN_TAG_SHAPES {
            if shape == template.as_str() {
                continue;
            }
            let candidate_template = TagTemplate {
                template: String::from(shape),
            };
            if candidate_template.parse_version(name, tag).is_some() {
                mismatched.push(tag.clone());
                break;
            }
        }
    }
    mismatched
}

/// Return `true` when `candidate` should be marked as the latest
/// GitHub Release given `existing_versions`.
///
/// Pre-releases and maintenance backports behind an existing higher
/// stable version return `false`.
pub fn is_latest_stable(candidate: &Version, existing_versions: &[Version]) -> bool {
    if !candidate.pre.is_empty() {
        return false;
    }
    existing_versions
        .iter()
        .all(|existing| !existing.pre.is_empty() || existing <= candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_targets_and_release_branches() {
        assert_eq!(
            VersionTarget::from_str("1.2.3"),
            Ok(VersionTarget::Explicit(Version::new(1, 2, 3)))
        );
        assert_eq!(
            VersionTarget::from_str("patch"),
            Ok(VersionTarget::Bump(BumpLevel::Patch))
        );
        assert_eq!(
            VersionTarget::from_str("minor"),
            Ok(VersionTarget::Bump(BumpLevel::Minor))
        );
        assert_eq!(
            VersionTarget::from_str("major"),
            Ok(VersionTarget::Bump(BumpLevel::Major))
        );
        assert_eq!(
            VersionTarget::from_str("next"),
            Ok(VersionTarget::Bump(BumpLevel::Next))
        );
        assert_eq!(
            VersionTarget::from_str("invalid"),
            Err(VersionError::InvalidTarget(String::from("invalid")))
        );

        assert_eq!(
            VersionTarget::from_release_branch("release-1.2.3"),
            Ok(VersionTarget::Explicit(Version::new(1, 2, 3)))
        );
        assert_eq!(
            VersionTarget::from_release_branch("release-next"),
            Ok(VersionTarget::Bump(BumpLevel::Next))
        );
        assert_eq!(
            VersionTarget::from_release_branch("main"),
            Err(VersionError::InvalidReleaseBranch(String::from("main")))
        );
    }

    #[test]
    fn resolves_symbolic_and_explicit_targets() {
        let v1_2_3 = Version::new(1, 2, 3);
        assert_eq!(
            VersionTarget::Explicit(Version::new(2, 0, 0)).resolve(&v1_2_3, None),
            Version::new(2, 0, 0)
        );
        assert_eq!(
            VersionTarget::Bump(BumpLevel::Patch).resolve(&v1_2_3, None),
            Version::new(1, 2, 4)
        );
        assert_eq!(
            VersionTarget::Bump(BumpLevel::Minor).resolve(&v1_2_3, None),
            Version::new(1, 3, 0)
        );
        assert_eq!(
            VersionTarget::Bump(BumpLevel::Major).resolve(&v1_2_3, None),
            Version::new(2, 0, 0)
        );
        assert_eq!(
            VersionTarget::Bump(BumpLevel::Next).resolve(&v1_2_3, Some(BumpLevel::Major)),
            Version::new(2, 0, 0)
        );
        assert_eq!(
            VersionTarget::Bump(BumpLevel::Next).resolve(&v1_2_3, None),
            Version::new(1, 2, 4)
        );
    }

    #[test]
    fn computes_breaking_bump_level_for_pre_and_post_1_0() {
        assert_eq!(
            breaking_bump_level(&Version::new(0, 0, 5)),
            BumpLevel::Patch
        );
        assert_eq!(
            breaking_bump_level(&Version::new(0, 16, 2)),
            BumpLevel::Minor
        );
        assert_eq!(
            breaking_bump_level(&Version::new(1, 2, 0)),
            BumpLevel::Major
        );
    }

    #[test]
    fn validates_renders_and_parses_tag_templates() {
        assert_eq!(
            TagTemplate::default().render("sendoff", &Version::new(0, 1, 0)),
            String::from("0.1.0")
        );
        assert_eq!(
            TagTemplate::new("v{version}").map(|t| t.render("sendoff", &Version::new(0, 1, 0))),
            Ok(String::from("v0.1.0"))
        );
        assert_eq!(
            TagTemplate::new("{name}-{version}")
                .map(|t| t.render("sendoff", &Version::new(0, 1, 0))),
            Ok(String::from("sendoff-0.1.0"))
        );

        let v_tmpl = TagTemplate::new("v{version}");
        assert_eq!(
            v_tmpl
                .as_ref()
                .map(|t| t.parse_version("sendoff", "v1.2.3")),
            Ok(Some(Version::new(1, 2, 3)))
        );
        assert_eq!(
            v_tmpl.as_ref().map(|t| t.parse_version("sendoff", "1.2.3")),
            Ok(None)
        );

        let named_tmpl = TagTemplate::new("{name}-{version}");
        assert_eq!(
            named_tmpl
                .as_ref()
                .map(|t| t.parse_version("sendoff", "sendoff-1.2.3-rc.1")),
            Ok(Some(
                Version::parse("1.2.3-rc.1").unwrap_or_else(|_| Version::new(0, 0, 0))
            ))
        );

        assert_eq!(
            TagTemplate::new("release-{name}"),
            Err(VersionError::InvalidTagTemplate(String::from(
                "release-{name}"
            )))
        );
        assert_eq!(
            TagTemplate::new("{{{ {name} - {version} }}}")
                .map(|t| t.render("sendoff", &Version::new(0, 1, 0))),
            Ok(String::from("{{{ sendoff - 0.1.0 }}}"))
        );
    }

    #[test]
    fn validates_and_renders_release_name_templates() {
        assert_eq!(
            ReleaseNameTemplate::default().render("sendoff", &Version::new(0, 1, 0), "v0.1.0"),
            String::from("sendoff 0.1.0")
        );
        assert_eq!(
            ReleaseNameTemplate::new("{name} ({tag})").map(|t| t.render(
                "sendoff",
                &Version::new(0, 1, 0),
                "v0.1.0"
            )),
            Ok(String::from("sendoff (v0.1.0)"))
        );
        assert_eq!(
            ReleaseNameTemplate::new("{{{ {name} - {version} }}}").map(|t| t.render(
                "sendoff",
                &Version::new(0, 1, 0),
                "v0.1.0"
            )),
            Ok(String::from("{{{ sendoff - 0.1.0 }}}"))
        );
        assert_eq!(
            ReleaseNameTemplate::new("   "),
            Err(VersionError::InvalidReleaseNameTemplate(String::from(
                "   "
            )))
        );
    }

    #[test]
    fn finds_tag_or_reports_actionable_hint() {
        let bare = TagTemplate::default();
        let tags = vec![String::from("0.1.0"), String::from("0.2.0")];
        assert_eq!(
            find_tag(&bare, "sendoff", &Version::new(0, 2, 0), &tags),
            Ok(String::from("0.2.0"))
        );

        let v_tags = vec![String::from("v0.1.0"), String::from("v0.2.0")];
        assert_eq!(
            find_tag(&bare, "sendoff", &Version::new(0, 2, 0), &v_tags),
            Err(VersionError::MissingTag {
                expected: String::from("0.2.0"),
                hint: Some(String::from(
                    "found tag \"v0.2.0\"; consider setting tag-template to \"v{version}\""
                )),
            })
        );

        assert_eq!(
            find_tag(&bare, "sendoff", &Version::new(0, 2, 0), &[]),
            Err(VersionError::MissingTag {
                expected: String::from("0.2.0"),
                hint: None,
            })
        );
    }

    #[test]
    fn detects_mismatched_version_tags_except_on_initial_publish() {
        let bare = TagTemplate::default();
        assert_eq!(
            detect_mismatched_version_tags(&bare, "sendoff", &[]),
            Vec::<String>::new()
        );
        assert_eq!(
            detect_mismatched_version_tags(
                &bare,
                "sendoff",
                &[String::from("0.1.0"), String::from("v0.2.0")],
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            detect_mismatched_version_tags(
                &bare,
                "sendoff",
                &[String::from("v0.1.0"), String::from("notes")],
            ),
            vec![String::from("v0.1.0")]
        );
    }

    #[test]
    fn evaluates_is_latest_stable_for_backports_prereleases_and_retries() {
        let existing = vec![
            Version::new(1, 2, 0),
            Version::new(2, 0, 0),
            Version::parse("3.0.0-alpha.1").unwrap_or_else(|_| Version::new(0, 0, 0)),
        ];

        assert!(is_latest_stable(&Version::new(2, 1, 0), &existing));
        assert!(is_latest_stable(&Version::new(2, 0, 0), &existing));
        assert!(!is_latest_stable(&Version::new(1, 2, 1), &existing));
        assert!(!is_latest_stable(
            &Version::parse("2.1.0-rc.1").unwrap_or_else(|_| Version::new(0, 0, 0)),
            &existing,
        ));
    }
}
