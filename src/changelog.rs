//! Extraction and updates for Markdown changelog files.

use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use thiserror::Error;

/// Pull request entry rendered into a draft changelog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestEntry {
    /// Pull request number.
    pub number: u64,
    /// Web URL of the pull request.
    pub url: String,
    /// Pull request title.
    pub title: String,
}

/// Format a single pull request as a Markdown bullet wrapped at
/// 80 columns.
///
/// # Examples
///
/// ```
/// use sendoff::changelog::{PullRequestEntry, format_pr_entry};
///
/// let pr = PullRequestEntry {
///     number: 42,
///     url: String::from("https://github.com/mgeisler/sendoff/pull/42"),
///     title: String::from("Add version targeting and tag templates"),
/// };
/// assert_eq!(
///     format_pr_entry(&pr),
///     concat!(
///         "- [#42](https://github.com/mgeisler/sendoff/pull/42): Add version targeting and\n",
///         "  tag templates",
///     ),
/// );
/// ```
pub fn format_pr_entry(pr: &PullRequestEntry) -> String {
    // Use `AsciiSpace` and `NoHyphenation` so long Markdown links are
    // never split at `/` (UAX #14) or `-` across lines.
    let options = textwrap::Options::new(80)
        .initial_indent("- ")
        .subsequent_indent("  ")
        .word_separator(textwrap::WordSeparator::AsciiSpace)
        .word_splitter(textwrap::WordSplitter::NoHyphenation)
        .break_words(false);
    let line = format!("[#{}]({}): {}", pr.number, pr.url, pr.title.trim());
    textwrap::fill(&line, options)
}

/// Format a list of pull requests into a draft changelog section body.
///
/// # Examples
///
/// ```
/// use sendoff::changelog::{PullRequestEntry, format_draft_body};
///
/// let prs = [
///     PullRequestEntry {
///         number: 1,
///         url: String::from("https://github.com/org/repo/pull/1"),
///         title: String::from("First"),
///     },
///     PullRequestEntry {
///         number: 2,
///         url: String::from("https://github.com/org/repo/pull/2"),
///         title: String::from("Second"),
///     },
/// ];
/// assert_eq!(
///     format_draft_body(&prs),
///     concat!(
///         "- [#1](https://github.com/org/repo/pull/1): First\n",
///         "- [#2](https://github.com/org/repo/pull/2): Second",
///     ),
/// );
/// ```
pub fn format_draft_body(prs: &[PullRequestEntry]) -> String {
    let mut entries = Vec::with_capacity(prs.len());
    for pr in prs {
        entries.push(format_pr_entry(pr));
    }
    entries.join("\n")
}

/// Error returned by changelog operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChangelogError {
    /// Heading prefix must consist of 1 to 6 `#` characters.
    #[error("invalid Markdown heading level: {0:?}")]
    InvalidHeadingLevel(String),
    /// Requested version section was not found in the changelog.
    #[error("version {0:?} not found in changelog")]
    VersionNotFound(String),
}

struct Heading {
    level: HeadingLevel,
    title: String,
    span: Range<usize>,
}

fn validate_heading_level(heading_level: &str) -> Result<HeadingLevel, ChangelogError> {
    match heading_level {
        "#" => Ok(HeadingLevel::H1),
        "##" => Ok(HeadingLevel::H2),
        "###" => Ok(HeadingLevel::H3),
        "####" => Ok(HeadingLevel::H4),
        "#####" => Ok(HeadingLevel::H5),
        "######" => Ok(HeadingLevel::H6),
        _ => Err(ChangelogError::InvalidHeadingLevel(String::from(
            heading_level,
        ))),
    }
}

fn parse_headings(content: &str) -> Vec<Heading> {
    let mut headings = Vec::new();
    let mut current: Option<(HeadingLevel, Range<usize>, String)> = None;

    for (event, range) in Parser::new(content).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                current = Some((level, range, String::new()));
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, _, title)) = &mut current {
                    title.push_str(&text);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, span, title)) = current.take() {
                    headings.push(Heading {
                        level,
                        title: String::from(title.trim()),
                        span,
                    });
                }
            }
            _ => {}
        }
    }

    headings
}

fn matches_version_title(title: &str, version: &str) -> bool {
    let Some(rest) = title.strip_prefix("Version ") else {
        return false;
    };
    let Some(after) = rest.strip_prefix(version) else {
        return false;
    };
    after.is_empty()
        || after.starts_with(' ')
        || after.starts_with('(')
        || after.starts_with("—")
        || after.starts_with('-')
}

fn is_version_heading(title: &str) -> bool {
    title.starts_with("Version ")
}

fn is_unreleased_heading(title: &str) -> bool {
    title.eq_ignore_ascii_case("Unreleased")
}

fn find_section_end(
    headings: &[Heading],
    start_idx: usize,
    target_level: HeadingLevel,
    content_len: usize,
) -> usize {
    for heading in &headings[start_idx + 1..] {
        if heading.level <= target_level {
            return heading.span.start;
        }
    }
    content_len
}

/// Extract the body of `<heading_level> Version <version>` from
/// `content`.
///
/// The returned string trims leading and trailing blank lines and
/// excludes the heading line itself.
pub fn extract(
    content: &str,
    version: &str,
    heading_level: &str,
) -> Result<String, ChangelogError> {
    let target_level = validate_heading_level(heading_level)?;
    let headings = parse_headings(content);

    for (idx, heading) in headings.iter().enumerate() {
        if heading.level == target_level && matches_version_title(&heading.title, version) {
            let body_start = heading.span.end;
            let body_end = find_section_end(&headings, idx, target_level, content.len());
            return Ok(String::from(content[body_start..body_end].trim()));
        }
    }

    Err(ChangelogError::VersionNotFound(String::from(version)))
}

fn format_section(heading_level: &str, version: &str, date: Option<&str>, body: &str) -> String {
    let heading = match date {
        Some(d) if !d.is_empty() => format!("{heading_level} Version {version} ({d})"),
        _ => format!("{heading_level} Version {version}"),
    };
    let trimmed_body = body.trim();
    if trimmed_body.is_empty() {
        format!("{heading}\n")
    } else {
        format!("{heading}\n\n{trimmed_body}\n")
    }
}

/// Insert or update a version section in `content`.
///
/// Placement follows this precedence:
/// - Replace an existing `<heading_level> Version <version>` section.
/// - Replace an existing `<heading_level> Unreleased` section.
/// - Insert before the first `<heading_level> Version ...` heading.
/// - Insert directly under a `## Changelog` heading (for `README.md`).
/// - Append at the end of `content`.
pub fn update(
    content: &str,
    version: &str,
    date: Option<&str>,
    body: &str,
    heading_level: &str,
) -> Result<String, ChangelogError> {
    let target_level = validate_heading_level(heading_level)?;
    let section = format_section(heading_level, version, date, body);
    let headings = parse_headings(content);

    for (idx, heading) in headings.iter().enumerate() {
        if heading.level == target_level && matches_version_title(&heading.title, version) {
            let end = find_section_end(&headings, idx, target_level, content.len());
            return Ok(reassemble(
                &content[..heading.span.start],
                &section,
                &content[end..],
            ));
        }
    }

    for (idx, heading) in headings.iter().enumerate() {
        if heading.level == target_level && is_unreleased_heading(&heading.title) {
            let end = find_section_end(&headings, idx, target_level, content.len());
            return Ok(reassemble(
                &content[..heading.span.start],
                &section,
                &content[end..],
            ));
        }
    }

    for heading in &headings {
        if heading.level == target_level && is_version_heading(&heading.title) {
            let pos = heading.span.start;
            return Ok(reassemble(&content[..pos], &section, &content[pos..]));
        }
    }

    for heading in &headings {
        if heading.level < target_level && heading.title.eq_ignore_ascii_case("Changelog") {
            let pos = heading.span.end;
            return Ok(reassemble(&content[..pos], &section, &content[pos..]));
        }
    }

    Ok(reassemble(content, &section, ""))
}

fn ends_with_bullet_list(section_body: &str) -> bool {
    let mut last_end = None;
    for event in Parser::new(section_body) {
        if let Event::End(tag_end) = event {
            last_end = Some(tag_end);
        }
    }
    matches!(last_end, Some(TagEnd::List(false)))
}

/// Append `entry` to an existing `<heading_level> Version <version>`
/// section without modifying curated prose above it.
///
/// # Examples
///
/// ```
/// use sendoff::changelog::append_to_version;
///
/// let doc = concat!(
///     "# Changelog\n\n",
///     "## Version 0.2.0 (2026-11-22)\n\n",
///     "- Initial feature\n",
/// );
/// let updated = append_to_version(doc, "0.2.0", "- Stabilization fix", "##")?;
/// assert_eq!(
///     updated,
///     concat!(
///         "# Changelog\n\n",
///         "## Version 0.2.0 (2026-11-22)\n\n",
///         "- Initial feature\n",
///         "- Stabilization fix\n",
///     ),
/// );
/// # Ok::<(), sendoff::changelog::ChangelogError>(())
/// ```
pub fn append_to_version(
    content: &str,
    version: &str,
    entry: &str,
    heading_level: &str,
) -> Result<String, ChangelogError> {
    let target_level = validate_heading_level(heading_level)?;
    let headings = parse_headings(content);

    for (idx, heading) in headings.iter().enumerate() {
        if heading.level != target_level || !matches_version_title(&heading.title, version) {
            continue;
        }

        let section_end = find_section_end(&headings, idx, target_level, content.len());
        let heading_line = content[heading.span.clone()].trim_end();
        let existing_body = content[heading.span.end..section_end].trim();
        let entry_trimmed = entry.trim();

        let mut section = String::from(heading_line);
        section.push('\n');
        if !existing_body.is_empty() {
            section.push('\n');
            section.push_str(existing_body);
            if !entry_trimmed.is_empty() {
                if ends_with_bullet_list(existing_body) {
                    section.push('\n');
                } else {
                    section.push_str("\n\n");
                }
                section.push_str(entry_trimmed);
            }
            section.push('\n');
        } else if !entry_trimmed.is_empty() {
            section.push('\n');
            section.push_str(entry_trimmed);
            section.push('\n');
        }

        return Ok(reassemble(
            &content[..heading.span.start],
            &section,
            &content[section_end..],
        ));
    }

    Err(ChangelogError::VersionNotFound(String::from(version)))
}

fn reassemble(before: &str, section: &str, after: &str) -> String {
    let before_trimmed = before.trim_end();
    let after_trimmed = after.trim_start_matches(['\r', '\n']);

    let mut out = String::new();
    if !before_trimmed.is_empty() {
        out.push_str(before_trimmed);
        out.push_str("\n\n");
    }
    out.push_str(section.trim_end());
    out.push('\n');
    if !after_trimmed.is_empty() {
        out.push('\n');
        out.push_str(after_trimmed);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CHANGELOG: &str = "\
# Changelog

## Version 0.2.0 (2026-11-22)

- Second feature.

### Details

Nested heading stays inside 0.2.0.

## Version 0.1.0 (2026-10-01)

- Initial release.
";

    #[test]
    fn extract_returns_section_including_subheadings() {
        assert_eq!(
            extract(SAMPLE_CHANGELOG, "0.2.0", "##"),
            Ok(String::from(
                "- Second feature.\n\n### Details\n\nNested heading stays inside 0.2.0."
            ))
        );
    }

    #[test]
    fn extract_ignores_headings_inside_code_blocks() {
        let input = "\
# Changelog

## Version 0.2.0 (2026-11-22)

Example snippet:

```markdown
## Version 0.1.0 (2026-10-01)
# shell comment
```

Trailing note.

## Version 0.1.0 (2026-10-01)

- Real 0.1.0 release.
";
        assert_eq!(
            extract(input, "0.2.0", "##"),
            Ok(String::from(
                "Example snippet:\n\n```markdown\n## Version 0.1.0 (2026-10-01)\n# shell comment\n```\n\nTrailing note."
            ))
        );
        assert_eq!(
            extract(input, "0.1.0", "##"),
            Ok(String::from("- Real 0.1.0 release."))
        );
    }

    #[test]
    fn extract_returns_last_section() {
        assert_eq!(
            extract(SAMPLE_CHANGELOG, "0.1.0", "##"),
            Ok(String::from("- Initial release."))
        );
    }

    #[test]
    fn extract_missing_version_returns_error() {
        assert_eq!(
            extract(SAMPLE_CHANGELOG, "9.9.9", "##"),
            Err(ChangelogError::VersionNotFound(String::from("9.9.9")))
        );
    }

    #[test]
    fn extract_rejects_invalid_heading_level() {
        assert_eq!(
            extract(SAMPLE_CHANGELOG, "0.1.0", "=="),
            Err(ChangelogError::InvalidHeadingLevel(String::from("==")))
        );
    }

    #[test]
    fn update_replaces_unreleased_section() {
        let input = "\
# Changelog

## Unreleased

- Draft note.

## Version 0.1.0 (2026-10-01)

- Initial release.
";
        assert_eq!(
            update(input, "0.2.0", Some("2026-11-22"), "- Shipped.", "##"),
            Ok(String::from(
                "\
# Changelog

## Version 0.2.0 (2026-11-22)

- Shipped.

## Version 0.1.0 (2026-10-01)

- Initial release.
"
            ))
        );
    }

    #[test]
    fn update_inserts_before_first_version() {
        let input = "\
# Changelog

## Version 0.1.0 (2026-10-01)

- Initial release.
";
        assert_eq!(
            update(input, "0.2.0", Some("2026-11-22"), "- New feature.", "##"),
            Ok(String::from(
                "\
# Changelog

## Version 0.2.0 (2026-11-22)

- New feature.

## Version 0.1.0 (2026-10-01)

- Initial release.
"
            ))
        );
    }

    #[test]
    fn update_inserts_under_readme_changelog_heading() {
        let input = "\
# My Crate

Some intro.

## Changelog

## License

MIT
";
        assert_eq!(
            update(
                input,
                "0.1.0",
                Some("2026-11-22"),
                "- First release.",
                "###"
            ),
            Ok(String::from(
                "\
# My Crate

Some intro.

## Changelog

### Version 0.1.0 (2026-11-22)

- First release.

## License

MIT
"
            ))
        );
    }

    #[test]
    fn format_pr_entry_wraps_at_80_columns_without_breaking_urls() {
        let short = PullRequestEntry {
            number: 42,
            url: String::from("https://github.com/mgeisler/sendoff/pull/42"),
            title: String::from("Add version targeting"),
        };
        assert_eq!(
            format_pr_entry(&short),
            "- [#42](https://github.com/mgeisler/sendoff/pull/42): Add version targeting",
        );

        let long = PullRequestEntry {
            number: 123,
            url: String::from("https://github.com/mgeisler/sendoff/pull/123"),
            title: String::from(
                "Implement comprehensive fail-closed publish guards and recovery checks",
            ),
        };
        assert_eq!(
            format_pr_entry(&long),
            concat!(
                "- [#123](https://github.com/mgeisler/sendoff/pull/123): Implement comprehensive\n",
                "  fail-closed publish guards and recovery checks",
            ),
        );

        let long_url = PullRequestEntry {
            number: 999,
            url: String::from(
                "https://github.com/organization-with-a-very-long-name/repository-with-a-very-long-name/pull/999",
            ),
            title: String::from("Fix bug"),
        };
        assert_eq!(
            format_pr_entry(&long_url),
            concat!(
                "- [#999](https://github.com/organization-with-a-very-long-name/repository-with-a-very-long-name/pull/999):\n",
                "  Fix bug",
            ),
        );
    }

    #[test]
    fn format_draft_body_joins_entries() {
        let prs = [
            PullRequestEntry {
                number: 1,
                url: String::from("https://github.com/org/repo/pull/1"),
                title: String::from("First"),
            },
            PullRequestEntry {
                number: 2,
                url: String::from("https://github.com/org/repo/pull/2"),
                title: String::from("Second"),
            },
        ];
        assert_eq!(
            format_draft_body(&prs),
            concat!(
                "- [#1](https://github.com/org/repo/pull/1): First\n",
                "- [#2](https://github.com/org/repo/pull/2): Second",
            ),
        );
    }

    #[test]
    fn append_to_version_handles_bullets_prose_and_empty_sections() {
        let bullet_doc = "\
# Changelog

## Version 0.2.0 (2026-11-22)

Curated summary paragraph.

- [#1](https://github.com/org/repo/pull/1): Initial feature

## Version 0.1.0 (2026-10-01)

- Initial release.
";
        assert_eq!(
            append_to_version(
                bullet_doc,
                "0.2.0",
                "- [#2](https://github.com/org/repo/pull/2): Stabilization fix",
                "##",
            ),
            Ok(String::from(
                "\
# Changelog

## Version 0.2.0 (2026-11-22)

Curated summary paragraph.

- [#1](https://github.com/org/repo/pull/1): Initial feature
- [#2](https://github.com/org/repo/pull/2): Stabilization fix

## Version 0.1.0 (2026-10-01)

- Initial release.
"
            ))
        );

        let prose_doc = "\
# My Crate

## Changelog

### Version 0.2.0 (2026-11-22)

Curated release summary without bullets.

### Version 0.1.0 (2026-10-01)

- Initial release.
";
        assert_eq!(
            append_to_version(
                prose_doc,
                "0.2.0",
                "- [#3](https://github.com/org/repo/pull/3): Follow-up",
                "###",
            ),
            Ok(String::from(
                "\
# My Crate

## Changelog

### Version 0.2.0 (2026-11-22)

Curated release summary without bullets.

- [#3](https://github.com/org/repo/pull/3): Follow-up

### Version 0.1.0 (2026-10-01)

- Initial release.
"
            ))
        );

        let empty_doc = "\
# Changelog

## Version 0.2.0 (2026-11-22)

## Version 0.1.0 (2026-10-01)

- Initial release.
";
        assert_eq!(
            append_to_version(
                empty_doc,
                "0.2.0",
                "- [#4](https://github.com/org/repo/pull/4): Added note",
                "##",
            ),
            Ok(String::from(
                "\
# Changelog

## Version 0.2.0 (2026-11-22)

- [#4](https://github.com/org/repo/pull/4): Added note

## Version 0.1.0 (2026-10-01)

- Initial release.
"
            ))
        );

        assert_eq!(
            append_to_version(empty_doc, "9.9.9", "- Note", "##"),
            Err(ChangelogError::VersionNotFound(String::from("9.9.9")))
        );
    }
}
