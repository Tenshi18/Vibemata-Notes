//! Markdown styling for the editor (ADR-0007).
//!
//! The core parses the text into styled byte ranges; this module maps each style
//! to a `GtkTextTag` and applies the tags to the buffer. In live preview, syntax
//! punctuation ([`Style::Markup`]) is made invisible except where the cursor or
//! selection touches its element, so the text reads as rendered but stays editable.
//! Task markers and bullets are made transparent instead and covered by
//! checkboxes and `•` ([`crate::overlays`]).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;

use gtk::gdk::RGBA;
use gtk::{glib, pango};
use gtk::prelude::*;
use vibemata_core::markdown::{self, Span, Style};

use crate::overlays::{Overlay, Overlays};

/// Heading sizes relative to body text, for levels 1 to 6.
const HEADING_SCALES: [f64; 6] = [1.6, 1.4, 1.25, 1.1, 1.0, 1.0];
// CommonMark permits up to nine digits in a list marker.
const MAX_SHIFT: i32 = 8;
const MARKER_FEATURES: &str = "tnum=1,kern=0";

/// Text tags for each style, plus the live-preview state. The tags belong to one
/// buffer's tag table.
pub struct Highlighter {
    headings: [gtk::TextTag; 6],
    strong: gtk::TextTag,
    emphasis: gtk::TextTag,
    strikethrough: gtk::TextTag,
    code: gtk::TextTag,
    code_block: gtk::TextTag,
    highlight: gtk::TextTag,
    code_label: gtk::TextTag,
    code_keyword: gtk::TextTag,
    code_string: gtk::TextTag,
    code_comment: gtk::TextTag,
    bullet: gtk::TextTag,
    math: gtk::TextTag,
    link: gtk::TextTag,
    footnote: gtk::TextTag,
    block_quote: gtk::TextTag,
    table: gtk::TextTag,
    front_matter: gtk::TextTag,
    html: gtk::TextTag,
    rule: gtk::TextTag,
    task_marker: gtk::TextTag,
    completed: gtk::TextTag,
    hashtag: gtk::TextTag,
    list_marker: gtk::TextTag,
    number_offsets: Vec<gtk::TextTag>,
    margin_digits: i32,
    markup: gtk::TextTag,
    /// Hides markup in live preview.
    hidden: gtk::TextTag,
    /// Paints task markers and bullets in the background colour under their
    /// overlays. Highest priority.
    ghost: gtk::TextTag,
    /// Under a checkbox: shrinks the bullet before the task marker to almost no
    /// width. Not invisible: GTK reported positions after invisible text wrongly.
    squeeze: gtk::TextTag,
    /// Under a checkbox: the task marker in smaller, regular monospace instead of
    /// bold, so task text starts close to where bullet text does.
    task_font: gtk::TextTag,
    editor: gtk::TextView,
    overlays: Overlays,
    pub source_image: adw::Banner,
    grid_anchor: gtk::TextTag,
    grid_header: gtk::TextTag,
    grid_footer: gtk::TextTag,
    grid_hidden: gtk::TextTag,
    live: std::rc::Rc<Cell<bool>>,
    /// All concealable syntax from the last parse, in character offsets.
    concealed: RefCell<Vec<Concealed>>,
    /// Which entries of `concealed` are currently shown as source; empty after a
    /// re-parse.
    shown: RefCell<Vec<bool>>,
}

/// Syntax that live preview conceals unless the cursor or selection touches its
/// element.
struct Concealed {
    range: Range<i32>,
    element: Range<i32>,
    kind: Conceal,
}

enum Conceal {
    Table(std::rc::Rc<crate::table_preview::Row>),
    Separator,
    /// Markup: made invisible.
    Hide,
    CodeHeader,
    Rule,
    Quote,
    /// A bullet and task marker (`- [ ]`, the concealed range): painted in the
    /// background colour and covered by a checkbox. Nothing before it on the line
    /// is invisible, so GTK reports its position correctly; text after invisible
    /// text on a line was reported as if the invisible text were still there.
    Checkbox { checked: bool, marker: Range<i32> },
    /// A bullet: made transparent and covered by `•`.
    Bullet,
}

/// Colours for light or dark style; all other tag properties do not depend on it.
struct Palette {
    /// Adwaita's view background, used if the theme does not name its own.
    background: RGBA,
    dim: RGBA,
    link: RGBA,
    tag: RGBA,
    math: RGBA,
    code_background: RGBA,
    highlight: RGBA,
    inline_background: RGBA,
    string: RGBA,
}

impl Palette {
    fn new(dark: bool) -> Self {
        // Adwaita palette: blue 3 / purple 3 / green 4 on light, lighter shades on dark.
        if dark {
            Self {
                background: rgb(0x1d, 0x1d, 0x20),
                dim: RGBA::new(1.0, 1.0, 1.0, 0.45),
                link: rgb(0x78, 0xae, 0xed),
                tag: rgb(0xdc, 0x8a, 0xdd),
                math: rgb(0x8f, 0xf0, 0xa4),
                code_background: RGBA::new(1.0, 1.0, 1.0, 0.065),
                highlight: RGBA::new(1.0, 0.78, 0.16, 0.30),
                inline_background: RGBA::new(0.58, 0.72, 1.0, 0.15),
                string: rgb(0x9c, 0xd9, 0xac),
            }
        } else {
            Self {
                background: rgb(0xff, 0xff, 0xff),
                dim: RGBA::new(0.0, 0.0, 0.0, 0.45),
                link: rgb(0x1c, 0x71, 0xd8),
                tag: rgb(0x91, 0x41, 0xac),
                math: rgb(0x26, 0xa2, 0x69),
                code_background: RGBA::new(0.0, 0.0, 0.0, 0.05),
                highlight: RGBA::new(1.0, 0.83, 0.17, 0.48),
                inline_background: RGBA::new(0.12, 0.34, 0.65, 0.10),
                string: rgb(0x18, 0x70, 0x42),
            }
        }
    }
}

/// The theme's view background colour (`view_bg_color` in Adwaita).
#[allow(deprecated)] // GTK 4.10 deprecated named-colour lookup without a replacement.
fn view_background(editor: &gtk::TextView) -> Option<RGBA> {
    editor.style_context().lookup_color("view_bg_color")
}

fn rgb(r: u8, g: u8, b: u8) -> RGBA {
    RGBA::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0)
}

fn monospace() -> gtk::TextTag {
    gtk::TextTag::builder().family("monospace").build()
}

impl Highlighter {
    /// Creates the tags in the editor buffer's tag table. Tags created later take
    /// priority, so markup dimming wins over link colour, and inline code over its
    /// paragraph.
    pub fn new(editor: &gtk::TextView, dark: bool, live: bool) -> Self {
        let buffer = editor.buffer();
        let block_quote = gtk::TextTag::builder()
            .left_margin(editor.left_margin() + 20)
            .style(pango::Style::Italic)
            .build();
        let table = monospace();
        let code_block = gtk::TextTag::builder()
            .family("monospace")
            .scale(0.94)
            .left_margin(editor.left_margin() + 14)
            .right_margin(editor.right_margin() + 14)
            .pixels_above_lines(2)
            .pixels_below_lines(2)
            .build();
        let highlight = gtk::TextTag::new(None);
        let code_label = gtk::TextTag::builder()
            .family("sans-serif")
            .weight(700)
            .scale(0.80)
            .letter_spacing(pango::SCALE)
            .pixels_above_lines(7)
            .pixels_below_lines(7)
            .build();
        let code_keyword = gtk::TextTag::builder().weight(600).build();
        let code_string = gtk::TextTag::new(None);
        let code_comment = gtk::TextTag::builder().style(pango::Style::Italic).build();
        let bullet = gtk::TextTag::builder().letter_spacing(4 * pango::SCALE).build();
        let front_matter = monospace();
        let html = monospace();
        let headings = HEADING_SCALES.map(|scale| {
            gtk::TextTag::builder()
                .weight(700)
                .scale(scale)
                .pixels_above_lines(8)
                .pixels_below_lines(4)
                .build()
        });
        let strong = gtk::TextTag::builder().weight(700).build();
        let emphasis = gtk::TextTag::builder().style(pango::Style::Italic).build();
        let strikethrough = gtk::TextTag::builder().strikethrough(true).build();
        let link = gtk::TextTag::new(None);
        let footnote = gtk::TextTag::builder().rise(4 * pango::SCALE).scale(0.85).build();
        let hashtag = gtk::TextTag::new(None);
        let math = monospace();
        let code = gtk::TextTag::builder().family("monospace").scale(0.94).build();
        let rule = gtk::TextTag::new(None);
        let task_marker = gtk::TextTag::builder().family("monospace").weight(700).build();
        let completed = gtk::TextTag::builder().strikethrough(true).build();
        // Keep equal-length numbers aligned even when the font narrows "1"
        // or kerns a digit against the following punctuation.
        let list_marker = gtk::TextTag::builder().font_features(MARKER_FEATURES).build();
        // Measure with the same tabular figures used for the markers.
        let digit = editor.create_pango_layout(Some("0"));
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFontFeatures::new(MARKER_FEATURES));
        digit.set_attributes(Some(&attrs));
        let width = digit.pixel_size().0.max(1);
        let margin = editor.left_margin();
        let margin_digits = (margin / width).min(MAX_SHIFT);
        // Negative shifts use a hanging indent to restore the normal margin
        // on wrapped lines. Positive shifts only indent the first line.
        let number_offsets: Vec<_> = (-margin_digits..=MAX_SHIFT)
            .map(|shift| {
                let pixels = shift * width;
                gtk::TextTag::builder()
                    .left_margin(margin + pixels.min(0))
                    .indent(pixels)
                    .build()
            })
            .collect();
        let markup = gtk::TextTag::new(None);
        let hidden = gtk::TextTag::builder().invisible(true).build();
        // Painted in the view's background colour (set in `set_dark`). A transparent
        // colour does not work: GTK draws alpha 0 as opaque, and a tiny alpha
        // stopped all text from being drawn.
        let ghost = gtk::TextTag::new(None);
        let squeeze = gtk::TextTag::builder().scale(0.01).build();
        // Monospace, so `[ ]` and `[x]` are equally wide and checking a task
        // does not shift its text; smaller than body text, so it is only slightly
        // wider than the checkbox.
        let task_font = gtk::TextTag::builder()
            .family("monospace")
            .weight(400)
            .scale(0.75)
            .build();

        // Retain one tiny glyph per row to anchor the overlay and reserve
        // vertical space. All other characters remain in the source buffer.
        let grid_anchor = gtk::TextTag::builder()
            .invisible(false)
            .pixels_above_lines(17)
            .pixels_below_lines(17)
            .scale(0.01)
            .build();
        let grid_header = gtk::TextTag::builder()
            .pixels_above_lines(17 + crate::table_preview::TOP)
            .build();
        let grid_footer = gtk::TextTag::builder()
            .pixels_below_lines(17 + crate::table_preview::FOOTER)
            .build();
        let grid_hidden = gtk::TextTag::builder().invisible(true).build();
        let tag_table = buffer.tag_table();
        for tag in [&block_quote, &table, &code_block, &front_matter, &html]
            .into_iter()
            .chain(&headings)
            .chain(&number_offsets)
            .chain([
                &strong,
                &emphasis,
                &strikethrough,
                &link,
                &footnote,
                &hashtag,
                &math,
                &code,
                &highlight,
                &code_keyword,
                &code_string,
                &code_comment,
                &bullet,
                &rule,
                &task_marker,
                &completed,
                &list_marker,
                &markup,
                &code_label,
                &hidden,
                &ghost,
                &squeeze,
                &task_font,
                &grid_hidden,
                &grid_anchor,
                &grid_header,
                &grid_footer,
            ])
        {
            tag_table.add(tag);
        }

        let live = std::rc::Rc::new(Cell::new(live));
        let highlighter = Self {
            headings,
            strong,
            emphasis,
            strikethrough,
            code,
            code_block,
            highlight,
            code_label,
            code_keyword,
            code_string,
            code_comment,
            bullet,
            math,
            link,
            footnote,
            block_quote,
            table,
            front_matter,
            html,
            rule,
            task_marker,
            completed,
            hashtag,
            list_marker,
            number_offsets,
            margin_digits,
            markup,
            hidden,
            ghost,
            squeeze,
            task_font,
            overlays: Overlays::new(editor, live.clone()),
            grid_hidden,
            grid_anchor,
            grid_header,
            grid_footer,
            source_image: adw::Banner::builder()
                .title("")
                .use_markup(false)
                .button_label("View Image")
                .revealed(false)
                .build(),
            editor: editor.clone(),
            live,
            concealed: RefCell::default(),
            shown: RefCell::default(),
        };
        highlighter.set_dark(dark);
        highlighter
    }

    /// Updates the colours for the light or dark style.
    pub fn set_dark(&self, dark: bool) {
        let palette = Palette::new(dark);
        self.ghost.set_foreground_rgba(Some(&palette.background));
        self.grid_anchor.set_foreground_rgba(Some(&palette.background));
        // The theme's own colour is only known once its style sheet has been
        // reloaded for the new style, which happens after this notification.
        let (editor, ghost) = (self.editor.clone(), self.ghost.clone());
        glib::idle_add_local_once(move || {
            if let Some(background) = view_background(&editor) {
                ghost.set_foreground_rgba(Some(&background));
            }
        });
        for tag in [&self.markup, &self.list_marker, &self.front_matter, &self.html, &self.rule, &self.completed] {
            tag.set_foreground_rgba(Some(&palette.dim));
        }
        for tag in [&self.link, &self.footnote, &self.task_marker] {
            tag.set_foreground_rgba(Some(&palette.link));
        }
        self.hashtag.set_foreground_rgba(Some(&palette.tag));
        self.math.set_foreground_rgba(Some(&palette.math));
        self.highlight.set_background_rgba(Some(&palette.highlight));
        self.code.set_background_rgba(Some(&palette.inline_background));
        self.code.set_foreground_rgba(Some(&palette.link));
        self.code_label.set_foreground_rgba(Some(&palette.link));
        self.code_label.set_paragraph_background_rgba(Some(&palette.inline_background));
        self.code_keyword.set_foreground_rgba(Some(&palette.tag));
        self.code_string.set_foreground_rgba(Some(&palette.string));
        self.code_comment.set_foreground_rgba(Some(&palette.dim));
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
            Style::Highlight => &self.highlight,
            Style::CodeLabel => &self.markup,
            Style::CodeKeyword => &self.code_keyword,
            Style::CodeString => &self.code_string,
            Style::CodeComment => &self.code_comment,
            Style::Math => &self.math,
            Style::Link => &self.link,
            Style::FootnoteReference => &self.footnote,
            Style::BlockQuote => &self.block_quote,
            Style::Table => &self.table,
            Style::FrontMatter => &self.front_matter,
            Style::Html => &self.html,
            Style::Rule => &self.rule,
            Style::TaskMarker { .. } => &self.task_marker,
            Style::CompletedTask => &self.completed,
            Style::Tag => &self.hashtag,
            Style::ListMarker => &self.list_marker,
            Style::Bullet => &self.bullet,
            Style::Markup => &self.markup,
        }
    }

    fn all_tags(&self) -> impl Iterator<Item = &gtk::TextTag> {
        self.headings.iter().chain(&self.number_offsets).chain([
            &self.strong,
            &self.emphasis,
            &self.strikethrough,
            &self.code,
            &self.code_block,
            &self.highlight,
            &self.code_keyword,
            &self.code_string,
            &self.code_comment,
            &self.bullet,
            &self.math,
            &self.link,
            &self.footnote,
            &self.block_quote,
            &self.table,
            &self.front_matter,
            &self.html,
            &self.rule,
            &self.task_marker,
            &self.completed,
            &self.hashtag,
            &self.list_marker,
            &self.markup,
        ])
    }

    /// Old character ranges cannot be used while the next parse is pending.
    pub fn invalidate_positions(&self) {
        self.concealed.borrow_mut().clear();
        self.shown.borrow_mut().clear();
        self.overlays.invalidate_positions();
    }

    pub fn watch_selection(&self, buffer: &gtk::TextBuffer) {
        self.overlays.watch_selection(buffer);
    }

    /// A check for whether all checkbox and bullet moves have been carried out.
    pub fn overlays_settled_probe(&self) -> impl Fn() -> bool + 'static {
        self.overlays.settled_probe()
    }

    /// Switches between live preview (markup hidden away from the cursor) and source.
    pub fn set_live(&self, buffer: &gtk::TextBuffer, live: bool) {
        if self.live.replace(live) == live {
            return;
        }
        // Retiring preview widgets must precede changing the visible text.
        // Scrolling can force layout, so wait for the new layout to settle.
        // Keep the direction of the selection. Only restore it synchronously,
        // so a click or keystroke before the next frame always wins.
        let (insert, bound) = selection_marks(buffer);
        self.overlays.clear();
        self.update_hidden(buffer, true);
        if selection_marks(buffer) != (insert, bound) {
            buffer.select_range(&buffer.iter_at_offset(insert), &buffer.iter_at_offset(bound));
        }
        if self.editor.is_mapped() && buffer.char_count() > 0 {
            self.overlays.scroll_after_layout();
        }
    }

    /// Conceals each piece of syntax whose element the cursor or selection does
    /// not touch, or shows all of it in source mode. Only syntax whose visibility
    /// changed is re-tagged, unless `force` re-tags all of it. Then updates the
    /// checkboxes and bullets drawn over the text.
    pub fn update_hidden(&self, buffer: &gtk::TextBuffer, force: bool) {
        let live = self.live.get();
        if !live && !force {
            return; // Cursor movement in Source cannot change visibility.
        }
        let (insert, bound) = selection_marks(buffer);
        let (from, to) = (insert.min(bound), insert.max(bound));
        // Neither is borrowed across the GTK calls below.
        let concealed = self.concealed.take();
        let previous = self.shown.take();
        let shown: Vec<bool> = concealed
            .iter()
            .map(|c| match c.kind {
                // Selection must not replace the grid under a drag or a cell editor.
                Conceal::Quote | Conceal::Table(_) | Conceal::Separator => !live,
                _ => !live || (c.element.start <= to && c.element.end >= from),
            })
            .collect();
        let set_tag = |tag: &gtk::TextTag, range: &Range<i32>, on: bool| {
            let (start, end) = (buffer.iter_at_offset(range.start), buffer.iter_at_offset(range.end));
            if on {
                buffer.apply_tag(tag, &start, &end);
            } else {
                buffer.remove_tag(tag, &start, &end);
            }
        };
        let set_concealed = |c: &Concealed, conceal: bool| match &c.kind {
            Conceal::Table(row) => {
                let first = c.range.start + 1;
                set_tag(&self.grid_anchor, &(c.range.start..first), conceal);
                if row.header {
                    set_tag(&self.grid_header, &(c.range.start..first), conceal);
                }
                if row.last {
                    set_tag(&self.grid_footer, &(c.range.start..first), conceal);
                }
                if first < c.range.end {
                    set_tag(&self.grid_hidden, &(first..c.range.end), conceal);
                }
            }
            Conceal::Separator => set_tag(&self.grid_hidden, &c.range, conceal),
            Conceal::Hide => set_tag(&self.hidden, &c.range, conceal),
            Conceal::CodeHeader => set_tag(&self.code_label, &c.range, conceal),
            Conceal::Quote => {}
            Conceal::Rule | Conceal::Bullet => set_tag(&self.ghost, &c.range, conceal),
            Conceal::Checkbox { marker, .. } => {
                set_tag(&self.ghost, &c.range, conceal);
                set_tag(&self.squeeze, &(c.range.start..marker.start), conceal);
                set_tag(&self.task_font, marker, conceal);
            }
        };
        if force || previous.len() != shown.len() {
            let (start, end) = buffer.bounds();
            for tag in [&self.hidden, &self.ghost, &self.squeeze, &self.task_font, &self.code_label, &self.grid_hidden, &self.grid_anchor, &self.grid_header, &self.grid_footer] {
                buffer.remove_tag(tag, &start, &end);
            }
            for (c, _) in concealed.iter().zip(&shown).filter(|(_, shown)| !**shown) {
                set_concealed(c, true);
            }
        } else {
            for ((c, now), before) in concealed.iter().zip(&shown).zip(&previous) {
                if now != before {
                    set_concealed(c, !now);
                }
            }
        }
        let overlays: Vec<Overlay> = concealed
            .iter()
            .zip(&shown)
            .filter(|(_, shown)| !**shown)
            .filter_map(|(c, _)| match &c.kind {
                Conceal::Checkbox { checked, marker } => Some(Overlay::Checkbox {
                    cover: c.range.clone(),
                    marker: marker.clone(),
                    checked: *checked,
                }),
                Conceal::Bullet => Some(Overlay::Bullet { marker: c.range.clone() }),
                Conceal::Quote => Some(Overlay::Quote(c.range.clone())),
                Conceal::Rule => Some(Overlay::Rule(c.range.clone())),
                Conceal::Table(row) => Some(Overlay::Table(std::rc::Rc::clone(row))),
                Conceal::Hide | Conceal::CodeHeader | Conceal::Separator => None,
            })
            .collect();
        self.concealed.replace(concealed);
        self.shown.replace(shown);
        if live {
            crate::profile::time("    overlays", || self.overlays.set(&overlays));
        }
    }

    /// Re-parses the whole buffer and replaces all style tags, including concealed
    /// syntax. Changes tags only, never text, so it does not emit `changed` or touch
    /// undo.
    pub fn apply(&self, buffer: &gtk::TextBuffer) {
        self.overlays.invalidate_layout();
        let (start, end) = buffer.bounds();
        let text = buffer.text(&start, &end, true);
        let (spans, tables) = crate::profile::time("  parse", || markdown::highlight_with_tables(&text));
        let source = spans.iter().rev().filter(|span| span.style == Style::Link)
            .find_map(|span| vibemata_core::vault::ocr_source_name(&text[span.range.clone()]));
        self.source_image.set_title(source.unwrap_or_default());
        self.source_image.set_revealed(source.is_some());
        let mut grids = spans.iter().filter(|span| span.style == Style::Table).zip(tables).enumerate();
        crate::profile::time("  remove tags", || {
            for tag in self.all_tags() {
                buffer.remove_tag(tag, &start, &end);
            }
        });
        let tagging = std::time::Instant::now();
        let mut concealed = Vec::new();
        let converted = char_spans(&text, &spans);
        let widest = list_widths(&converted);
        let mut quote_end = 0;
        for span in converted {
            let style = span.style;
            let start = buffer.iter_at_offset(span.range.start);
            let end = buffer.iter_at_offset(span.range.end);
            buffer.apply_tag(self.tag(style), &start, &end);
            // Paragraph margins would also move any preceding quote or bullet.
            if span.digits > 0 && start.starts_line() {
                let shift = number_shift(span.digits, widest[&span.element.start], self.margin_digits);
                if shift != 0 {
                    let tag = &self.number_offsets[(shift + self.margin_digits) as usize];
                    buffer.apply_tag(tag, &start, &end);
                }
            }
            let mut element = span.element;
            let (range, kind) = match style {
                Style::Table => {
                    let Some((number, (raw, table))) = grids.next() else { continue };
                    if !start.starts_line() {
                        continue;
                    }
                    if let Some(grid) = crate::table_preview::grid(&text, raw.range.clone(), span.range.start, number, table) {
                        let last = grid.rows.last().expect("table header").range.end.max(grid.separator.end - 1);
                        let element = span.range.start..last;
                        concealed.push(Concealed {
                            range: grid.separator,
                            element: element.clone(),
                            kind: Conceal::Separator,
                        });
                        for row in grid.rows {
                            concealed.push(Concealed {
                                range: row.range.clone(),
                                element: element.clone(),
                                kind: Conceal::Table(row),
                            });
                        }
                    }
                    continue;
                }
                Style::Markup => (span.range, Conceal::Hide),
                // Paragraph properties must cover the hidden opening fence too.
                Style::CodeLabel => (element.start..span.range.end, Conceal::CodeHeader),
                Style::Rule => (span.range, Conceal::Rule),
                // One rail for a quote, including nested paragraphs.
                Style::BlockQuote if span.range.start >= quote_end => {
                    quote_end = span.range.end;
                    (span.range, Conceal::Quote)
                }
                Style::TaskMarker { checked } => {
                    // Reveal the original marker even at the start of the task
                    // text. Only the marker itself is covered by the widget.
                    let cover = element.clone();
                    if matches!(end.char(), ' ' | '\t') {
                        element.end += 1;
                    }
                    (cover, Conceal::Checkbox { checked, marker: span.range })
                }
                Style::Bullet => (span.range, Conceal::Bullet),
                _ => continue,
            };
            concealed.push(Concealed { range, element, kind });
        }
        crate::profile::note(|| {
            format!("  apply {} spans: {:.1} ms", spans.len(), tagging.elapsed().as_secs_f64() * 1000.0)
        });
        self.concealed.replace(concealed);
        crate::profile::time("  conceal + overlays", || self.update_hidden(buffer, true));
    }
}

/// Character offsets in GTK's select_range order, including backward selections.
fn selection_marks(buffer: &gtk::TextBuffer) -> (i32, i32) {
    let insert = buffer.iter_at_mark(&buffer.get_insert()).offset();
    let bound = buffer.iter_at_mark(&buffer.selection_bound()).offset();
    (insert, bound)
}

/// A span in GTK character offsets.
#[derive(Debug, PartialEq)]
struct CharSpan {
    range: Range<i32>,
    style: Style,
    element: Range<i32>,
    digits: i32,
}

fn list_widths(spans: &[CharSpan]) -> HashMap<i32, i32> {
    let mut widths = HashMap::new();
    for span in spans.iter().filter(|s| s.digits > 0) {
        let width = widths.entry(span.element.start).or_insert(0);
        *width = span.digits.max(*width);
    }
    widths
}

/// Keep the units digit in its usual column unless the widest number
/// would extend past the left edge of the editor.
fn number_shift(digits: i32, widest: i32, margin_digits: i32) -> i32 {
    (widest - margin_digits).max(1) - digits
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
            let digits = if span.style == Style::ListMarker {
                text[span.range.clone()].bytes().take_while(u8::is_ascii_digit).count() as i32
            } else {
                0
            };
            Some(CharSpan {
                range: convert(&span.range)?,
                style: span.style,
                element: convert(&span.element)?,
                digits,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_numbers_per_list_even_when_the_margin_is_full() {
        let text = "9. a\n10. b\n99. c\n100. \n\nbreak\n\n999. d\n1000. e";
        let spans = char_spans(text, &markdown::highlight(text));
        let widths = list_widths(&spans);
        let shifts: Vec<_> = spans.iter()
            .filter(|s| s.digits > 0)
            .map(|s| number_shift(s.digits, widths[&s.element.start], 2))
            .collect();
        assert_eq!(shifts, [0, -1, -1, -2, -1, -2]);
    }

    #[test]
    fn char_spans_count_characters_not_bytes() {
        let text = "ä **ö** ü";
        let spans = [Span { range: 3..5, style: Style::Markup, element: 3..9 }];
        assert_eq!(text.get(3..9), Some("**ö**"));
        assert_eq!(
            char_spans(text, &spans),
            [CharSpan { range: 2..4, style: Style::Markup, element: 2..7, digits: 0 }]
        );
    }
}
