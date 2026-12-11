//! Markdown syntax highlighting for the source editor (ADR-0007).
//!
//! The core parses the text into styled byte ranges; this module maps each style
//! to a `GtkTextTag` and applies the tags to the buffer.

use std::ops::Range;

use gtk::gdk::RGBA;
use gtk::pango;
use gtk::prelude::*;
use vibemata_core::markdown::{self, Span, Style};

/// Heading sizes relative to body text, for levels 1 to 6.
const HEADING_SCALES: [f64; 6] = [1.6, 1.4, 1.25, 1.1, 1.0, 1.0];

/// Text tags for each highlight style. They belong to one buffer's tag table.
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
    markup: gtk::TextTag,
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
    pub fn new(buffer: &gtk::TextBuffer, dark: bool) -> Self {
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
        let markup = gtk::TextTag::new(None);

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
                &markup,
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
            markup,
        };
        highlighter.set_dark(dark);
        highlighter
    }

    /// Updates the colours for the light or dark style.
    pub fn set_dark(&self, dark: bool) {
        let palette = Palette::new(dark);
        for tag in [&self.markup, &self.front_matter, &self.html, &self.rule] {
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
            &self.markup,
        ])
    }

    /// Re-parses the whole buffer and replaces the highlighting tags.
    /// Changes tags only, never text, so it does not emit `changed` or touch undo.
    pub fn apply(&self, buffer: &gtk::TextBuffer) {
        let (start, end) = buffer.bounds();
        let text = buffer.text(&start, &end, true);
        let spans = markdown::highlight(&text);
        for tag in self.all_tags() {
            buffer.remove_tag(tag, &start, &end);
        }
        for (range, style) in char_ranges(&text, &spans) {
            let (Ok(from), Ok(to)) = (i32::try_from(range.start), i32::try_from(range.end)) else {
                continue;
            };
            buffer.apply_tag(self.tag(style), &buffer.iter_at_offset(from), &buffer.iter_at_offset(to));
        }
    }
}

/// Converts the core's byte ranges to the character offsets GTK uses, in one pass.
fn char_ranges(text: &str, spans: &[Span]) -> Vec<(Range<usize>, Style)> {
    let mut bounds: Vec<usize> = spans
        .iter()
        .flat_map(|span| [span.range.start, span.range.end])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    let mut chars_at = Vec::with_capacity(bounds.len());
    let (mut byte, mut chars) = (0, 0);
    for &bound in &bounds {
        chars += text.get(byte..bound).map_or(0, |part| part.chars().count());
        byte = bound;
        chars_at.push(chars);
    }
    let to_chars = |byte: usize| bounds.binary_search(&byte).map(|i| chars_at[i]).unwrap_or(0);
    spans
        .iter()
        .map(|span| (to_chars(span.range.start)..to_chars(span.range.end), span.style))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_ranges_count_characters_not_bytes() {
        let text = "ä **ö** ü";
        let spans = [Span { range: 3..9, style: Style::Strong }];
        assert_eq!(text.get(3..9), Some("**ö**"));
        assert_eq!(char_ranges(text, &spans), [(2..7, Style::Strong)]);
    }
}
