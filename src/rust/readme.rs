//! `README.md` dependency snippet and `docs.rs` URL updates.

use std::fs;
use std::ops::Range;
use std::path::Path;

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use semver::Version;
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::rust::RustError;

/// Format `new_version` matching the precision of `existing`:
/// preserve `major` (`"1"`) or `major.minor` (`"0.15"`) shorthand
/// when `existing` uses that precision and `new_version` is a
/// non-prerelease version where the shorthand is non-zero; otherwise
/// use the full SemVer string.
fn format_readme_version(existing: &str, new_version: &Version) -> String {
    let mut numeric_components = 0;
    let mut all_numeric = true;
    for part in existing.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            all_numeric = false;
            break;
        }
        numeric_components += 1;
    }
    if all_numeric && new_version.pre.is_empty() {
        match numeric_components {
            1 if new_version.major > 0 => return new_version.major.to_string(),
            2 if new_version.major > 0 || new_version.minor > 0 => {
                return format!("{}.{}", new_version.major, new_version.minor);
            }
            _ => {}
        }
    }
    new_version.to_string()
}

fn replace_string_value(value: &mut Value, new_version: &Version) -> bool {
    let Some(existing) = value.as_str() else {
        return false;
    };
    let target = format_readme_version(existing, new_version);
    let decor = value.decor().clone();
    let mut replacement = Value::from(target);
    *replacement.decor_mut() = decor;
    *value = replacement;
    true
}

fn rewrite_toml_table(table: &mut Table, crate_name: &str, new_version: &Version) -> bool {
    let mut changed = false;
    for (key, item) in table.iter_mut() {
        if key == crate_name {
            if let Some(value) = item.as_value_mut() {
                if let Some(inline) = value.as_inline_table_mut() {
                    if let Some(version_val) = inline.get_mut("version") {
                        changed |= replace_string_value(version_val, new_version);
                    }
                } else {
                    changed |= replace_string_value(value, new_version);
                }
            } else if let Some(subtable) = item.as_table_mut() {
                if let Some(version_val) = subtable.get_mut("version").and_then(Item::as_value_mut)
                {
                    changed |= replace_string_value(version_val, new_version);
                }
            }
        } else if let Some(subtable) = item.as_table_mut() {
            changed |= rewrite_toml_table(subtable, crate_name, new_version);
        }
    }
    changed
}

fn rewrite_toml_snippet(raw: &str, crate_name: &str, new_version: &Version) -> Option<String> {
    let mut doc: DocumentMut = raw.parse().ok()?;
    if rewrite_toml_table(doc.as_table_mut(), crate_name, new_version) {
        Some(doc.to_string())
    } else {
        None
    }
}

fn rewrite_docs_rs_urls(text: &str, crate_name: &str, new_version: &Version) -> String {
    let needle = format!("https://docs.rs/{crate_name}/");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(pos) = rest.find(&needle) {
        out.push_str(&rest[..pos + needle.len()]);
        let after = &rest[pos + needle.len()..];
        if after.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            if let Some(slash_idx) = after.find('/') {
                let existing = &after[..slash_idx];
                out.push_str(&format_readme_version(existing, new_version));
                rest = &after[slash_idx..];
                continue;
            }
        }
        rest = after;
    }

    out.push_str(rest);
    out
}

fn is_toml_info_string(info: &str) -> bool {
    let lang = info.trim();
    lang == "toml" || lang.starts_with("toml,") || lang.starts_with("toml ")
}

struct ActiveCodeBlock {
    range: Range<usize>,
    is_toml: bool,
    body_range: Option<Range<usize>>,
    contiguous: bool,
}

/// Rewrite TOML dependency snippets and versioned `docs.rs` URLs for
/// `crate_name` in `README.md` content to `new_version`.
///
/// # Examples
///
/// ```
/// use semver::Version;
/// use sendoff::rust::readme;
///
/// let input = concat!(
///     "```toml\n",
///     r#"textwrap = "0.15""#, "\n",
///     "```\n",
///     "https://docs.rs/textwrap/0.15/textwrap/\n",
/// );
/// assert_eq!(
///     readme::update_content(input, "textwrap", &Version::new(0, 16, 1)),
///     concat!(
///         "```toml\n",
///         r#"textwrap = "0.16""#, "\n",
///         "```\n",
///         "https://docs.rs/textwrap/0.16/textwrap/\n",
///     ),
/// );
/// ```
pub fn update_content(content: &str, crate_name: &str, new_version: &Version) -> String {
    let mut out = String::with_capacity(content.len());
    let mut cursor = 0;
    let mut active_block: Option<ActiveCodeBlock> = None;

    for (event, range) in Parser::new(content).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let is_toml = match kind {
                    CodeBlockKind::Fenced(info) => is_toml_info_string(&info),
                    CodeBlockKind::Indented => false,
                };
                active_block = Some(ActiveCodeBlock {
                    range,
                    is_toml,
                    body_range: None,
                    contiguous: true,
                });
            }
            Event::Text(_) => {
                if let Some(block) = &mut active_block {
                    match &mut block.body_range {
                        None => block.body_range = Some(range),
                        Some(body) if body.end == range.start => body.end = range.end,
                        Some(_) => block.contiguous = false,
                    }
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                let Some(block) = active_block.take() else {
                    continue;
                };
                if block.range.start > cursor {
                    out.push_str(&rewrite_docs_rs_urls(
                        &content[cursor..block.range.start],
                        crate_name,
                        new_version,
                    ));
                }

                let rewritten = if block.is_toml && block.contiguous {
                    block.body_range.as_ref().and_then(|body| {
                        rewrite_toml_snippet(&content[body.clone()], crate_name, new_version)
                            .map(|text| (body.clone(), text))
                    })
                } else {
                    None
                };

                if let Some((body, text)) = rewritten {
                    out.push_str(&content[block.range.start..body.start]);
                    out.push_str(&text);
                    out.push_str(&content[body.end..block.range.end]);
                } else {
                    out.push_str(&content[block.range.clone()]);
                }

                cursor = block.range.end;
            }
            _ => {}
        }
    }

    if cursor < content.len() {
        out.push_str(&rewrite_docs_rs_urls(
            &content[cursor..],
            crate_name,
            new_version,
        ));
    }

    out
}

/// Update `README.md` in `repo_root` when it exists and contains
/// matching dependency snippets or versioned `docs.rs` URLs.
pub fn update(
    repo_root: &Path,
    crate_name: &str,
    new_version: &Version,
) -> Result<bool, RustError> {
    let readme_path = repo_root.join("README.md");
    if !readme_path.is_file() {
        return Ok(false);
    }

    let original = fs::read_to_string(&readme_path)?;
    let updated = update_content(&original, crate_name, new_version);
    if updated == original {
        return Ok(false);
    }

    fs::write(&readme_path, updated)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_readme_rewrites_matching_snippets_and_docs_urls() {
        let input = textwrap::dedent(
            r#"
            # textwrap

            Add this to your `Cargo.toml`:

            ```toml
            [dependencies]
            textwrap = "0.15"
            textwrap-macros = "0.1"
            ```

            Or with features:

            ```toml
            [dependencies]
            textwrap = { version = "0.15.2", features = ["smawk"] } # pinned
            ```

            Or as a subtable:

            ```toml
            [dependencies.textwrap]
            version = "0.15"
            ```

            Docs:
            - [docs](https://docs.rs/textwrap/0.15/textwrap/)
            - [pinned](https://docs.rs/textwrap/0.15.2/textwrap/)
            - [latest](https://docs.rs/textwrap/latest/textwrap/)
            - [root](https://docs.rs/textwrap/)
            - [other](https://docs.rs/textwrap-macros/0.1/textwrap_macros/)

            ```rust
            let textwrap = "0.15";
            ```
            "#,
        );
        assert_eq!(
            update_content(&input, "textwrap", &Version::new(0, 16, 1)),
            textwrap::dedent(
                r#"
                # textwrap

                Add this to your `Cargo.toml`:

                ```toml
                [dependencies]
                textwrap = "0.16"
                textwrap-macros = "0.1"
                ```

                Or with features:

                ```toml
                [dependencies]
                textwrap = { version = "0.16.1", features = ["smawk"] } # pinned
                ```

                Or as a subtable:

                ```toml
                [dependencies.textwrap]
                version = "0.16"
                ```

                Docs:
                - [docs](https://docs.rs/textwrap/0.16/textwrap/)
                - [pinned](https://docs.rs/textwrap/0.16.1/textwrap/)
                - [latest](https://docs.rs/textwrap/latest/textwrap/)
                - [root](https://docs.rs/textwrap/)
                - [other](https://docs.rs/textwrap-macros/0.1/textwrap_macros/)

                ```rust
                let textwrap = "0.15";
                ```
                "#,
            ),
        );

        let major_only = textwrap::dedent(
            r#"
            ```toml
            [dependencies]
            tokio = "1"
            ```
            https://docs.rs/tokio/1/tokio/
            "#,
        );
        assert_eq!(
            update_content(&major_only, "tokio", &Version::new(2, 1, 0)),
            textwrap::dedent(
                r#"
                ```toml
                [dependencies]
                tokio = "2"
                ```
                https://docs.rs/tokio/2/tokio/
                "#,
            ),
        );
    }
}
