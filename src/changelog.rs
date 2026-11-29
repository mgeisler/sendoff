//! Extraction and updates for Markdown changelog files.

use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use thiserror::Error;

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
}
