//! Markdown parsing shared by both clients (ADR-0007).
//!
//! [`highlight`] turns note text into styled byte ranges for a source editor.
//! Parsing uses `pulldown-cmark` with the extensions the vault format allows
//! (docs/vault-format.md); inline `#tags` follow §4 of that spec.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag};

mod code;
mod tables;
pub use tables::{Table, TableAlignment, TableEdit, escape_cell, edit_table_axis};

/// What a highlighted range of source text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Style {
    /// A heading of level 1 to 6, including its markers.
    Heading(u8),
    Strong,
    Emphasis,
    Strikethrough,
    /// The contents of a paired `==highlight==`.
    Highlight,
    /// Inline code, including its backticks.
    Code,
    /// A fenced or indented code block, including fences.
    CodeBlock,
    CodeLabel,
    CodeKeyword,
    CodeString,
    CodeComment,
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
    /// `[ ]` or `[x]` at the start of a task list item. Its element is the bullet
    /// and the marker together (`- [ ]`), which live preview covers with a checkbox.
    TaskMarker { checked: bool },
    /// The text on the first line of a checked task item, without surrounding
    /// whitespace.
    CompletedTask,
    /// An inline `#tag`.
    Tag,
    /// A list bullet or number, including the space after it. Numbers stay
    /// visible in live preview; in a task item the checkbox covers the bullet
    /// together with the task marker (see [`Style::TaskMarker`]).
    ListMarker,
    /// The `-`, `*` or `+` character of a bullet; live preview draws `•` over it.
    Bullet,
    /// Syntax punctuation that live preview hides away from the cursor: `#` of
    /// headings, `**`, `[`, `](url)`, backticks, `$`, `>`. Never contains a line break
    /// that the rendered text needs.
    Markup,
}

/// A styled byte range of the text passed to [`highlight`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Byte offsets; always on `char` boundaries.
    pub range: Range<usize>,
    pub style: Style,
    /// The element the span belongs to, without a trailing line break. Live
    /// preview shows [`Style::Markup`] only while the cursor or selection touches
    /// this range: `**` while the cursor is in or at the edge of the bold text, `#`
    /// while it is on the heading. Ordered markers share their enclosing list
    /// range for alignment. Task markers include the preceding bullet.
    pub element: Range<usize>,
}

/// Collects spans, shifting offsets past a skipped byte-order mark.
struct Spans {
    list: Vec<Span>,
    offset: usize,
}

impl Spans {
    fn add(&mut self, range: Range<usize>, style: Style) {
        self.add_with_element(range.clone(), style, range);
    }

    fn add_markup(&mut self, range: Range<usize>, element: Range<usize>) {
        self.add_with_element(range, Style::Markup, element);
    }

    fn add_with_element(&mut self, range: Range<usize>, style: Style, element: Range<usize>) {
        if !range.is_empty() {
            let offset = self.offset;
            self.list.push(Span {
                range: range.start + offset..range.end + offset,
                style,
                element: element.start + offset..element.end + offset,
            });
        }
    }
}

/// `range` without a trailing line break.
pub(crate) fn without_line_break(source: &str, range: &Range<usize>) -> Range<usize> {
    let kept = source[range.clone()].trim_end_matches(['\r', '\n']);
    range.start..range.start + kept.len()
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

/// How the syntax around an element's content (its children) is styled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gaps {
    None,
    /// Before the first child, as [`Style::ListMarker`].
    ListMarker,
    /// Before the first child and after the last one, as [`Style::Markup`]
    /// (`**`, `# `, `](url)`).
    Markup,
}

/// An element whose end has not been reached yet.
struct Open {
    range: Range<usize>,
    gaps: Gaps,
    quote: bool,
    /// Start of the first child, end of the last one.
    first: Option<usize>,
    last: usize,
    /// Whether text inside may contain `#tags` (not in code, front matter or HTML).
    scan_tags: bool,
    fence: Option<code::Fence>,
    /// For a list item: its `[ ]`/`[x]` marker, if it is a task.
    task: Option<Range<usize>>,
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
    parse_spans(text, |_, _| {})
}

/// Collect spreadsheet previews from the same events used for editor styling.
pub fn highlight_with_tables(text: &str) -> (Vec<Span>, Vec<Table>) {
    let mut tables = tables::Collector::default();
    let spans = parse_spans(text, |event, range| tables.push(event, range));
    (spans, tables.finish())
}

fn parse_spans(text: &str, mut observe: impl FnMut(&Event<'_>, Range<usize>)) -> Vec<Span> {
    let offset = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let source = &text[offset..];
    let mut spans = Spans { list: Vec::new(), offset };
    let mut stack: Vec<Open> = Vec::new();

    for (event, range) in Parser::new_ext(source, parser_options()).into_offset_iter() {
        observe(&event, (range.start + offset)..(range.end + offset));
        match event {
            Event::Start(tag) => {
                if let Some(parent) = stack.last_mut() {
                    parent.first.get_or_insert(range.start);
                }
                let (style, gaps) = match &tag {
                    Tag::Heading { level, .. } => (Some(Style::Heading(heading_level(*level))), Gaps::Markup),
                    Tag::Strong => (Some(Style::Strong), Gaps::Markup),
                    Tag::Emphasis => (Some(Style::Emphasis), Gaps::Markup),
                    Tag::Strikethrough => (Some(Style::Strikethrough), Gaps::Markup),
                    Tag::Link { .. } | Tag::Image { .. } => (Some(Style::Link), Gaps::Markup),
                    Tag::Item => (None, Gaps::ListMarker),
                    Tag::CodeBlock(_) => (Some(Style::CodeBlock), Gaps::None),
                    Tag::BlockQuote(_) => (Some(Style::BlockQuote), Gaps::None),
                    Tag::Table(_) => (Some(Style::Table), Gaps::None),
                    Tag::MetadataBlock(_) => (Some(Style::FrontMatter), Gaps::None),
                    Tag::HtmlBlock => (Some(Style::Html), Gaps::None),
                    _ => (None, Gaps::None),
                };
                if let Some(style) = style {
                    spans.add(range.clone(), style);
                }
                let fence = match &tag {
                    Tag::CodeBlock(CodeBlockKind::Fenced(info)) => Some(code::Fence::new(info)),
                    _ => None,
                };
                let quote = matches!(tag, Tag::BlockQuote(_));
                // The outermost quote marks the `>` of all nested ones.
                if quote && !stack.iter().any(|open| open.quote) {
                    for (marker, line) in quote_markers(source, range.clone()) {
                        spans.add_markup(marker, line);
                    }
                }
                let opaque = matches!(tag, Tag::CodeBlock(_) | Tag::MetadataBlock(_) | Tag::HtmlBlock);
                let scan_tags = !opaque && stack.last().is_none_or(|parent| parent.scan_tags);
                stack.push(Open { last: range.start, range, gaps, quote, first: None, scan_tags, fence, task: None });
            }
            Event::End(_) => {
                let Some(open) = stack.pop() else { continue };
                if open.fence.is_some() {
                    code::fences(source, &open.range, open.last, &mut spans);
                }
                if open.gaps == Gaps::ListMarker
                    && source.as_bytes().get(open.range.start).is_some_and(u8::is_ascii_digit)
                    && let Some(list) = stack.last()
                {
                    // Empty items have no first child. Keep their number aligned
                    // while the user is still typing.
                    let item = &source[open.range.clone()];
                    let end = open.first.unwrap_or_else(|| {
                        open.range.start + item.find(['\r', '\n']).unwrap_or(item.len())
                    });
                    spans.add_with_element(
                        open.range.start..end,
                        Style::ListMarker,
                        without_line_break(source, &list.range),
                    );
                } else if let Some(first) = open.first {
                    match open.gaps {
                        Gaps::None => {}
                        Gaps::ListMarker => {
                            let marker = open.range.start..first;
                            spans.add(marker.clone(), Style::ListMarker);
                            // A task's bullet is covered by its checkbox instead.
                            if open.task.is_none() && source[marker].starts_with(['-', '*', '+']) {
                                spans.add(open.range.start..open.range.start + 1, Style::Bullet);
                            }
                        }
                        Gaps::Markup => {
                            let element = without_line_break(source, &open.range);
                            spans.add_markup(open.range.start..first, element.clone());
                            // Keep the line break that ends a heading: hiding it would
                            // join the heading with the next line.
                            spans.add_markup(open.last.min(element.end)..element.end, element);
                        }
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
                        for mark in highlights(source, range.clone()) {
                            spans.add(mark.start + 2..mark.end - 2, Style::Highlight);
                            spans.add_markup(mark.start..mark.start + 2, mark.clone());
                            spans.add_markup(mark.end - 2..mark.end, mark);
                        }
                        for tag in find_tags(source, range) {
                            spans.add(tag, Style::Tag);
                        }
                    }
                    Event::Text(_) => {
                        if let Some(fence) = stack.last_mut().and_then(|open| open.fence.as_mut()) {
                            fence.tokens(source, range, &mut spans);
                        }
                    }
                    Event::Code(_) => {
                        for delimiter in delimiters(source, &range, '`') {
                            spans.add_markup(delimiter, range.clone());
                        }
                        spans.add(range, Style::Code);
                    }
                    Event::InlineMath(_) | Event::DisplayMath(_) => {
                        for delimiter in delimiters(source, &range, '$') {
                            spans.add_markup(delimiter, range.clone());
                        }
                        spans.add(range, Style::Math);
                    }
                    Event::Html(_) | Event::InlineHtml(_) => spans.add(range, Style::Html),
                    Event::FootnoteReference(_) => spans.add(range, Style::FootnoteReference),
                    Event::Rule => spans.add(without_line_break(source, &range), Style::Rule),
                    Event::TaskListMarker(checked) => {
                        if checked {
                            let line_end = source[range.end..].find(['\r', '\n']).map_or(source.len(), |i| range.end + i);
                            let rest = &source[range.end..line_end];
                            let start = range.end + (rest.len() - rest.trim_start().len());
                            spans.add(start..range.end + rest.trim_end().len(), Style::CompletedTask);
                        }
                        // The bullet before the marker belongs to the same element.
                        let item = stack.iter_mut().rev().find(|open| open.gaps == Gaps::ListMarker);
                        let element_start = match item {
                            Some(item) => {
                                item.task = Some(range.clone());
                                item.range.start
                            }
                            None => range.start,
                        };
                        spans.add_with_element(range.clone(), Style::TaskMarker { checked }, element_start..range.end);
                    }
                    _ => {}
                }
            }
        }
    }
    spans.list
}

/// What pressing Enter in a list item does, from [`list_enter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListEnter {
    /// Insert this text at the cursor: a line break and the next item's marker.
    Continue(String),
    /// The item is empty: clear this byte range of the line, ending the list.
    End(Range<usize>),
}

/// The list item marker at the start of a line: indent, bullet or number, at
/// least one space, and an optional task marker with one space. An empty
/// numbered item can end immediately after the delimiter.
struct ListPrefix<'a> {
    indent: &'a str,
    number: Option<u64>,
    delimiter: char,
    task: bool,
    /// Byte length of the whole prefix. All prefix characters are ASCII.
    len: usize,
}

fn list_prefix(line: &str) -> Option<ListPrefix<'_>> {
    let rest = line.trim_start_matches([' ', '\t']);
    let indent = &line[..line.len() - rest.len()];
    let (number, delimiter, marker_len) = match rest.chars().next()? {
        bullet @ ('-' | '*' | '+') => (None, bullet, 1),
        _ => {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=9).contains(&digits) {
                return None;
            }
            let delimiter = rest[digits..].chars().next().filter(|c| matches!(c, '.' | ')'))?;
            let number: u64 = rest[..digits].parse().ok()?;
            (Some(number), delimiter, digits + 1)
        }
    };
    let after_marker = &rest[marker_len..];
    let spaces = after_marker.len() - after_marker.trim_start_matches(' ').len();
    let bare_number = number.is_some() && after_marker.is_empty();
    if spaces == 0 && !bare_number {
        return None; // `-text`, `**bold**`, `---` and a lone `-` are not items.
    }
    let mut len = indent.len() + marker_len + spaces;
    let body = &line[len..];
    let task = ["[ ]", "[x]", "[X]"].iter().any(|marker| body.starts_with(marker))
        && (body.len() == 3 || body[3..].starts_with(' '));
    if task {
        len += body.len().min(4);
    }
    Some(ListPrefix { indent, number, delimiter, task, len })
}

/// Decides what Enter does in `line` with the cursor at byte offset `cursor`:
/// continue the list with a new item (unchecked if it is a task list), or end it
/// if the item is empty. `None` means Enter is not special here (not a list item,
/// or the cursor is inside the marker).
pub fn list_enter(line: &str, cursor: usize) -> Option<ListEnter> {
    let prefix = list_prefix(line)?;
    if cursor < prefix.len {
        return None;
    }
    if line[prefix.len..].trim().is_empty() {
        return Some(ListEnter::End(0..line.len()));
    }
    let task = if prefix.task { "[ ] " } else { "" };
    let number = prefix.number.map(|n| (n + 1).to_string()).unwrap_or_default();
    Some(ListEnter::Continue(format!("\n{}{number}{} {task}", prefix.indent, prefix.delimiter)))
}

/// A digit-only replacement in the original lines following a list insertion.
#[derive(Debug, PartialEq, Eq)]
pub struct ListNumberEdit {
    /// Zero for the line immediately after the current item.
    pub following_index: usize,
    /// Byte range within that line.
    pub digits: Range<usize>,
    pub replacement: String,
}

/// Whether deleting an empty line would join two numbered siblings.
pub fn numbered_siblings(before: &str, after: &str) -> bool {
    let (Some(left), Some(right)) = (list_prefix(before), list_prefix(after)) else { return false };
    left.indent == right.indent && left.delimiter == right.delimiter
        && matches!((left.number, right.number), (Some(a), Some(b)) if b > a)
}

/// How the line between the current item and the following items changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ListChange {
    InsertItem,
    RemoveItem,
    JoinLines,
}

/// Shift consecutive siblings after Enter. After joining lines, close gaps in
/// the ascending run, stopping at a restart or a different kind of list.
pub fn list_number_edits(
    line: &str,
    following: impl IntoIterator<Item = impl AsRef<str>>,
    change: ListChange,
) -> Vec<ListNumberEdit> {
    let mut edits = Vec::new();
    let Some(current) = list_prefix(line) else { return edits };
    let Some(number) = current.number else { return edits };
    let mut previous = number;
    let mut replacement = match change {
        ListChange::InsertItem => number + 2,
        ListChange::RemoveItem => number,
        ListChange::JoinLines => number + 1,
    };
    let start = current.indent.len();
    for (following_index, text) in following.into_iter().enumerate() {
        let line = text.as_ref();
        let Some(rest) = line.strip_prefix(current.indent) else { break };
        if rest.trim().is_empty() {
            break;
        }
        if rest.starts_with([' ', '\t']) {
            continue; // Nested list or continuation of a sibling.
        }
        let Some(item) = list_prefix(rest) else { break };
        let Some(old) = item.number else { break };
        if item.delimiter != current.delimiter {
            break;
        }
        let continues = match change {
            ListChange::InsertItem => old == previous + 1,
            ListChange::RemoveItem | ListChange::JoinLines => old > previous,
        };
        if !continues {
            break;
        }
        previous = old;
        let target = replacement;
        replacement += 1;
        if target == old {
            continue;
        }
        let width = rest.bytes().take_while(u8::is_ascii_digit).count();
        let padding = if rest.starts_with('0') { width } else { 0 };
        edits.push(ListNumberEdit {
            following_index,
            digits: start..start + width,
            replacement: format!("{target:0padding$}"),
        });
    }
    edits
}

pub(crate) fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// The runs of `delimiter` at both ends of `range` (backticks, `$`).
fn delimiters(source: &str, range: &Range<usize>, delimiter: char) -> [Range<usize>; 2] {
    let text = &source[range.clone()];
    let leading = text.len() - text.trim_start_matches(delimiter).len();
    let trailing = text.len() - text.trim_end_matches(delimiter).len();
    if leading + trailing >= text.len() {
        return [0..0, 0..0];
    }
    [range.start..range.start + leading, range.end - trailing..range.end]
}

/// The `>` markers (with one following space each) at the start of every line
/// of a block quote, including those of nested quotes, each with its line.
fn quote_markers(source: &str, range: Range<usize>) -> Vec<(Range<usize>, Range<usize>)> {
    let mut markers = Vec::new();
    let mut line_start = range.start;
    while line_start < range.end {
        let line_end = source[line_start..range.end]
            .find('\n')
            .map_or(range.end, |i| line_start + i);
        let line = &source[line_start..line_end];
        let mut rest = line.trim_start_matches([' ', '\t']);
        let start = line_start + (line.len() - rest.len());
        while let Some(after) = rest.strip_prefix('>') {
            rest = after.strip_prefix(' ').unwrap_or(after);
            let spaced = rest.trim_start_matches(' ');
            if spaced.starts_with('>') {
                rest = spaced;
            }
        }
        let end = line_end - rest.len();
        if end > start {
            markers.push((start..end, line_start..line_end));
        }
        line_start = line_end + 1;
    }
    markers
}

/// Pair exact runs of two equals signs within one plain Markdown text run.
/// Whitespace just inside a delimiter would turn ordinary comparisons into marks.
pub(crate) fn highlights(source: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let mut marks = Vec::new();
    let mut pending = None;
    for (relative, _) in source[range.clone()].match_indices("==") {
        let at = range.start + relative;
        let before = &source[..at];
        let after = &source[at + 2..range.end];
        if before.ends_with('=')
            || source[at + 2..].starts_with('=')
            || before.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
        {
            continue;
        }
        if let Some(start) = pending
            && !before.ends_with(char::is_whitespace)
        {
            marks.push(start..at + 2);
            pending = None;
        } else if !after.is_empty() && !after.starts_with(char::is_whitespace) {
            pending = Some(at);
        }
    }
    marks
}

fn is_tag_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/')
}

/// Finds inline tags starting inside `range` of `source` (vault format §4): `#`
/// at the start or after whitespace, then tag characters, at least one non-digit.
/// A tag may run past `range`, because the parser splits text at characters like `_`.
pub(crate) fn find_tags(source: &str, range: Range<usize>) -> Vec<Range<usize>> {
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
    fn highlights_plain_text_with_original_unicode_offsets() {
        let text = "\u{feff}📝 ==заметка== and ==two words==.";
        assert_eq!(spans_of(text, Style::Highlight), ["заметка", "two words"]);
        let elements: Vec<_> = highlight(text)
            .into_iter()
            .filter(|s| s.style == Style::Markup)
            .map(|s| &text[s.element])
            .collect();
        assert_eq!(elements, ["==заметка==", "==заметка==", "==two words==", "==two words=="]);
    }

    #[test]
    fn leaves_literal_equals_alone() {
        for text in [
            "a == b == c", "===literal===", "==unfinished", "==two\nlines==", "\\==escaped==",
            "`==code==`", "~~~\n==code==\n~~~", "---\ntitle: ==yaml==\n---\n", "$==math==$",
        ] {
            assert!(spans_of(text, Style::Highlight).is_empty(), "{text:?}");
        }
    }

    #[test]
    fn fences_keep_labels_line_breaks_and_literal_code() {
        let text = "````rust\nlet name = \"λ //\"; // note\n```\n````\nafter";
        assert_eq!(spans_of(text, Style::Markup), ["````", "````"]);
        assert_eq!(spans_of(text, Style::CodeLabel), ["rust"]);
        assert_eq!(spans_of(text, Style::CodeKeyword), ["let"]);
        assert_eq!(spans_of(text, Style::CodeString), ["\"λ //\""]);
        assert_eq!(spans_of(text, Style::CodeComment), ["// note"]);
        assert_eq!(spans_of("~~~py\r\npass\r\n~~~\r\n", Style::Markup), ["~~~", "~~~"]);
        assert_eq!(spans_of("~~~unknown\ntext ~~~", Style::Markup), ["~~~"]);
        assert!(spans_of("```unknown\nlet\n```", Style::CodeKeyword).is_empty());
        assert!(spans_of("    let x = 1;\n", Style::Markup).is_empty());
    }

    #[test]
    fn language_label_keeps_original_case_and_excludes_fence_options() {
        let text = "~~~  Rust linenos\nlet a = 1;\n~~~\n";
        let label = highlight(text).into_iter().find(|s| s.style == Style::CodeLabel).unwrap();
        assert_eq!(&text[label.range], "Rust");
        assert_eq!(&text[label.element], text.trim_end());
        assert!(spans_of("~~~\nplain\n~~~", Style::CodeLabel).is_empty());
    }

    #[test]
    fn fenced_languages_keep_comments_and_strings_distinct() {
        let text = concat!(
            "~~~py\ndef greet():\n    return '# hi' # note\n~~~\n\n",
            "~~~js\nconst x = `//`;\n~~~\n\n",
            "~~~ts\n/* interface */ type T = string;\n~~~\n\n",
            "~~~json\n{\"active\": true}\n~~~\n"
        );
        assert_eq!(spans_of(text, Style::CodeKeyword), ["def", "return", "const", "type", "true"]);
        assert_eq!(spans_of(text, Style::CodeComment), ["# note", "/* interface */"]);
        assert_eq!(spans_of(text, Style::CodeString), ["'# hi'", "`//`", "\"active\""]);
    }

    #[test]
    fn rules_leave_the_next_paragraph_on_a_new_line() {
        assert_eq!(spans_of("before\n\n***\nnext", Style::Rule), ["***"]);
    }

    #[test]
    fn marks_heading_and_its_markers() {
        let text = "# Title\n\nBody\n";
        let headings = spans_of(text, Style::Heading(1));
        assert_eq!(headings.len(), 1);
        assert!(headings[0].starts_with("# Title"));
        assert_eq!(spans_of(text, Style::Markup), ["# "]);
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
        assert_eq!(spans_of(text, Style::TaskMarker { checked: false }), ["[ ]"]);
        assert_eq!(spans_of(text, Style::Math), ["$x^2$"]);
        assert_eq!(spans_of(text, Style::ListMarker), ["- "]);
        assert!(spans_of(text, Style::Bullet).is_empty());
        assert_eq!(spans_of(text, Style::Markup), ["$", "$"]);
        let marker = highlight(text).into_iter().find(|s| s.style == Style::TaskMarker { checked: false });
        assert_eq!(marker.map(|s| &text[s.element]), Some("- [ ]"));
    }

    #[test]
    fn marks_empty_numbered_items_while_typing() {
        let text = "9. nine\n10. \n11.";
        assert_eq!(spans_of(text, Style::ListMarker), ["9. ", "10. ", "11."]);
    }

    #[test]
    fn marks_bullets_of_plain_items_only() {
        let text = "- a\n\n* b\n\n1. c\n";
        assert_eq!(spans_of(text, Style::Bullet), ["-", "*"]);
        assert_eq!(spans_of(text, Style::ListMarker), ["- ", "* ", "1. "]);
    }

    #[test]
    fn marks_checked_tasks_and_their_first_line() {
        let text = "- [x] done\n  more\n- [ ] open\n";
        assert_eq!(spans_of(text, Style::TaskMarker { checked: true }), ["[x]"]);
        assert_eq!(spans_of(text, Style::TaskMarker { checked: false }), ["[ ]"]);
        assert_eq!(spans_of(text, Style::CompletedTask), ["done"]);
        assert!(spans_of("- [x] \n", Style::CompletedTask).is_empty());
    }

    #[test]
    fn enter_continues_lists_and_ends_empty_items() {
        let cont = |s: &str| Some(ListEnter::Continue(s.to_string()));
        assert_eq!(list_enter("- a", 3), cont("\n- "));
        assert_eq!(list_enter("  * a", 5), cont("\n  * "));
        assert_eq!(list_enter("- [x] done", 10), cont("\n- [ ] "));
        assert_eq!(list_enter("9. a", 4), cont("\n10. "));
        assert_eq!(list_enter("3) a", 4), cont("\n4) "));
        assert_eq!(list_enter("- [ ] ", 6), Some(ListEnter::End(0..6)));
        assert_eq!(list_enter("  - ", 4), Some(ListEnter::End(0..4)));
        assert_eq!(list_enter("- a", 1), None);
        for not_a_list in ["-", "---", "**b**", "text", "1.5 m", ""] {
            assert_eq!(list_enter(not_a_list, not_a_list.len()), None, "{not_a_list:?}");
        }
    }

    #[test]
    fn enter_at_line_end_shifts_the_empty_last_marker_too() {
        let line = "5. five";
        assert_eq!(list_enter(line, line.len()), Some(ListEnter::Continue("\n6. ".into())));
        for last in ["7.", "7. "] {
            let edits = list_number_edits(line, ["6. SEVEN", last], ListChange::InsertItem);
            assert_eq!(edits, [
                ListNumberEdit { following_index: 0, digits: 0..1, replacement: "7".into() },
                ListNumberEdit { following_index: 1, digits: 0..1, replacement: "8".into() },
            ]);
        }
    }

    #[test]
    fn backspace_closes_gaps_and_shrinks_two_digit_markers() {
        let following = ["10. nine", "11. ten", "12.", "1. restart"];
        let edits = list_number_edits("5. five", following, ListChange::JoinLines);
        assert_eq!(edits, [
            ListNumberEdit { following_index: 0, digits: 0..2, replacement: "6".into() },
            ListNumberEdit { following_index: 1, digits: 0..2, replacement: "7".into() },
            ListNumberEdit { following_index: 2, digits: 0..2, replacement: "8".into() },
        ]);
        for next in ["6. six", "1. restart", "7) different", "text", ""] {
            assert!(list_number_edits("5. five", [next], ListChange::JoinLines).is_empty());
        }
    }

    #[test]
    fn removing_an_item_reuses_its_number_without_a_previous_sibling() {
        let following = ["10. ten", "11.", "1. restart"];
        let edits = list_number_edits("9. nine", following, ListChange::RemoveItem);
        assert_eq!(edits, [
            ListNumberEdit { following_index: 0, digits: 0..2, replacement: "9".into() },
            ListNumberEdit { following_index: 1, digits: 0..2, replacement: "10".into() },
        ]);
    }

    #[test]
    fn joining_lines_repairs_a_gap_after_consecutive_items() {
        let following = ["18.", "19. dsd", "21. next", "22. last", "1. restart"];
        let edits = list_number_edits("17. asg", following, ListChange::JoinLines);
        assert_eq!(edits, [
            ListNumberEdit { following_index: 2, digits: 0..2, replacement: "20".into() },
            ListNumberEdit { following_index: 3, digits: 0..2, replacement: "21".into() },
        ]);
    }

    #[test]
    fn repeated_backspace_keeps_the_remaining_items_consecutive() {
        let mut lines = Vec::from(["6. six", "7. seven", "8. eight", "9. nine", "10."].map(String::from));
        let expected: [&[&str]; 4] = [
            &["6. seven", "7. eight", "8. nine", "9."],
            &["6. eight", "7. nine", "8."],
            &["6. nine", "7."],
            &["6."],
        ];
        for remaining in expected {
            // The editor passes only the lines after the erased item.
            lines.remove(0);
            for edit in list_number_edits("5. five", &lines, ListChange::JoinLines) {
                lines[edit.following_index].replace_range(edit.digits, &edit.replacement);
            }
            assert_eq!(lines.as_slice(), remaining);
        }
    }

    #[test]
    fn renumbering_skips_children_and_preserves_task_text_and_restarts() {
        let following = ["     1) child", "  9) [x] β", "  10) γ", "  1) restart"];
        let edits = list_number_edits("  8) α", following, ListChange::InsertItem);
        assert_eq!(edits, [
            ListNumberEdit { following_index: 1, digits: 2..3, replacement: "10".into() },
            ListNumberEdit { following_index: 2, digits: 2..4, replacement: "11".into() },
        ]);
        for boundary in ["", "text", "- item", "2.5 m", "2) other", "1. restart"] {
            assert!(list_number_edits("1. item", [boundary, "2. separate"], ListChange::InsertItem).is_empty());
        }
    }

    #[test]
    fn hides_closing_heading_syntax_but_not_line_breaks() {
        let text = "## Title ##\n\nSetext\n===\n";
        assert_eq!(spans_of(text, Style::Markup), ["## ", " ##", "\n==="]);
    }

    #[test]
    fn markup_belongs_to_its_element() {
        let text = "# Title\n\na **b** `c` d\n> q\n";
        let elements: Vec<(&str, &str)> = highlight(text)
            .into_iter()
            .filter(|span| span.style == Style::Markup)
            .map(|span| (&text[span.range], &text[span.element]))
            .collect();
        assert_eq!(
            elements,
            [("# ", "# Title"), ("**", "**b**"), ("**", "**b**"), ("`", "`c`"), ("`", "`c`"), ("> ", "> q")]
        );
    }

    #[test]
    fn marks_code_backticks_and_quote_markers() {
        let text = "> quoted `code`\n> > nested\n";
        assert_eq!(spans_of(text, Style::Markup), ["> ", "> > ", "`", "`"]);
        assert_eq!(spans_of(text, Style::Code), ["`code`"]);
    }

    #[test]
    fn offsets_account_for_a_byte_order_mark() {
        let text = "\u{feff}# T\n";
        let heading = highlight(text).into_iter().find(|s| s.style == Style::Heading(1)).unwrap();
        assert_eq!(heading.range.start, 3);
    }
}
