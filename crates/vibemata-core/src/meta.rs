//! What a note contains, for the vault index (ADR-0011): front matter, tags,
//! headings, block IDs and links, as written.
//!
//! [`note_meta`] parses with the same parser and extensions as the editor
//! ([`crate::markdown`]), so the index and the editor read notes the same way.
//! Links are not resolved here; the index resolves them when queried.

use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Parser, Tag};
use serde::{Deserialize, Serialize};
use yaml_rust2::parser::{Event as YamlEvent, Parser as YamlParser};
use yaml_rust2::scanner::TScalarStyle;

use crate::markdown::{find_tags, heading_level, parser_options, without_line_break};

/// Front matter larger than this is ignored (ADR-0011).
pub const MAX_FRONT_MATTER_BYTES: usize = 64 * 1024;

/// Everything the index needs from one note. Ranges are UTF-8 byte offsets into
/// the text passed to [`note_meta`], always on `char` boundaries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteMeta {
    /// Front-matter `title`.
    pub title: Option<String>,
    /// Front-matter `aliases`.
    pub aliases: Vec<String>,
    /// Front-matter and inline tags without `#`, in order of appearance, each once.
    pub tags: Vec<String>,
    /// Front-matter `created` and `updated`, as written.
    pub created: Option<String>,
    pub updated: Option<String>,
    pub headings: Vec<Heading>,
    pub blocks: Vec<BlockId>,
    pub links: Vec<Link>,
    /// Why the front matter was ignored, if it was.
    pub front_matter_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heading {
    /// 1 to 6.
    pub level: u8,
    /// The heading's text without Markdown syntax.
    pub text: String,
    /// The whole heading, without its line break.
    pub range: Range<usize>,
}

/// A block ID: `^id` at the end of a paragraph or list item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockId {
    /// Without `^`.
    pub id: String,
    /// The `^id` itself.
    pub range: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkSyntax {
    /// `[[target]]`, `![[target]]` (Obsidian).
    Wiki,
    /// `[label](destination)`, `![alt](destination)`, `<https://…>`.
    Markdown,
}

/// A link as written; see vault format §5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub syntax: LinkSyntax,
    /// `![[…]]` or `![…](…)`.
    pub embed: bool,
    /// Before the first `#`. Empty for a link within the note (`[[#Heading]]`).
    /// Markdown destinations are not percent-decoded yet.
    pub target: String,
    /// After the first `#`, without it: `Heading`, `A#B`, `^block`.
    pub subpath: Option<String>,
    /// Wiki-link label after `|`, or the text of a Markdown link.
    pub label: Option<String>,
    /// The whole link, including brackets.
    pub range: Range<usize>,
}

/// Extracts what the index needs from a note's text. Never fails: invalid
/// front matter is reported in [`NoteMeta::front_matter_error`] and skipped.
pub fn note_meta(text: &str) -> NoteMeta {
    let offset = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let source = &text[offset..];
    let shift = |range: Range<usize>| range.start + offset..range.end + offset;
    let mut meta = NoteMeta::default();
    let mut tags = Vec::new();
    let mut stack: Vec<Open> = Vec::new();

    for (event, range) in Parser::new_ext(source, parser_options()).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                let kind = match tag {
                    Tag::Heading { level, .. } => Kind::Heading { level: heading_level(level), text: String::new() },
                    Tag::Link { link_type, dest_url, .. } => Kind::link(link_type, &dest_url, false),
                    Tag::Image { link_type, dest_url, .. } => Kind::link(link_type, &dest_url, true),
                    Tag::MetadataBlock(_) => Kind::FrontMatter(String::new()),
                    Tag::CodeBlock(_) | Tag::HtmlBlock => Kind::Opaque,
                    Tag::Paragraph | Tag::Item => Kind::Block { text_end: None },
                    _ => Kind::Other,
                };
                stack.push(Open { kind, range });
            }
            Event::End(_) => {
                let Some(open) = stack.pop() else { continue };
                match open.kind {
                    Kind::Heading { level, text } => meta.headings.push(Heading {
                        level,
                        text: text.trim().to_string(),
                        range: shift(without_line_break(source, &open.range)),
                    }),
                    Kind::Link { syntax, embed, destination, has_label, label } => {
                        let (target, subpath) = match destination.split_once('#') {
                            Some((target, subpath)) => (target.to_string(), Some(subpath.to_string())),
                            None => (destination, None),
                        };
                        let label = match syntax {
                            LinkSyntax::Wiki if !has_label => None,
                            _ => Some(label.trim().to_string()).filter(|label| !label.is_empty()),
                        };
                        meta.links.push(Link { syntax, embed, target, subpath, label, range: shift(open.range) });
                    }
                    Kind::FrontMatter(yaml) => read_front_matter(&yaml, &mut meta, &mut tags),
                    Kind::Block { text_end: Some(end) } => {
                        if let Some(block) = trailing_block_id(source, open.range.start..end) {
                            meta.blocks.push(BlockId { id: source[block.start + 1..block.end].to_string(), range: shift(block) });
                        }
                    }
                    Kind::Block { text_end: None } | Kind::Opaque | Kind::Other => {}
                }
            }
            Event::Text(content) => {
                if let Some(Open { kind: Kind::FrontMatter(yaml), .. }) = stack.last_mut() {
                    yaml.push_str(&content);
                    continue;
                }
                if stack.iter().any(|open| matches!(open.kind, Kind::Opaque | Kind::FrontMatter(_))) {
                    continue;
                }
                for tag in find_tags(source, range.clone()) {
                    tags.push(source[tag.start + 1..tag.end].to_string());
                }
                // Use the same plain-text delimiters as the editor. Escapes
                // and entities can give the decoded event different offsets.
                if content.contains("==") && source[range.clone()] == *content {
                    let mut start = range.start;
                    for mark in crate::markdown::highlights(source, range.clone()) {
                        append_text(&mut stack, &source[start..mark.start]);
                        append_text(&mut stack, &source[mark.start + 2..mark.end - 2]);
                        start = mark.end;
                    }
                    append_text(&mut stack, &source[start..range.end]);
                } else {
                    append_text(&mut stack, &content);
                }
                if let Some(Kind::Block { text_end }) =
                    stack.iter_mut().rev().map(|open| &mut open.kind).find(|kind| matches!(kind, Kind::Block { .. }))
                {
                    *text_end = Some(range.end);
                }
            }
            Event::Code(content) => append_text(&mut stack, &content),
            Event::SoftBreak | Event::HardBreak => append_text(&mut stack, " "),
            _ => {}
        }
    }
    for tag in tags {
        if !meta.tags.contains(&tag) {
            meta.tags.push(tag);
        }
    }
    meta
}

/// An element whose end has not been reached yet.
struct Open {
    kind: Kind,
    range: Range<usize>,
}

enum Kind {
    Heading { level: u8, text: String },
    Link { syntax: LinkSyntax, embed: bool, destination: String, has_label: bool, label: String },
    /// The YAML collected so far.
    FrontMatter(String),
    /// Code and HTML blocks: no tags or text are taken from inside.
    Opaque,
    /// A paragraph or list item, which may end with a block ID. `text_end` is the
    /// end of its last text.
    Block { text_end: Option<usize> },
    Other,
}

impl Kind {
    fn link(link_type: LinkType, destination: &str, embed: bool) -> Self {
        let (syntax, has_label) = match link_type {
            LinkType::WikiLink { has_pothole } => (LinkSyntax::Wiki, has_pothole),
            _ => (LinkSyntax::Markdown, true),
        };
        Self::Link { syntax, embed, destination: destination.to_string(), has_label, label: String::new() }
    }
}

/// Adds inline text to the innermost heading or link being read.
fn append_text(stack: &mut [Open], text: &str) {
    let innermost = stack.iter_mut().rev().map(|open| &mut open.kind).find_map(|kind| match kind {
        Kind::Heading { text, .. } | Kind::Link { label: text, .. } => Some(text),
        _ => None,
    });
    if let Some(innermost) = innermost {
        innermost.push_str(text);
    }
}

/// The `^id` ending `range`, if any: `^`, then letters, digits and `-`, at the
/// start of a line or after whitespace (Obsidian's block IDs).
fn trailing_block_id(source: &str, range: Range<usize>) -> Option<Range<usize>> {
    let text = source[range.clone()].trim_end();
    let caret = text.rfind('^')?;
    let id = &text[caret + 1..];
    let valid_id = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let separated = text[..caret].chars().next_back().is_none_or(char::is_whitespace);
    (valid_id && separated).then(|| range.start + caret..range.start + text.len())
}

/// A front-matter value, as far as the recognized keys need it.
enum Value {
    Text(String),
    List(Vec<String>),
    /// Mappings, nested lists, aliases, null: not used for these keys.
    Other,
}

/// Reads the recognized keys of the front matter into `meta` (vault format §3).
fn read_front_matter(yaml: &str, meta: &mut NoteMeta, tags: &mut Vec<String>) {
    if yaml.len() > MAX_FRONT_MATTER_BYTES {
        meta.front_matter_error = Some(format!("front matter is larger than {} KiB", MAX_FRONT_MATTER_BYTES / 1024));
        return;
    }
    let values = match top_level_values(yaml) {
        Ok(values) => values,
        Err(error) => {
            meta.front_matter_error = Some(error);
            return;
        }
    };
    for (key, value) in values {
        match (key.as_str(), value) {
            ("title", Value::Text(title)) => meta.title = Some(title).filter(|title| !title.is_empty()),
            ("aliases", Value::Text(alias)) => meta.aliases.extend(Some(alias).filter(|alias| !alias.is_empty())),
            ("aliases", Value::List(aliases)) => meta.aliases.extend(aliases.into_iter().filter(|alias| !alias.is_empty())),
            // Obsidian also accepts one string of tags separated by commas or spaces.
            ("tags", Value::Text(list)) => tags.extend(list.split([',', ' ']).filter_map(front_matter_tag)),
            ("tags", Value::List(list)) => tags.extend(list.iter().filter_map(|tag| front_matter_tag(tag))),
            ("created", Value::Text(created)) => meta.created = Some(created),
            ("updated", Value::Text(updated)) => meta.updated = Some(updated),
            _ => {}
        }
    }
}

/// A tag from front matter, without an optional leading `#`, if it is valid by
/// the rules of vault format §4.
fn front_matter_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    let tag = tag.strip_prefix('#').unwrap_or(tag);
    let valid = !tag.is_empty()
        && tag.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/'))
        && tag.chars().any(|c| !c.is_ascii_digit());
    valid.then(|| tag.to_string())
}

/// The keys and scalar or list-of-scalar values of a top-level YAML mapping.
///
/// Uses the event parser: no document tree is built and aliases are never
/// expanded, so crafted YAML cannot make memory use explode (ADR-0011).
fn top_level_values(yaml: &str) -> Result<Vec<(String, Value)>, String> {
    let mut parser = YamlParser::new_from_str(yaml);
    let mut next = move || parser.next_token().map(|(event, _)| event).map_err(|error| format!("invalid front matter: {error}"));
    let mut values = Vec::new();
    // Up to the top-level mapping; an empty block or another kind of document
    // has no keys.
    loop {
        match next()? {
            YamlEvent::StreamStart | YamlEvent::DocumentStart | YamlEvent::Nothing => {}
            YamlEvent::MappingStart(..) => break,
            _ => return Ok(values),
        }
    }
    loop {
        let key = match next()? {
            YamlEvent::MappingEnd | YamlEvent::StreamEnd => return Ok(values),
            YamlEvent::Scalar(key, ..) => Some(key),
            other => {
                // A complex key: skip it, then its value.
                skip(&other, &mut next)?;
                None
            }
        };
        let value = match next()? {
            YamlEvent::Scalar(text, style, ..) if is_null(&text, style) => Value::Other,
            YamlEvent::Scalar(text, ..) => Value::Text(text.trim().to_string()),
            YamlEvent::SequenceStart(..) => {
                let mut items = Vec::new();
                loop {
                    match next()? {
                        YamlEvent::SequenceEnd => break,
                        YamlEvent::Scalar(item, style, ..) if is_null(&item, style) => {}
                        YamlEvent::Scalar(item, ..) => items.push(item.trim().to_string()),
                        other => skip(&other, &mut next)?,
                    }
                }
                Value::List(items)
            }
            other => {
                skip(&other, &mut next)?;
                Value::Other
            }
        };
        if let Some(key) = key {
            values.push((key, value));
        }
    }
}

/// Whether a scalar is YAML's null (`~`, `null`, or nothing), which only a plain
/// (unquoted) scalar can be.
fn is_null(text: &str, style: TScalarStyle) -> bool {
    style == TScalarStyle::Plain && matches!(text, "" | "~" | "null" | "Null" | "NULL")
}

/// Skips the rest of the node that `first` starts: nothing for a scalar or
/// alias, or up to the matching end of a sequence or mapping. Counts depth
/// instead of recursing, so deep nesting cannot overflow the stack.
fn skip(first: &YamlEvent, next: &mut impl FnMut() -> Result<YamlEvent, String>) -> Result<(), String> {
    let mut depth: usize = match first {
        YamlEvent::SequenceStart(..) | YamlEvent::MappingStart(..) => 1,
        _ => return Ok(()),
    };
    while depth > 0 {
        match next()? {
            YamlEvent::SequenceStart(..) | YamlEvent::MappingStart(..) => depth += 1,
            YamlEvent::SequenceEnd | YamlEvent::MappingEnd => depth -= 1,
            YamlEvent::StreamEnd => return Err("invalid front matter: unexpected end".to_string()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(meta: &NoteMeta, index: usize) -> (&str, Option<&str>, Option<&str>, bool, LinkSyntax) {
        let link = &meta.links[index];
        (&link.target, link.subpath.as_deref(), link.label.as_deref(), link.embed, link.syntax)
    }

    #[test]
    fn reads_recognized_front_matter_keys() {
        let meta = note_meta(
            "---\ntitle: Plan\naliases: [P, \"The plan\"]\ntags:\n  - work\n  - '#idea/new'\n  - 123\ncreated: 2026-01-02\nother: {a: 1}\n---\nBody #inline\n",
        );
        assert_eq!(meta.title.as_deref(), Some("Plan"));
        assert_eq!(meta.aliases, ["P", "The plan"]);
        assert_eq!(meta.tags, ["work", "idea/new", "inline"]);
        assert_eq!(meta.created.as_deref(), Some("2026-01-02"));
        assert!(meta.front_matter_error.is_none());
    }

    #[test]
    fn accepts_tags_as_one_string_and_aliases_as_one_string() {
        let meta = note_meta("---\ntags: a, b c\naliases: Only one\ntitle:\ncreated: ~\n---\n");
        assert_eq!(meta.tags, ["a", "b", "c"]);
        assert_eq!(meta.aliases, ["Only one"]);
        assert!(meta.title.is_none() && meta.created.is_none());
    }

    #[test]
    fn invalid_or_huge_front_matter_is_reported_and_skipped() {
        let meta = note_meta("---\ntags: [unclosed\n---\n# Still indexed\n");
        assert!(meta.front_matter_error.is_some());
        assert!(meta.tags.is_empty());
        assert_eq!(meta.headings[0].text, "Still indexed");

        let huge = format!("---\ntitle: x\nfiller: \"{}\"\n---\n", "a".repeat(MAX_FRONT_MATTER_BYTES));
        let meta = note_meta(&huge);
        assert!(meta.front_matter_error.is_some() && meta.title.is_none());
    }

    #[test]
    fn yaml_aliases_are_not_expanded() {
        // Each level refers to the previous one nine times: expanding it would
        // take billions of entries.
        let mut yaml = String::from("---\na0: &a0 [x, x, x, x, x, x, x, x, x]\n");
        for level in 1..12 {
            let p = level - 1;
            yaml.push_str(&format!("a{level}: &a{level} [*a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}]\n"));
        }
        yaml.push_str("tags: [ok]\n---\n");
        assert_eq!(note_meta(&yaml).tags, ["ok"]);
    }

    #[test]
    fn inline_tags_skip_code_and_are_listed_once() {
        let meta = note_meta("#one and #one\n\n`#code`\n\n```\n#fenced\n```\n\n# Heading #two\n");
        assert_eq!(meta.tags, ["one", "two"]);
    }

    #[test]
    fn highlights_are_plain_text_in_headings_and_labels() {
        let text = "# ==Read me==\n\n[==Next==](next.md)\n";
        let meta = note_meta(text);
        assert_eq!(meta.headings[0].text, "Read me");
        assert_eq!(&text[meta.headings[0].range.clone()], "# ==Read me==");
        assert_eq!(meta.links[0].label.as_deref(), Some("Next"));
    }

    #[test]
    fn headings_have_plain_text_and_ranges() {
        let text = "# Title with `code` and **bold**\n\nText\n\n## Sub\n";
        let meta = note_meta(text);
        assert_eq!(meta.headings.len(), 2);
        assert_eq!((meta.headings[0].level, meta.headings[0].text.as_str()), (1, "Title with code and bold"));
        assert_eq!(&text[meta.headings[1].range.clone()], "## Sub");
    }

    #[test]
    fn links_keep_target_subpath_and_label_as_written() {
        let text = "[[Note]] [[a/b#Head#Sub|shown]] ![[img.png]] [[#Local]] [md](sub/x%20y.md#part) <https://e.org>\n";
        let meta = note_meta(text);
        assert_eq!(link(&meta, 0), ("Note", None, None, false, LinkSyntax::Wiki));
        assert_eq!(link(&meta, 1), ("a/b", Some("Head#Sub"), Some("shown"), false, LinkSyntax::Wiki));
        assert_eq!(link(&meta, 2), ("img.png", None, None, true, LinkSyntax::Wiki));
        assert_eq!(link(&meta, 3), ("", Some("Local"), None, false, LinkSyntax::Wiki));
        assert_eq!(link(&meta, 4), ("sub/x%20y.md", Some("part"), Some("md"), false, LinkSyntax::Markdown));
        assert_eq!(link(&meta, 5).0, "https://e.org");
        assert_eq!(&text[meta.links[1].range.clone()], "[[a/b#Head#Sub|shown]]");
    }

    #[test]
    fn links_in_code_are_ignored() {
        let meta = note_meta("`[[no]]`\n\n```\n[[no]]\n```\n");
        assert!(meta.links.is_empty());
    }

    #[test]
    fn block_ids_end_paragraphs_and_list_items() {
        let text = "A paragraph ^para-1\n\n- item ^item\n- not^anid\n- nested\n  - inner ^deep\n";
        let meta = note_meta(text);
        let ids: Vec<&str> = meta.blocks.iter().map(|block| block.id.as_str()).collect();
        assert_eq!(ids, ["para-1", "item", "deep"]);
        assert_eq!(&text[meta.blocks[0].range.clone()], "^para-1");
    }

    #[test]
    fn ranges_account_for_a_byte_order_mark() {
        let text = "\u{feff}# H\n[[L]]\n";
        let meta = note_meta(text);
        assert_eq!(&text[meta.headings[0].range.clone()], "# H");
        assert_eq!(&text[meta.links[0].range.clone()], "[[L]]");
    }
}
