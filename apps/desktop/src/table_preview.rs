//! Inline Markdown tables. Only rows near the viewport have GTK widgets.
//! The buffer retains its Markdown, including escaped pipes and cell padding.
use std::ops::Range;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::pango;
use vibemata_core::markdown::{Table, TableAlignment, TableEdit, edit_table_axis};

#[derive(Debug, PartialEq)]
pub struct Row {
    // Character offsets after a cell change shift on every keystroke. Reuse
    // the same visible widgets by table and row while the grid is reparsed.
    key: (usize, usize),
    pub range: Range<i32>,
    // Includes the hidden alignment line for the header.
    cursor_end: i32,
    // End of the physical line, including its exact LF or CRLF terminator.
    selection_end: i32,
    table_start: i32,
    pub last: bool,
    pub header: bool,
    cells: Vec<Cell>,
}

#[derive(Debug, PartialEq)]
struct Cell {
    value: String,
    alignment: TableAlignment,
    bold: bool,
    source: Option<Range<i32>>,
}

pub struct Grid {
    pub rows: Vec<Rc<Row>>,
    pub separator: Range<i32>,
}

/// Convert byte ranges to GTK offsets in source order. Keep unsupported layouts
/// as Markdown rather than covering text that has no corresponding grid cell.
pub fn grid(text: &str, bytes: Range<usize>, start: i32, number: usize, table: Table) -> Option<Grid> {
    if table.truncated || table.header.is_empty() {
        return None;
    }
    let last = table.rows.len();
    let mut ranges = table.cells.into_iter();
    let mut lines = text[bytes.clone()].split_inclusive('\n');
    let mut offset = start;
    let mut byte = bytes.start;
    let mut rows = Vec::new();
    let mut separator = None;
    for (index, values) in std::iter::once(table.header).chain(table.rows).enumerate() {
        let line = lines.next()?;
        let source = line.trim_end_matches(['\r', '\n']);
        let end = offset + source.chars().count() as i32;
        if source.is_empty() || values.len() != table.alignment.len() {
            return None;
        }
        let mut cells = Vec::new();
        let mut cursor = byte;
        let mut chars = offset;
        for (value, &alignment) in values.into_iter().zip(&table.alignment) {
            let range = ranges.next()?;
            let mut bold = false;
            let source = if range.start >= byte && range.end <= byte + source.len() {
                let raw = text.get(range.clone())?;
                let trimmed = raw.trim();
                bold = trimmed.len() >= 4 && (trimmed.starts_with("**") && trimmed.ends_with("**")
                    || trimmed.starts_with("__") && trimmed.ends_with("__"));
                let left = range.start + raw.len() - raw.trim_start().len();
                let right = left + raw.trim().len();
                chars += text.get(cursor..left)?.chars().count() as i32;
                let from = chars;
                chars += text.get(left..right)?.chars().count() as i32;
                cursor = right;
                Some(from..chars)
            } else {
                // Markdown supplies implicit empty cells in a short row.
                None
            };
            cells.push(Cell { value, alignment, source, bold });
        }
        if !text.get(cursor..byte + source.len())?.trim().trim_matches('|').trim().is_empty() {
            return None;
        }
        let range = offset..end;
        offset += line.chars().count() as i32;
        byte += line.len();
        let cursor_end = if index == 0 {
            let rule = lines.next()?;
            let next = offset + rule.chars().count() as i32;
            separator = Some(offset..next);
            offset = next;
            byte += rule.len();
            next - (rule.len() - rule.trim_end_matches(['\r', '\n']).len()) as i32
        } else {
            end
        };
        rows.push(Rc::new(Row {
            key: (number, index),
            range,
            cursor_end,
            selection_end: offset,
            table_start: start,
            last: index == last,
            header: index == 0,
            cells,
        }));
    }
    Some(Grid { rows, separator: separator? })
}

// Reserve space for the handles once so changing focus never moves the table.
pub const TOP: i32 = HIT + HIT / 2 + 2;
pub const FOOTER: i32 = 12;
const HIT: i32 = 24;

fn grid_left(editor: &gtk::TextView) -> i32 {
    editor.left_margin().max(80)
}

fn grid_width(editor: &gtk::TextView) -> i32 {
    (editor.width() - grid_left(editor) - editor.right_margin().max(HIT / 2)).max(1)
}

fn edge(editor: &gtk::TextView, columns: usize, column: usize) -> i32 {
    let width = grid_width(editor);
    let count = columns as i32;
    let i = column as i32;
    grid_left(editor) + width / count * i + i.min(width % count)
}

fn row_bounds(editor: &gtk::TextView, start: i32, header: bool, last: bool) -> (i32, i32) {
    let iter = editor.buffer().iter_at_offset(start);
    let (top, height) = editor.line_yrange(&iter);
    let inset = if header { TOP } else { 0 };
    let bottom = if last { FOOTER } else { 0 };
    (top + inset, (height - inset - bottom).max(1))
}

pub const CSS: &str = "
button.md-add, button.md-add:hover, button.md-add:active {
    padding: 0; margin: 0; min-height: 0; min-width: 0;
    background: transparent; box-shadow: none; border: 0;
}
button.md-add > image {
    border-radius: 50%; padding: 2px;
    background-color: alpha(@view_fg_color, 0.09); color: alpha(@view_fg_color, 0.85);
    box-shadow: inset 0 0 0 1px alpha(@view_fg_color, 0.22);
}
button.md-add:hover > image, button.md-add:focus-visible > image {
    background-color: @accent_bg_color; color: @accent_fg_color;
}
button.md-add:active > image { background-color: @accent_color; }
label.md-axis { font-size: 0.8em; font-weight: 600; color: alpha(@view_fg_color, 0.72); }
box.md-axis-line { background-color: alpha(@view_fg_color, 0.22); }
box.md-insert-guide { background-color: @accent_bg_color; }
textview.md-grid-caret > text { caret-color: transparent; }
box.md-row > label.md-keyboard-cell { box-shadow: inset 0 0 0 2px @accent_bg_color; }
textview.md-grid-selection > text > selection { background: transparent; color: transparent; }
box.md-row.md-selected { background-color: alpha(@accent_bg_color, 0.12); }
box.md-row.md-selected > label:first-child { box-shadow: inset 2px 0 @accent_bg_color; }
box.md-row { border-bottom: 1px solid alpha(@window_fg_color, 0.13); }
box.md-row > label { padding: 0 8px; border-right: 1px solid alpha(@window_fg_color, 0.1); }
box.md-row > label:first-child { border-left: 1px solid alpha(@window_fg_color, 0.1); }
text.md-cell {
    background-color: @view_bg_color; color: @view_fg_color;
    padding: 0 8px; margin: 0; min-height: 0; min-width: 0;
    border-radius: 0; outline: none; box-shadow: inset 0 0 0 2px @accent_bg_color;
}
text.md-cell-bold { font-weight: bold; }
box.md-heading { border-top: 1px solid alpha(@window_fg_color, 0.16); font-weight: bold; }
";

#[derive(Clone)]
pub struct RowView {
    widget: gtk::Box,
    row: Option<Rc<Row>>,
}

impl RowView {
    pub fn new(editor: &gtk::TextView) -> Self {
        let widget = gtk::Box::builder().homogeneous(true).can_target(false).visible(false).build();
        editor.add_overlay(&widget, 0, 0);
        Self { widget, row: None }
    }

    pub fn hide(&mut self) {
        if self.row.take().is_none() {
            return;
        }
        self.widget.set_visible(false);
        while let Some(child) = self.widget.first_child() {
            self.widget.remove(&child);
        }
    }

    fn bind(&mut self, row: &Rc<Row>) {
        if self.row.as_ref().is_none_or(|shown| !Rc::ptr_eq(shown, row)) {
            self.widget.set_css_classes(if row.header { &["md-row", "md-heading"] } else { &["md-row"] });
            let mut child = self.widget.first_child();
            for cell in &row.cells {
                let label = match child.take() {
                    Some(widget) => {
                        child = widget.next_sibling();
                        widget.downcast::<gtk::Label>().expect("a table cell")
                    }
                    None => {
                        let label = gtk::Label::builder()
                            .single_line_mode(true)
                            .max_width_chars(1)
                            .ellipsize(pango::EllipsizeMode::End)
                            .build();
                        self.widget.append(&label);
                        label
                    }
                };
                label.set_text(&cell.value);
                if cell.bold {
                    label.add_css_class("heading");
                } else {
                    label.remove_css_class("heading");
                }
                label.set_xalign(match cell.alignment {
                    TableAlignment::Center => 0.5,
                    TableAlignment::Right => 1.0,
                    _ => 0.0,
                });
            }
            while let Some(extra) = child {
                child = extra.next_sibling();
                self.widget.remove(&extra);
            }
            self.row = Some(Rc::clone(row));
        }
    }

    pub fn show_selection(&self, selection: Option<&Range<i32>>) {
        let Some(row) = &self.row else { return };
        let selected = selection.is_some_and(|range| range.start < row.range.end && range.end > row.range.start);
        if selected {
            self.widget.add_css_class("md-selected");
        } else {
            self.widget.remove_css_class("md-selected");
        }
    }

    pub fn place(&mut self, editor: &gtk::TextView, row: &Rc<Row>) {
        self.bind(row);
        let (top, height) = row_bounds(editor, row.range.start, row.header, row.last);
        self.widget.set_size_request(grid_width(editor), height);
        editor.move_overlay(&self.widget, grid_left(editor), top);
        self.widget.set_visible(true);
    }

    pub fn current<'a>(&self, rows: &'a [Rc<Row>]) -> Option<&'a Rc<Row>> {
        let key = self.row.as_ref()?.key;
        let index = rows.binary_search_by_key(&key, |r| r.key).ok()?;
        rows.get(index)
    }

    /// Keep the grid visible during a reparse and refresh hit targets before
    /// the next layout frame. Cell widths and positions are unchanged.
    pub fn refresh(&mut self, rows: &[Rc<Row>]) {
        if let Some(row) = self.current(rows) {
            self.bind(row);
        } else {
            self.hide();
        }
    }

    /// The table owns the whole line, including both margins and the space
    /// reserved for controls. Only actual cells accept a text insertion point.
    #[allow(deprecated)]
    pub fn row_at_y(&self, parent: &gtk::Widget, y: f64) -> Option<Rc<Row>> {
        let row = self.row.as_ref()?;
        let (_, local) = parent.translate_coordinates(&self.widget, 0.0, y)?;
        let top = if row.header { -TOP } else { 0 };
        let bottom = self.widget.allocated_height() + if row.last { FOOTER } else { 0 };
        (self.widget.is_visible() && local >= f64::from(top) && local < f64::from(bottom))
            .then(|| Rc::clone(row))
    }

    pub fn keyboard_cell(&self, target: &Target) -> Option<gtk::Widget> {
        if self.row.as_ref()?.key != target.key {
            return None;
        }
        let mut label = self.widget.first_child()?;
        for _ in 0..target.column {
            label = label.next_sibling()?;
        }
        Some(label)
    }

    #[allow(deprecated)] // GTK 4.10 coordinates, like the checkbox overlays.
    pub fn hit(&self, parent: &gtk::Widget, x: f64, y: f64) -> Option<Target> {
        let row = self.row.as_ref()?;
        let (cx, cy) = parent.translate_coordinates(&self.widget, x, y)?;
        if !self.widget.is_visible() || !self.widget.contains(cx, cy) {
            return None;
        }
        let mut child = self.widget.first_child()?;
        for column in 0..row.cells.len() {
            let (px, py) = parent.translate_coordinates(&child, x, y)?;
            if child.contains(px, py) {
                let label = child.downcast::<gtk::Label>().ok()?;
                let (left, top) = label.layout_offsets();
                let (_, byte, trailing) = label.layout().xy_to_index(
                    (px as i32 - left) * pango::SCALE, (py as i32 - top) * pango::SCALE,
                );
                let pos = label.text().get(..byte as usize)?.chars().count() as i32 + trailing;
                return row.target(column, Some(pos));
            }
            child = child.next_sibling()?;
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Above,
    Below,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Destination {
    table_start: i32,
    key: (usize, usize),
    column: usize,
}

impl Destination {
    pub fn first_column(self) -> Self {
        Self { column: 0, ..self }
    }

    pub fn target(&self, rows: &[Rc<Row>]) -> Option<Target> {
        let index = rows.binary_search_by_key(&self.key, |r| r.key).ok()?;
        if rows[index].table_start != self.table_start {
            return None;
        }
        rows[index].target(self.column, None)
    }

    pub fn insertion(self, side: Side) -> (TableEdit, Self) {
        let mut next = self;
        let change = match side {
            Side::Above | Side::Below => {
                next.key.1 += usize::from(side == Side::Below);
                TableEdit::InsertRow(next.key.1)
            }
            Side::Left | Side::Right => {
                next.column += usize::from(side == Side::Right);
                TableEdit::InsertColumn(next.column)
            }
        };
        (change, next)
    }
}

/// All coordinates are in TextView buffer space, including the two gutters.
pub struct Boundaries {
    grid: Range<i32>,
    table: Range<i32>,
    row: Range<i32>,
    column: Range<i32>,
}

impl Boundaries {
    pub fn new(editor: &gtk::TextView, edit: &Edit, last: Option<&Row>) -> Self {
        let cell = &edit.target;
        let (top, height) = row_bounds(editor, cell.row, cell.header, cell.last);
        let (header, _) = row_bounds(editor, cell.table_start, true, false);
        let bottom = last.filter(|r| r.range.start <= editor.buffer().char_count()).map_or(top + height, |r| {
            let (y, h) = row_bounds(editor, r.range.start, r.header, true);
            y + h
        });
        let left = grid_left(editor);
        Self {
            grid: left..left + grid_width(editor),
            table: header..bottom,
            row: top..top + height,
            column: edge(editor, cell.columns, cell.column)..edge(editor, cell.columns, cell.column + 1),
        }
    }

    fn center(&self, side: Side) -> (i32, i32) {
        // Keep a full button width between the two axes at the first header.
        match side {
            Side::Above => (self.grid.start - HIT, self.row.start),
            Side::Below => (self.grid.start - HIT, self.row.end),
            Side::Left | Side::Right => {
                // In a narrow column spread the controls, keeping the hover
                // guide on the actual cell boundary.
                let width = (self.column.end - self.column.start).max(HIT + 48);
                let left = ((self.column.start + self.column.end - width) / 2)
                    .clamp(self.grid.start, (self.grid.end - width).max(self.grid.start));
                let x = if side == Side::Left { left } else { left + width };
                (x, self.table.start - HIT)
            }
        }
    }
}

pub struct Captions {
    row: gtk::Label,
    stem: gtk::Box,
    column: gtk::Box,
    title: gtk::Label,
}

impl Captions {
    pub fn new(editor: &gtk::TextView) -> Self {
        let row = gtk::Label::builder().label("Row").css_classes(["md-axis"]).xalign(1.0).build();
        let stem = gtk::Box::builder().css_classes(["md-axis-line"]).width_request(1).build();
        let column = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        let title = gtk::Label::builder().label("Column").css_classes(["md-axis"]).build();
        let rule = || gtk::Box::builder().css_classes(["md-axis-line"])
            .height_request(1).valign(gtk::Align::Center).hexpand(true).build();
        column.append(&rule());
        column.append(&title);
        column.append(&rule());
        let captions = Self { row, stem, column, title };
        for widget in captions.widgets() {
            widget.set_can_target(false);
            widget.set_visible(false);
            editor.add_overlay(widget, 0, 0);
        }
        captions
    }

    fn widgets(&self) -> [&gtk::Widget; 3] {
        [self.row.upcast_ref(), self.stem.upcast_ref(), self.column.upcast_ref()]
    }

    pub fn hide(&self) {
        for widget in self.widgets() {
            widget.set_visible(false);
        }
    }

    pub fn place(&self, editor: &gtk::TextView, bounds: &Boundaries) {
        let (x, y) = bounds.center(Side::Above);
        let height = bounds.row.end - y;
        self.row.set_size_request(36, height);
        editor.move_overlay(&self.row, x - HIT / 2 - 36, y);
        self.row.set_visible(true);
        self.stem.set_height_request((height - HIT).max(1));
        editor.move_overlay(&self.stem, x, y + HIT / 2);
        self.stem.set_visible(height > HIT);

        let (left, top) = bounds.center(Side::Left);
        let width = bounds.center(Side::Right).0 - left - HIT;
        let title = if width >= 70 { "Column" } else { "Col" };
        if self.title.label() != title {
            self.title.set_label(title);
        }
        self.column.set_size_request(width.max(1), HIT);
        editor.move_overlay(&self.column, left + HIT / 2, top - HIT / 2);
        self.column.set_visible(true);
    }
}

/// Each handle owns an explicit insertion boundary. Focus changes during a
/// pointer press cannot turn a middle insertion into an append.
#[derive(Clone)]
pub struct Plus {
    pub button: gtk::Button,
    guide: gtk::Box,
    side: Side,
    anchor: Rc<std::cell::Cell<Option<Destination>>>,
}

impl Plus {
    pub fn new(editor: &gtk::TextView, side: Side, insert: impl Fn(Destination, Side) + 'static) -> Self {
        let tooltip = match side {
            Side::Above => "Insert row above",
            Side::Below => "Insert row below",
            Side::Left => "Insert column to the left",
            Side::Right => "Insert column to the right",
        };
        let icon = gtk::Image::builder()
            .icon_name("list-add-symbolic")
            .pixel_size(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let button = gtk::Button::builder()
            .child(&icon)
            .css_classes(["md-add"])
            .tooltip_text(tooltip)
            .focus_on_click(false)
            .width_request(HIT)
            .height_request(HIT)
            .visible(false)
            .build();
        button.set_cursor_from_name(Some("pointer"));
        let guide = gtk::Box::builder().css_classes(["md-insert-guide"]).can_target(false).visible(false).build();
        editor.add_overlay(&guide, 0, 0);
        let motion = gtk::EventControllerMotion::new();
        let line = guide.clone();
        motion.connect_enter(move |_, _, _| line.set_visible(true));
        let line = guide.clone();
        motion.connect_leave(move |_| line.set_visible(false));
        button.add_controller(motion);
        let anchor = Rc::new(std::cell::Cell::new(None));
        let current = Rc::clone(&anchor);
        button.connect_clicked(move |_| {
            if let Some(cell) = current.get() {
                insert(cell, side);
            }
        });
        editor.add_overlay(&button, 0, 0);
        Self { button, guide, side, anchor }
    }

    pub fn hide(&self) {
        self.guide.set_visible(false);
        self.button.set_visible(false);
    }

    pub fn place(&self, editor: &gtk::TextView, edit: &Edit, bounds: &Boundaries) {
        let (x, y) = bounds.center(self.side);
        match self.side {
            Side::Above | Side::Below => {
                self.guide.set_size_request(bounds.grid.end - bounds.grid.start, 2);
                editor.move_overlay(&self.guide, bounds.grid.start, y - 1);
            }
            Side::Left | Side::Right => {
                // Limit the overlay to one viewport even in a long spreadsheet.
                let visible = editor.visible_rect();
                let top = bounds.table.start.max(visible.y());
                let bottom = bounds.table.end.min(visible.y() + visible.height());
                self.guide.set_size_request(2, (bottom - top).max(1));
                let edge = if self.side == Side::Left { bounds.column.start } else { bounds.column.end };
                editor.move_overlay(&self.guide, edge - 1, top);
            }
        }
        self.anchor.set(Some(edit.destination()));
        editor.move_overlay(&self.button, x - HIT / 2, y - HIT / 2);
        self.button.set_visible(true);
    }

    #[allow(deprecated)]
    pub fn hit(&self, parent: &gtk::Widget, x: f64, y: f64) -> bool {
        self.button.is_visible() && parent.translate_coordinates(&self.button, x, y)
            .is_some_and(|(x, y)| self.button.contains(x, y))
    }
}

/// GTK paints a selection across the full line, including the control gutters.
/// Only replace that highlight when the selection is wholly inside one grid.
pub fn grid_selection(rows: &[Rc<Row>], range: Range<i32>) -> Option<Range<i32>> {
    let first = rows.get(rows.partition_point(|row| row.range.end <= range.start))?;
    let past = rows.partition_point(|row| row.range.start < range.end);
    let last = rows[..past].last()?;
    // A line selection may include its terminating newline.
    (range.start < range.end && range.start >= first.table_start
        && first.table_start == last.table_start && first.range.start < range.end
        && range.end <= last.selection_end).then_some(range)
}

/// Hidden pipes still occupy buffer offsets. Expand partial table selections to
/// whole rendered rows before GTK can join unrelated cells or delete the rule.
pub fn delete_selection(buffer: &gtk::TextBuffer) -> bool {
    let Some((from, to)) = buffer.selection_bounds() else { return false };
    let document = crate::buffer_text(buffer);
    let Some((range, replacement)) = row_deletion(&document, from.offset()..to.offset()) else {
        return false;
    };
    let original = buffer.text(&buffer.iter_at_offset(range.start), &buffer.iter_at_offset(range.end), true);
    let cursor = range.start;
    replace_cell(buffer, range, &original, &replacement);
    // A common prefix or suffix can leave part of the old selection intact.
    buffer.place_cursor(&buffer.iter_at_offset(cursor));
    true
}

fn row_deletion(document: &str, selection: Range<i32>) -> Option<(Range<i32>, String)> {
    use vibemata_core::markdown::{Style, highlight_with_tables};

    // Reparse here because the layout cache can still describe the previous edit.
    let (spans, tables) = highlight_with_tables(document);
    let mut range = selection.clone();
    let mut replacement = String::new();
    let mut handled = false;
    let mut byte = 0;
    let mut offset = 0;
    let mut prefix_table = false;
    for (span, table) in spans.iter().filter(|s| s.style == Style::Table).zip(tables) {
        offset += document[byte..span.range.start].chars().count() as i32;
        byte = span.range.start;
        if offset >= selection.end {
            break;
        }
        let text = document[span.range.clone()].trim_end_matches(['\r', '\n']);
        let end = offset + text.chars().count() as i32;
        if end <= selection.start || (byte != 0 && !document[..byte].ends_with('\n')) {
            continue;
        }
        let Some(grid) = grid(document, span.range.clone(), offset, 0, table) else { continue };
        handled = true;
        // An explicitly selected whole table can be removed with its surroundings.
        if selection.start <= offset && selection.end >= end {
            continue;
        }
        let first = grid.rows.partition_point(|row| row.range.end <= selection.start);
        let past = grid.rows.partition_point(|row| row.range.start < selection.end);
        let mut first = first.min(past);
        if first == 0 && past == grid.rows.len() {
            // A partial selection touching every row keeps the header.
            first = 1;
        }
        let remaining = if first < past {
            let change = TableEdit::DeleteRows { first, last: past - 1 };
            let Some(result) = edit_table_axis(text, change) else {
                // Refuse an unsupported rewrite rather than deleting raw Markdown.
                return Some((selection.start..selection.start, String::new()));
            };
            result
        } else {
            text.to_owned()
        };
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        // Preserve a block boundary when a selection also covers prose or
        // another table. A selection ending at the next line already has one
        // newline in the unselected suffix if that line is blank.
        if selection.start < offset && selection.start > 0 && !prefix_table {
            let previous = document.chars().nth(selection.start as usize - 1);
            if previous != Some('\n') {
                replacement.push_str(newline);
            }
            replacement.push_str(newline);
        }
        replacement.push_str(&remaining);
        if selection.end > end {
            prefix_table = true;
            if let Some(next) = document.chars().nth(selection.end as usize) {
                replacement.push_str(newline);
                if !matches!(next, '\r' | '\n') {
                    replacement.push_str(newline);
                }
            } else if document.ends_with('\n') {
                replacement.push_str(newline);
            }
        }
        range.start = range.start.min(offset);
        range.end = range.end.max(end);
    }
    handled.then_some((range, replacement))
}

/// Re-read the table when the action runs. The last keystroke may have
/// invalidated all layout offsets while its deferred reparse is pending.
pub fn apply(buffer: &gtk::TextBuffer, (change, destination): (TableEdit, Destination)) -> Option<Destination> {
    let document = crate::buffer_text(buffer);
    let span = vibemata_core::markdown::highlight(&document).into_iter()
        .filter(|s| s.style == vibemata_core::markdown::Style::Table)
        .nth(destination.key.0)?;
    let start = document[..span.range.start].chars().count() as i32;
    if start != destination.table_start {
        return None;
    }
    let text = document[span.range].trim_end_matches(['\n', '\r']);
    let replacement = edit_table_axis(text, change)?;
    replace_cell(buffer, start..start + text.chars().count() as i32, text, &replacement);
    buffer.place_cursor(&buffer.iter_at_offset(start));
    Some(destination)
}

pub struct Target {
    key: (usize, usize),
    table_start: i32,
    last: bool,
    row: i32,
    column: usize,
    columns: usize,
    source: Range<i32>,
    caret: Option<i32>,
    alignment: f32,
    bold: bool,
    header: bool,
}

/// GTK can place the document caret on either side of a hidden delimiter.
/// Keep typing in the nearest editable cell, including at the first header pipe.
pub fn cursor_target(rows: &[Rc<Row>], offset: i32) -> Option<Target> {
    let row = rows.get(rows.partition_point(|row| row.cursor_end < offset))?;
    if offset < row.range.start {
        return None;
    }
    let position = if offset > row.range.end { row.range.start } else { offset };
    let (column, source) = row.cells.iter().enumerate()
        .filter_map(|(column, cell)| Some((column, cell.source.as_ref()?)))
        .min_by_key(|(_, source)| position.abs_diff(position.clamp(source.start, source.end)))?;
    let trim = if row.cells[column].bold { 2 } else { 0 };
    let caret = (position - source.start - trim).clamp(0, source.end - source.start - 2 * trim);
    row.target(column, Some(caret))
}

/// A previous edit may have invalidated offsets before the next layout frame.
pub fn fresh_cursor_target(buffer: &gtk::TextBuffer, offset: i32) -> Option<Target> {
    use vibemata_core::markdown::{Style, highlight_with_tables};

    let line = buffer.iter_at_offset(offset).line();
    if !crate::buffer_line(buffer, line)?.contains('|') {
        return None;
    }
    let document = crate::buffer_text(buffer);
    let at = document.char_indices().nth(offset as usize).map_or(document.len(), |(byte, _)| byte);
    let (spans, tables) = highlight_with_tables(&document);
    let (number, (span, table)) = spans.iter().filter(|s| s.style == Style::Table).zip(tables)
        .enumerate().find(|(_, (span, _))| span.range.start <= at && at <= span.range.end)?;
    let start = document[..span.range.start].chars().count() as i32;
    if !buffer.iter_at_offset(start).starts_line() {
        return None;
    }
    let grid = grid(&document, span.range.clone(), start, number, table)?;
    cursor_target(&grid.rows, offset)
}

impl Row {
    pub fn drag_offsets(&self, end: &Row) -> Option<(i32, i32)> {
        if self.table_start != end.table_start || self.key.0 != end.key.0 {
            return None;
        }
        Some(if self.key.1 <= end.key.1 {
            (end.range.end, self.range.start)
        } else {
            (end.range.start, self.range.end)
        })
    }

    fn target(&self, column: usize, caret: Option<i32>) -> Option<Target> {
        let cell = self.cells.get(column)?;
        Some(Target {
            key: self.key,
            table_start: self.table_start,
            last: self.last,
            row: self.range.start,
            column,
            columns: self.cells.len(),
            source: cell.source.clone()?,
            caret,
            alignment: match cell.alignment {
                TableAlignment::Center => 0.5,
                TableAlignment::Right => 1.0,
                _ => 0.0,
            },
            bold: cell.bold,
            header: self.header,
        })
    }
}

/// One native text widget sits exactly over the active cell. Its lifetime is
/// independent of the row pool, which is refreshed as the Markdown changes.
pub struct Edit {
    pub field: gtk::Text,
    pub buffer: gtk::TextBuffer,
    target: Target,
    original: String,
    current: std::cell::RefCell<String>,
    pub writing: std::cell::Cell<bool>,
}

impl Edit {
    pub fn new(editor: &gtk::TextView, target: Target) -> Rc<Self> {
        let buffer = editor.buffer();
        let original = buffer.text(
            &buffer.iter_at_offset(target.source.start),
            &buffer.iter_at_offset(target.source.end), true,
        ).to_string();
        let value = if target.bold {
            original.get(2..original.len().saturating_sub(2)).unwrap_or(&original)
        } else {
            original.as_str()
        };
        let field = gtk::Text::builder()
            .css_classes(["md-cell"])
            .width_chars(1)
            .max_width_chars(1)
            .truncate_multiline(true)
            .xalign(target.alignment)
            .text(value)
            .build();
        if target.bold || target.header {
            field.add_css_class("md-cell-bold");
        }
        let edit = Rc::new(Self {
            field, buffer, target, current: std::cell::RefCell::new(original.clone()),
            original, writing: std::cell::Cell::new(false),
        });
        editor.add_overlay(&edit.field, 0, 0);
        edit.place(editor);
        let weak = Rc::downgrade(&edit);
        edit.field.connect_changed(move |field| {
            let Some(edit) = weak.upgrade() else { return };
            let mut value = vibemata_core::markdown::escape_cell(&field.text());
            if edit.target.bold && !value.is_empty() {
                let marker = &edit.original[..2];
                value = format!("{marker}{value}{marker}");
            }
            edit.write(value);
        });
        edit
    }

    pub fn reveal(&self, editor: &gtk::TextView) {
        let mut iter = self.buffer.iter_at_offset(self.target.row);
        editor.scroll_to_iter(&mut iter, 0.05, false, 0.0, 0.0);
    }

    pub fn focus(&self) {
        self.field.grab_focus_without_selecting();
        match self.target.caret {
            Some(pos) => self.field.set_position(pos),
            None => self.field.select_region(0, -1),
        }
    }

    pub fn place(&self, editor: &gtk::TextView) {
        if self.target.row > self.buffer.char_count() {
            return;
        }
        let cell = &self.target;
        let (top, height) = row_bounds(editor, cell.row, cell.header, cell.last);
        let left = edge(editor, cell.columns, cell.column);
        let right = edge(editor, cell.columns, cell.column + 1);
        self.field.set_size_request((right - left).max(1), height);
        editor.move_overlay(&self.field, left, top);
    }

    fn write(&self, value: String) {
        let previous = self.current.borrow().clone();
        if previous == value {
            return;
        }
        let start = self.target.source.start;
        self.writing.set(true);
        replace_cell(&self.buffer, start..start + previous.chars().count() as i32, &previous, &value);
        self.current.replace(value);
        self.writing.set(false);
    }

    pub fn last_row(&self, rows: &[Rc<Row>]) -> Option<Rc<Row>> {
        let end = rows.partition_point(|r| r.key.0 <= self.target.key.0);
        rows[..end].last().filter(|r| r.table_start == self.target.table_start && r.last).cloned()
    }

    pub fn destination(&self) -> Destination {
        Destination { table_start: self.target.table_start, key: self.target.key, column: self.target.column }
    }

    pub fn delete_row(&self) -> Option<(TableEdit, Destination)> {
        let mut next = self.destination();
        let row = next.key.1;
        if self.target.last {
            next.key.1 = row.checked_sub(1)?;
        }
        Some((TableEdit::DeleteRows { first: row, last: row }, next))
    }

    pub fn delete_column(&self) -> Option<(TableEdit, Destination)> {
        let mut next = self.destination();
        let column = next.column;
        if column + 1 == self.target.columns {
            next.column = column.checked_sub(1)?;
        }
        Some((TableEdit::DeleteColumn(column), next))
    }

    pub fn revert(&self) {
        self.write(self.original.clone());
    }

    pub fn at_end(&self) -> bool {
        self.target.last && self.target.column + 1 == self.target.columns
    }

    pub fn vertical(&self, rows: &[Rc<Row>], up: bool) -> Option<Target> {
        let mut cell = self.destination();
        cell.key.1 = if up { cell.key.1.checked_sub(1)? } else { cell.key.1 + 1 };
        cell.target(rows)
    }

    pub fn next(&self, rows: &[Rc<Row>], backwards: bool) -> Option<Target> {
        let mut index = rows.binary_search_by_key(&self.target.row, |row| row.range.start).ok()?;
        let mut column = self.target.column;
        loop {
            let row = &rows[index];
            if column >= row.cells.len() {
                return None;
            }
            if backwards {
                if column == 0 {
                    if row.header { return None; }
                    index = index.checked_sub(1)?;
                    column = rows[index].cells.len();
                }
                column -= 1;
            } else {
                column += 1;
                if column == row.cells.len() {
                    index += 1;
                    if rows.get(index)?.header { return None; }
                    column = 0;
                }
            }
            if let Some(target) = rows[index].target(column, None) {
                return Some(target);
            }
        }
    }
}

fn replace_cell(buffer: &gtk::TextBuffer, source: Range<i32>, original: &str, value: &str) {
    if original == value || source.end > buffer.char_count() {
        return;
    }
    let from = buffer.iter_at_offset(source.start);
    let to = buffer.iter_at_offset(source.end);
    if buffer.text(&from, &to, true).as_str() != original {
        return;
    }
    // Change only the edited portion, preserving marks and normal typing undo.
    let prefix = original.chars().zip(value.chars()).take_while(|(a, b)| a == b).count();
    let before = original.chars().skip(prefix).collect::<String>();
    let after = value.chars().skip(prefix).collect::<String>();
    let suffix = before.chars().rev().zip(after.chars().rev()).take_while(|(a, b)| a == b).count();
    let inserted = after.chars().take(after.chars().count() - suffix).collect::<String>();
    let mut from = buffer.iter_at_offset(source.start + prefix as i32);
    let mut to = buffer.iter_at_offset(source.end - suffix as i32);
    buffer.begin_user_action();
    if from != to {
        buffer.delete(&mut from, &mut to);
    }
    if !inserted.is_empty() {
        buffer.insert(&mut from, &inserted);
    }
    buffer.end_user_action();
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibemata_core::markdown::{Style, highlight_with_tables};

    #[test]
    fn header_caret_stays_inside_cells_and_skips_hidden_markup() {
        let text = "| **Чай** | Price |\n| --- | ---: |\n| ABC | 12 |\n";
        let (_, tables) = highlight_with_tables(text);
        let grid = grid(text, 0..text.len(), 10, 0, tables.into_iter().next().unwrap()).unwrap();
        let header = &grid.rows[0];
        let at = |offset| {
            let target = cursor_target(&grid.rows, offset).unwrap();
            (target.key.1, target.column, target.caret)
        };
        assert!(cursor_target(&grid.rows, 9).is_none());
        assert_eq!(at(10), (0, 0, Some(0)));
        assert_eq!(at(11), (0, 0, Some(0)));
        assert_eq!(at(15), (0, 0, Some(1)));
        assert_eq!(at(header.range.end), (0, 1, Some(5)));
        assert_eq!(at(grid.separator.start), (0, 0, Some(0)));
        assert_eq!(at(grid.rows[1].range.start), (1, 0, Some(0)));
        assert!(cursor_target(&grid.rows, grid.rows[1].range.end + 1).is_none());
    }

    #[test]
    fn only_a_selection_inside_one_grid_replaces_native_highlighting() {
        let text = "| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |\n";
        let (_, tables) = highlight_with_tables(text);
        let rows = grid(text, 0..text.len(), 10, 0, tables.into_iter().next().unwrap()).unwrap().rows;
        let end = rows[2].range.end;
        for range in [10..end, 10..end + 1, rows[1].range.start..end, 11..rows[1].range.end] {
            assert_eq!(grid_selection(&rows, range.clone()), Some(range));
        }
        for range in [0..end, 10..end + 2, 0..10, 10..10, end..end + 3] {
            assert_eq!(grid_selection(&rows, range), None);
        }
    }

    #[test]
    fn selection_includes_only_the_actual_line_ending() {
        for ending in ["", "\n", "\r\n"] {
            for body in ["", "\r\n| 1 | 2 |"] {
                let text = format!("| A | B |\r\n| --- | --- |{body}{ending}");
                let (_, tables) = highlight_with_tables(&text);
                let rows = grid(&text, 0..text.len(), 0, 0, tables.into_iter().next().unwrap()).unwrap().rows;
                let end = text.chars().count() as i32;
                assert_eq!(grid_selection(&rows, 0..end), Some(0..end));
                assert_eq!(grid_selection(&rows, 0..end + 1), None);
            }
        }
    }

    #[test]
    fn margin_drag_includes_whole_rows_in_either_direction() {
        let text = "| Stock | Price |\n| --- | --- |\n| A | 1 |\n| B | 2 |\n| C | 3 |\n";
        let (_, tables) = highlight_with_tables(text);
        let rows = grid(text, 0..text.len(), 0, 0, tables.into_iter().next().unwrap()).unwrap().rows;
        let start = rows[1].range.start;
        let end = rows[2].range.end;
        assert_eq!(rows[1].drag_offsets(&rows[2]), Some((end, start)));
        assert_eq!(rows[2].drag_offsets(&rows[1]), Some((start, end)));
        assert_eq!(rows[1].drag_offsets(&rows[1]), Some((rows[1].range.end, start)));
        let (_, remaining) = row_deletion(text, start..end).unwrap();
        assert_eq!(remaining, "| Stock | Price |\n| --- | --- |\n| C | 3 |");
    }

    #[test]
    fn delete_selection_rounds_to_rows_without_exposing_the_rule() {
        let heading = "📈\n\n";
        let table = "| Stock | Price |\n| :--- | ---: |\n| A | 1 |\n| Б | 2 |\n| C | 3 |\n| D | 4 |";
        let document = format!("{heading}{table}\n\n{table}\n");
        let at = |s: &str| document[..document.find(s).unwrap()].chars().count() as i32;
        let start = at("| Stock");
        let end = start + table.chars().count() as i32;
        let (range, changed) = row_deletion(&document, at("Б")..at("| D")).unwrap();
        assert_eq!(range, start..end);
        assert_eq!(changed, "| Stock | Price |\n| :--- | ---: |\n| A | 1 |\n| D | 4 |");
        let (_, changed) = row_deletion(&document, start + 1..at("Б") + 1).unwrap();
        assert_eq!(changed, "| C | 3 |\n| :--- | ---: |\n| D | 4 |");
        let (_, changed) = row_deletion(&document, at("| C")..end + 1).unwrap();
        assert_eq!(changed, "| Stock | Price |\n| :--- | ---: |\n| A | 1 |\n| Б | 2 |\n");
        assert_eq!(row_deletion(&document, start..end), Some((start..end, String::new())));
        assert!(row_deletion(&document, 0..start).is_none());
    }

    #[test]
    fn header_corner_has_separate_row_and_column_targets() {
        let bounds = Boundaries { grid: 80..680, table: 60..400, row: 60..94, column: 80..230 };
        let (x, y) = bounds.center(Side::Above);
        let (left, top) = bounds.center(Side::Left);
        assert!(left - x >= HIT && y - top >= HIT);
        assert_eq!(bounds.center(Side::Below), (x, 94));
        assert_eq!(bounds.center(Side::Right), (230, top));
    }

    #[test]
    fn narrow_column_controls_fit_inside_the_grid() {
        for column in [80..95, 305..320, 665..680] {
            let bounds = Boundaries { grid: 80..680, table: 60..400, row: 94..128, column };
            let left = bounds.center(Side::Left).0;
            let right = bounds.center(Side::Right).0;
            assert!(left >= 80 && right <= 680);
            assert!(right - left >= HIT + 48);
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn edit_undo_and_stale_cell_guard() {
        gtk::init().unwrap();
        let buffer = gtk::TextBuffer::new(None);
        buffer.set_enable_undo(true);
        buffer.set_text("| Чай | 2 |");
        replace_cell(&buffer, 2..5, "Чай", r"A\|B");
        assert_eq!(crate::buffer_text(&buffer), r"| A\|B | 2 |");
        replace_cell(&buffer, 2..5, "Чай", "stale");
        assert_eq!(crate::buffer_text(&buffer), r"| A\|B | 2 |");
        buffer.undo();
        assert_eq!(crate::buffer_text(&buffer), "| Чай | 2 |");

        let text = "| Stock | Change |\n| --- | ---: |\n| Чай | **+1.25** |\n";
        let (_, tables) = highlight_with_tables(text);
        let grid = grid(text, 0..text.len(), 0, 0, tables.into_iter().next().unwrap()).unwrap();
        buffer.set_text(text);
        let editor = gtk::TextView::builder().buffer(&buffer).build();
        // A document caret on the leading pipe must edit the header, even
        // while cached row offsets are unavailable after another edit.
        buffer.place_cursor(&buffer.start_iter());
        let target = fresh_cursor_target(&buffer, buffer.cursor_position()).unwrap();
        let header = Edit::new(&editor, target);
        let mut position = header.target.caret.unwrap();
        header.field.insert_text("Н|", &mut position);
        let updated = crate::buffer_text(&buffer);
        assert_eq!(updated, text.replace("Stock", r"Н\|Stock"));
        let (_, parsed) = highlight_with_tables(&updated);
        assert_eq!(parsed[0].header, ["Н|Stock", "Change"]);
        assert_eq!(parsed[0].rows[0], ["Чай", "+1.25"]);
        editor.remove(&header.field);
        buffer.undo();
        assert_eq!(crate::buffer_text(&buffer), text);

        let target = grid.rows[1].target(1, Some(1)).unwrap();
        let edit = Edit::new(&editor, target);
        assert_eq!(edit.field.text().as_str(), "+1.25");
        assert_eq!(edit.next(&grid.rows, true).unwrap().column, 0);
        assert!(edit.next(&grid.rows, false).is_none());
        edit.field.set_text("+2.50");
        assert_eq!(crate::buffer_text(&buffer), text.replace("+1.25", "+2.50"));
        edit.revert();
        assert_eq!(crate::buffer_text(&buffer), text);
        editor.remove(&edit.field);

        let added = apply(&buffer, edit.destination().insertion(Side::Below)).unwrap();
        assert_eq!(added.key, (0, 2));
        assert_eq!(crate::buffer_text(&buffer), format!("{text}|  |  |\n"));
        buffer.undo();
        assert_eq!(crate::buffer_text(&buffer), text);
        let added = apply(&buffer, edit.destination().insertion(Side::Right)).unwrap();
        assert_eq!(added.column, 2);
        assert!(crate::buffer_text(&buffer).starts_with("| Stock | Change |  |"));
        buffer.undo();
        assert_eq!(crate::buffer_text(&buffer), text);

        let next = apply(&buffer, edit.delete_row().unwrap()).unwrap();
        assert_eq!(next.key, (0, 0));
        assert_eq!(crate::buffer_text(&buffer), "| Stock | Change |\n| --- | ---: |\n");
        buffer.undo();
        assert_eq!(crate::buffer_text(&buffer), text);
        let next = apply(&buffer, edit.delete_column().unwrap()).unwrap();
        assert_eq!(next.column, 0);
        assert_eq!(crate::buffer_text(&buffer), "| Stock |\n| --- |\n| Чай |\n");
        buffer.undo();
        assert_eq!(crate::buffer_text(&buffer), text);

        // A click can happen before the layout pass following a cell edit.
        let two = format!("{text}\n| Product | Price |\n| --- | ---: |\n| A | 1 |\n| B | 2 |\n| C | 3 |\n");
        buffer.set_text(&two);
        let mut price = buffer.iter_at_offset(two.find("2 |\n| C").map(|i| two[..i].chars().count() as i32).unwrap());
        buffer.insert(&mut price, "4");
        let before = crate::buffer_text(&buffer);
        let anchor = Destination {
            table_start: text.chars().count() as i32 + 1,
            key: (1, 2),
            column: 1,
        };
        for (side, expected, row) in [
            (Side::Above, "| A | 1 |\n|  |  |\n| B | 42 |", 2),
            (Side::Below, "| B | 42 |\n|  |  |\n| C | 3 |", 3),
        ] {
            let added = apply(&buffer, anchor.insertion(side)).unwrap();
            assert_eq!(added, Destination { key: (1, row), ..anchor });
            let after = crate::buffer_text(&buffer);
            assert!(after.starts_with(text));
            assert!(after.contains(expected));
            buffer.undo();
            assert_eq!(crate::buffer_text(&buffer), before);
        }
    }

    #[test]
    fn four_handles_address_the_boundaries_of_the_active_cell() {
        let anchor = Destination { table_start: 32, key: (1, 4), column: 2 };
        for (side, row, column) in [
            (Side::Above, 4, 2),
            (Side::Below, 5, 2),
            (Side::Left, 4, 2),
            (Side::Right, 4, 3),
        ] {
            let (_, target) = anchor.insertion(side);
            assert_eq!(target, Destination { key: (1, row), column, ..anchor });
        }
    }

    #[test]
    fn inline_tables_track_unicode_crlf_and_markdown_cell_boundaries() {
        let text = "📈 Stock\r\n\r\n| Stock | Change |\r\n| --- | ---: |\r\n| Чай | **+1.25** |\r\n\r\nA | B\n---|---\n1 | 2\n";
        let (spans, tables) = highlight_with_tables(text);
        let grids: Vec<_> = spans.iter().filter(|s| s.style == Style::Table).zip(tables)
            .map(|(span, table)| {
                let offset = text[..span.range.start].chars().count() as i32;
                grid(text, span.range.clone(), offset, 0, table).unwrap()
            }).collect();
        assert_eq!(grids.len(), 2);
        let chars: Vec<_> = text.chars().collect();
        let extract = |range: Range<i32>| chars[range.start as usize..range.end as usize].iter().collect::<String>();
        let change = &grids[0].rows[1].cells[1];
        assert_eq!(extract(change.source.clone().unwrap()), "**+1.25**");
        assert_eq!(change.value, "+1.25");
        assert!(change.bold);
        assert_eq!(extract(grids[1].rows[1].cells[0].source.clone().unwrap()), "1");
    }
}
