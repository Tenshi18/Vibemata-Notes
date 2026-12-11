//! Markdown styling for the editor (ADR-0007).
//!
//! The core parses the text into styled byte ranges; this module maps each style
//! to a `GtkTextTag` and applies the tags to the buffer. In live preview, syntax
//! punctuation ([`Style::Markup`]) is made invisible except where the cursor or
//! selection touches its element, so the text reads as rendered but stays editable.

use std::cell::{Cell, RefCell};
use std::ops::Range;

use gtk::gdk::RGBA;
use gtk::pango;
use gtk::prelude::*;
use vibemata_core::markdown::{self, Span, Style};

/// Heading sizes relative to body text, for levels 1 to 6.
const HEADING_SCALES: [f64; 6] = [1.6, 1.4, 1.25, 1.1, 1.0, 1.0];

/// Text tags for each style, plus the live-preview state. The tags belong to one
/// buffer's tag table.
pub struct Highlighter {
    headings: [gtk::TextTag; 6],
    strong: gtk::TextTag,
    emphasis: gtk::TextTag,
    strikethrough: gtk::TextTag,
    code: gtk::TextTag,
    code_block: gtk::TextTag,
    math: gtk::TextTag,
    link: gtk::TextTag,
    footnote: gtk::TextTag,
    block_quote: gtk::TextTag,
    table: gtk::TextTag,
    front_matter: gtk::TextTag,
    html: gtk::TextTag,
    rule: gtk::TextTag,
    task_marker: gtk::TextTag,
    hashtag: gtk::TextTag,
    list_marker: gtk::TextTag,
    markup: gtk::TextTag,
    /// Hides markup in live preview. Highest priority.
    hidden: gtk::TextTag,
    live: Cell<bool>,
    /// All markup from the last parse, in character offsets.
    markup_spans: RefCell<Vec<Markup>>,
    /// Which entries of `markup_spans` are currently shown; empty after a re-parse.
    shown: RefCell<Vec<bool>>,
}

/// A piece of syntax and the element whose contact with the cursor reveals it.
struct Markup {
    range: Range<i32>,
    element: Range<i32>,
}

/// Colours for light or dark style; all other tag properties do not depend on it.
struct Palette {
    dim: RGBA,
    link: RGBA,
    tag: RGBA,
    math: RGBA,
    code_background: RGBA,
}

impl Palette {
    fn new(dark: bool) -> Self {
        // Adwaita palette: blue 3 / purple 3 / green 4 on light, lighter shades on dark.
        if dark {
            Self {
                dim: RGBA::new(1.0, 1.0, 1.0, 0.45),
                link: rgb(0x78, 0xae, 0xed),
                tag: rgb(0xdc, 0x8a, 0xdd),
                math: rgb(0x8f, 0xf0, 0xa4),
                code_background: RGBA::new(1.0, 1.0, 1.0, 0.07),
            }
        } else {
            Self {
                dim: RGBA::new(0.0, 0.0, 0.0, 0.45),
                link: rgb(0x1c, 0x71, 0xd8),
                tag: rgb(0x91, 0x41, 0xac),
                math: rgb(0x26, 0xa2, 0x69),
                code_background: RGBA::new(0.0, 0.0, 0.0, 0.05),
            }
        }
    }
}

fn rgb(r: u8, g: u8, b: u8) -> RGBA {
    RGBA::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0)
}

fn monospace() -> gtk::TextTag {
    gtk::TextTag::builder().family("monospace").build()
}

impl Highlighter {
    /// Creates the tags in `buffer`'s tag table. Tags created later take priority,
    /// so markup dimming wins over link colour, and inline code over its paragraph.
    pub fn new(buffer: &gtk::TextBuffer, dark: bool, live: bool) -> Self {
        let block_quote = gtk::TextTag::builder()
            .left_margin(44)
            .style(pango::Style::Italic)
            .build();
        let table = monospace();
        let code_block = monospace();
        let front_matter = monospace();
        let html = monospace();
        let headings = HEADING_SCALES.map(|scale| {
            gtk::TextTag::builder().weight(700).scale(scale).build()
        });
        let strong = gtk::TextTag::builder().weight(700).build();
        let emphasis = gtk::TextTag::builder().style(pango::Style::Italic).build();
        let strikethrough = gtk::TextTag::builder().strikethrough(true).build();
        let link = gtk::TextTag::new(None);
        let footnote = gtk::TextTag::builder().rise(4 * pango::SCALE).scale(0.85).build();
        let hashtag = gtk::TextTag::new(None);
        let math = monospace();
        let code = monospace();
        let rule = gtk::TextTag::new(None);
        let task_marker = gtk::TextTag::builder().family("monospace").weight(700).build();
        let list_marker = gtk::TextTag::new(None);
        let markup = gtk::TextTag::new(None);
        let hidden = gtk::TextTag::builder().invisible(true).build();

        let tag_table = buffer.tag_table();
        for tag in [&block_quote, &table, &code_block, &front_matter, &html]
            .into_iter()
            .chain(&headings)
            .chain([
                &strong,
                &emphasis,
                &strikethrough,
                &link,
                &footnote,
                &hashtag,
                &math,
                &code,
                &rule,
                &task_marker,
                &list_marker,
                &markup,
                &hidden,
            ])
        {
            tag_table.add(tag);
        }

        let highlighter = Self {
            headings,
            strong,
            emphasis,
            strikethrough,
            code,
            code_block,
            math,
            link,
            footnote,
            block_quote,
            table,
            front_matter,
            html,
            rule,
            task_marker,
            hashtag,
            list_marker,
            markup,
            hidden,
            live: Cell::new(live),
            markup_spans: RefCell::default(),
            shown: RefCell::default(),
        };
        highlighter.set_dark(dark);
        highlighter
    }

    /// Updates the colours for the light or dark style.
    pub fn set_dark(&self, dark: bool) {
        let palette = Palette::new(dark);
        for tag in [&self.markup, &self.list_marker, &self.front_matter, &self.html, &self.rule] {
            tag.set_foreground_rgba(Some(&palette.dim));
        }
        for tag in [&self.link, &self.footnote, &self.task_marker] {
            tag.set_foreground_rgba(Some(&palette.link));
        }
        self.hashtag.set_foreground_rgba(Some(&palette.tag));
        self.math.set_foreground_rgba(Some(&palette.math));
        self.code.set_background_rgba(Some(&palette.code_background));
        self.code_block
            .set_paragraph_background_rgba(Some(&palette.code_background));
    }

    fn tag(&self, style: Style) -> &gtk::TextTag {
        match style {
            Style::Heading(level) => {
                let index = usize::from(level.clamp(1, 6)) - 1;
                &self.headings[index]
            }
            Style::Strong => &self.strong,
            Style::Emphasis => &self.emphasis,
            Style::Strikethrough => &self.strikethrough,
            Style::Code => &self.code,
            Style::CodeBlock => &self.code_block,
            Style::Math => &self.math,
            Style::Link => &self.link,
            Style::FootnoteReference => &self.footnote,
            Style::BlockQuote => &self.block_quote,
            Style::Table => &self.table,
            Style::FrontMatter => &self.front_matter,
            Style::Html => &self.html,
            Style::Rule => &self.rule,
            Style::TaskMarker => &self.task_marker,
            Style::Tag => &self.hashtag,
            Style::ListMarker => &self.list_marker,
            Style::Markup => &self.markup,
        }
    }

    fn all_tags(&self) -> impl Iterator<Item = &gtk::TextTag> {
        self.headings.iter().chain([
            &self.strong,
            &self.emphasis,
            &self.strikethrough,
            &self.code,
            &self.code_block,
            &self.math,
            &self.link,
            &self.footnote,
            &self.block_quote,
            &self.table,
            &self.front_matter,
            &self.html,
            &self.rule,
            &self.task_marker,
            &self.hashtag,
            &self.list_marker,
            &self.markup,
        ])
    }

    /// Switches between live preview (markup hidden away from the cursor) and source.
    pub fn set_live(&self, buffer: &gtk::TextBuffer, live: bool) {
        self.live.set(live);
        self.update_hidden(buffer, true);
    }

    /// Hides each piece of markup whose element the cursor or selection does not
    /// touch, or shows all of it in source mode. Only markup whose visibility
    /// changed is re-tagged, unless `force` re-tags all of it.
    pub fn update_hidden(&self, buffer: &gtk::TextBuffer, force: bool) {
        let live = self.live.get();
        let (from, to) = selection(buffer);
        // Neither is borrowed across the GTK calls below.
        let markup = self.markup_spans.take();
        let previous = self.shown.take();
        let shown: Vec<bool> = markup
            .iter()
            .map(|m| !live || (m.element.start <= to && m.element.end >= from))
            .collect();
        let set_hidden = |m: &Markup, hidden: bool| {
            let (start, end) = (buffer.iter_at_offset(m.range.start), buffer.iter_at_offset(m.range.end));
            if hidden {
                buffer.apply_tag(&self.hidden, &start, &end);
            } else {
                buffer.remove_tag(&self.hidden, &start, &end);
            }
        };
        if force || previous.len() != shown.len() {
            let (start, end) = buffer.bounds();
            buffer.remove_tag(&self.hidden, &start, &end);
            for (m, _) in markup.iter().zip(&shown).filter(|(_, shown)| !**shown) {
                set_hidden(m, true);
            }
        } else {
            for ((m, now), before) in markup.iter().zip(&shown).zip(&previous) {
                if now != before {
                    set_hidden(m, !now);
                }
            }
        }
        self.markup_spans.replace(markup);
        self.shown.replace(shown);
    }

    /// Re-parses the whole buffer and replaces all style tags, including hidden markup.
    /// Changes tags only, never text, so it does not emit `changed` or touch undo.
    pub fn apply(&self, buffer: &gtk::TextBuffer) {
        let (start, end) = buffer.bounds();
        let text = buffer.text(&start, &end, true);
        let spans = markdown::highlight(&text);
        for tag in self.all_tags() {
            buffer.remove_tag(tag, &start, &end);
        }
        let mut markup = Vec::new();
        for span in char_spans(&text, &spans) {
            let style = span.style;
            buffer.apply_tag(
                self.tag(style),
                &buffer.iter_at_offset(span.range.start),
                &buffer.iter_at_offset(span.range.end),
            );
            if style == Style::Markup {
                markup.push(Markup { range: span.range, element: span.element });
            }
        }
        self.markup_spans.replace(markup);
        self.update_hidden(buffer, true);
    }
}

/// Character offsets of the selection, or the cursor twice if nothing is selected.
fn selection(buffer: &gtk::TextBuffer) -> (i32, i32) {
    let insert = buffer.iter_at_mark(&buffer.get_insert()).offset();
    let bound = buffer.iter_at_mark(&buffer.selection_bound()).offset();
    (insert.min(bound), insert.max(bound))
}

/// A span in GTK character offsets.
#[derive(Debug, PartialEq)]
struct CharSpan {
    range: Range<i32>,
    style: Style,
    element: Range<i32>,
}

/// Converts the core's byte ranges to the character offsets GTK uses, in one pass.
/// Spans beyond GTK's `i32` offsets are dropped.
fn char_spans(text: &str, spans: &[Span]) -> Vec<CharSpan> {
    let mut bounds: Vec<usize> = spans
        .iter()
        .flat_map(|span| [span.range.start, span.range.end, span.element.start, span.element.end])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    let mut chars_at = Vec::with_capacity(bounds.len());
    let (mut byte, mut chars) = (0, 0usize);
    for &bound in &bounds {
        chars += text.get(byte..bound).map_or(0, |part| part.chars().count());
        byte = bound;
        chars_at.push(i32::try_from(chars).ok());
    }
    let to_chars = |byte: usize| bounds.binary_search(&byte).ok().and_then(|i| chars_at[i]);
    let convert = |range: &Range<usize>| Some(to_chars(range.start)?..to_chars(range.end)?);
    spans
        .iter()
        .filter_map(|span| {
            Some(CharSpan { range: convert(&span.range)?, style: span.style, element: convert(&span.element)? })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_spans_count_characters_not_bytes() {
        let text = "ä **ö** ü";
        let spans = [Span { range: 3..5, style: Style::Markup, element: 3..9 }];
        assert_eq!(text.get(3..9), Some("**ö**"));
        assert_eq!(
            char_spans(text, &spans),
            [CharSpan { range: 2..4, style: Style::Markup, element: 2..7 }]
        );
    }
}
