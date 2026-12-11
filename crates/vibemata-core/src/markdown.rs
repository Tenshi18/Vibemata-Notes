//! Markdown parsing shared by both clients (ADR-0007).
//!
//! [`highlight`] turns note text into styled byte ranges for a source editor.
//! Parsing uses `pulldown-cmark` with the extensions the vault format allows
//! (docs/vault-format.md); inline `#tags` follow §4 of that spec.

use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag};

/// What a highlighted range of source text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Style {
    /// A heading of level 1 to 6, including its markers.
    Heading(u8),
    Strong,
    Emphasis,
    Strikethrough,
    /// Inline code, including its backticks.
    Code,
    /// A fenced or indented code block, including fences.
    CodeBlock,
    /// Inline or display math, including its `$` delimiters.
    Math,
    /// A Markdown link, image, wiki-link or embed.
    Link,
    FootnoteReference,
    BlockQuote,
    Table,
    /// The YAML front-matter block, including its `---` lines.
    FrontMatter,
    /// Inline or block HTML.
    Html,
    /// A thematic break (`---`, `***`).
    Rule,
    /// `[ ]` or `[x]` at the start of a task list item.
    TaskMarker,
    /// An inline `#tag`.
    Tag,
    /// Syntax punctuation: `#` of headings, `**`, `[`, `](url)`, list bullets.
    Markup,
}

/// A styled byte range of the text passed to [`highlight`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Byte offsets; always on `char` boundaries.
    pub range: Range<usize>,
    pub style: Style,
}

/// Extensions enabled for every parse, so both clients read notes the same way.
pub(crate) fn parser_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_MATH
        | Options::ENABLE_WIKILINKS
}

/// Which syntax around an element's content is marked as [`Style::Markup`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Markup {
    None,
    /// Before the first child only (list bullets).
    Leading,
    /// Before the first child and after the last one (`**`, `# `, `](url)`).
    Both,
}

/// An element whose end has not been reached yet.
struct Open {
    range: Range<usize>,
    markup: Markup,
    /// Start of the first child, end of the last one.
    first: Option<usize>,
    last: usize,
    /// Whether text inside may contain `#tags` (not in code, front matter or HTML).
    scan_tags: bool,
}

impl Open {
    fn saw_child(&mut self, child: &Range<usize>) {
        self.first.get_or_insert(child.start);
        self.last = child.end;
    }
}

/// Returns styled ranges for `text`, outer elements before the ones nested in them.
/// A leading byte-order mark is skipped; offsets still refer to `text`.
pub fn highlight(text: &str) -> Vec<Span> {
    let offset = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let source = &text[offset..];
    let mut spans = Vec::new();
    let mut push = |range: Range<usize>, style: Style| {
        if !range.is_empty() {
            spans.push(Span { range: range.start + offset..range.end + offset, style });
        }
    };
    let mut stack: Vec<Open> = Vec::new();

    for (event, range) in Parser::new_ext(source, parser_options()).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if let Some(parent) = stack.last_mut() {
                    parent.first.get_or_insert(range.start);
                }
                let (style, markup) = match &tag {
                    Tag::Heading { level, .. } => (Some(Style::Heading(heading_level(*level))), Markup::Both),
                    Tag::Strong => (Some(Style::Strong), Markup::Both),
                    Tag::Emphasis => (Some(Style::Emphasis), Markup::Both),
                    Tag::Strikethrough => (Some(Style::Strikethrough), Markup::Both),
                    Tag::Link { .. } | Tag::Image { .. } => (Some(Style::Link), Markup::Both),
                    Tag::Item => (None, Markup::Leading),
                    Tag::CodeBlock(_) => (Some(Style::CodeBlock), Markup::None),
                    Tag::BlockQuote(_) => (Some(Style::BlockQuote), Markup::None),
                    Tag::Table(_) => (Some(Style::Table), Markup::None),
                    Tag::MetadataBlock(_) => (Some(Style::FrontMatter), Markup::None),
                    Tag::HtmlBlock => (Some(Style::Html), Markup::None),
                    _ => (None, Markup::None),
                };
                if let Some(style) = style {
                    push(range.clone(), style);
                }
                let opaque = matches!(tag, Tag::CodeBlock(_) | Tag::MetadataBlock(_) | Tag::HtmlBlock);
                let scan_tags = !opaque && stack.last().is_none_or(|parent| parent.scan_tags);
                stack.push(Open { last: range.start, range, markup, first: None, scan_tags });
            }
            Event::End(_) => {
                let Some(open) = stack.pop() else { continue };
                if let Some(first) = open.first {
                    if open.markup != Markup::None {
                        push(open.range.start..first, Style::Markup);
                    }
                    if open.markup == Markup::Both {
                        push(open.last..open.range.end, Style::Markup);
                    }
                }
                if let Some(parent) = stack.last_mut() {
                    parent.saw_child(&open.range);
                }
            }
            leaf => {
                if let Some(parent) = stack.last_mut() {
                    parent.saw_child(&range);
                }
                match leaf {
                    Event::Text(_) if stack.last().is_none_or(|open| open.scan_tags) => {
                        for tag in find_tags(source, range) {
                            push(tag, Style::Tag);
                        }
                    }
                    Event::Code(_) => push(range, Style::Code),
                    Event::InlineMath(_) | Event::DisplayMath(_) => push(range, Style::Math),
                    Event::Html(_) | Event::InlineHtml(_) => push(range, Style::Html),
                    Event::FootnoteReference(_) => push(range, Style::FootnoteReference),
                    Event::Rule => push(range, Style::Rule),
                    Event::TaskListMarker(_) => push(range, Style::TaskMarker),
                    _ => {}
                }
            }
        }
    }
    spans
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn is_tag_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/')
}

/// Finds inline tags starting inside `range` of `source` (vault format §4): `#`
/// at the start or after whitespace, then tag characters, at least one non-digit.
/// A tag may run past `range`, because the parser splits text at characters like `_`.
fn find_tags(source: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let mut tags = Vec::new();
    let mut search_from = range.start;
    while let Some(found) = source[search_from..range.end].find('#') {
        let hash = search_from + found;
        let name_start = hash + 1;
        let name_len = source[name_start..]
            .find(|c: char| !is_tag_char(c))
            .unwrap_or(source.len() - name_start);
        let name = &source[name_start..name_start + name_len];
        let after_space = source[..hash].chars().next_back().is_none_or(char::is_whitespace);
        if after_space && name.chars().any(|c| !c.is_ascii_digit()) {
            tags.push(hash..name_start + name_len);
        }
        search_from = name_start + name_len;
        if search_from >= range.end {
            break;
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans_of(text: &str, style: Style) -> Vec<&str> {
        highlight(text)
            .into_iter()
            .filter(|span| span.style == style)
            .map(|span| &text[span.range])
            .collect()
    }

    #[test]
    fn marks_heading_and_its_markers() {
        let text = "# Title\n\nBody\n";
        let headings = spans_of(text, Style::Heading(1));
        assert_eq!(headings.len(), 1);
        assert!(headings[0].starts_with("# Title"));
        assert!(spans_of(text, Style::Markup).contains(&"# "));
    }

    #[test]
    fn marks_emphasis_delimiters_as_markup() {
        let text = "a **bold** and _it_ c\n";
        assert_eq!(spans_of(text, Style::Strong), ["**bold**"]);
        assert_eq!(spans_of(text, Style::Emphasis), ["_it_"]);
        assert_eq!(spans_of(text, Style::Markup), ["**", "**", "_", "_"]);
    }

    #[test]
    fn marks_link_syntax_around_the_label() {
        let text = "see [label](notes/a.md) now\n";
        assert_eq!(spans_of(text, Style::Link), ["[label](notes/a.md)"]);
        assert_eq!(spans_of(text, Style::Markup), ["[", "](notes/a.md)"]);
    }

    #[test]
    fn marks_wiki_links_and_embeds() {
        let text = "a [[Note|label]] and ![[pic.png]]\n";
        assert_eq!(spans_of(text, Style::Link), ["[[Note|label]]", "![[pic.png]]"]);
    }

    #[test]
    fn finds_tags_by_obsidian_rules() {
        let text = "#tag, #nested/sub-1 and #my_tag x#no #123 `#code` \\#esc\n";
        assert_eq!(spans_of(text, Style::Tag), ["#tag", "#nested/sub-1", "#my_tag"]);
        assert_eq!(spans_of(text, Style::Code), ["`#code`"]);
    }

    #[test]
    fn ignores_tags_in_code_blocks_and_front_matter() {
        let text = "---\ntitle: x #notatag\n---\n```\n#notatag\n```\n#real\n";
        assert!(spans_of(text, Style::FrontMatter)[0].starts_with("---\ntitle"));
        assert_eq!(spans_of(text, Style::CodeBlock).len(), 1);
        assert_eq!(spans_of(text, Style::Tag), ["#real"]);
    }

    #[test]
    fn marks_tasks_math_and_list_bullets() {
        let text = "- [ ] todo $x^2$\n";
        assert_eq!(spans_of(text, Style::TaskMarker), ["[ ]"]);
        assert_eq!(spans_of(text, Style::Math), ["$x^2$"]);
        assert!(spans_of(text, Style::Markup).contains(&"- "));
    }

    #[test]
    fn offsets_account_for_a_byte_order_mark() {
        let text = "\u{feff}# T\n";
        let heading = highlight(text).into_iter().find(|s| s.style == Style::Heading(1)).unwrap();
        assert_eq!(heading.range.start, 3);
    }
}
