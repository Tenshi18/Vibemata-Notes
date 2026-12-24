//! Rendered cells and exact Markdown source ranges for inline editing. Never resolve links or evaluate formulas.
use std::ops::Range;
use pulldown_cmark::{Event, Tag, TagEnd};
pub use pulldown_cmark::Alignment as TableAlignment;

#[derive(Debug, Default, PartialEq)]
pub struct Table {
    /// Source byte ranges in row-major order, including the header.
    pub cells: Vec<Range<usize>>,
    pub alignment: Vec<TableAlignment>,
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub truncated: bool,
}

// Bound expansion of ragged tables and the number of columns a client must create.
const MAX_COLUMNS: usize = 128;
const MAX_CELLS: usize = 100_000;

#[derive(Default)]
pub(super) struct Collector {
    tables: Vec<Table>,
    current: Option<Table>,
    cells: usize,
    column: usize,
    in_cell: bool,
}

impl Collector {
    pub(super) fn push(&mut self, event: &Event<'_>, range: Range<usize>) {
        if let Event::Start(Tag::Table(columns)) = event {
            let count = columns.len().min(MAX_COLUMNS);
            self.current = Some(Table {
                alignment: columns[..count].to_vec(),
                truncated: count < columns.len(),
                ..Table::default()
            });
            return;
        }
        let Some(table) = self.current.as_mut() else { return };
        match event {
            Event::End(TagEnd::Table) => {
                self.tables.push(self.current.take().expect("inside a table"));
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                self.column = 0;
                if self.cells + table.alignment.len() > MAX_CELLS {
                    table.truncated = true;
                    self.column = MAX_COLUMNS;
                } else {
                    self.cells += table.alignment.len();
                    if matches!(event, Event::Start(Tag::TableRow)) {
                        table.rows.push(Vec::new());
                    }
                }
            }
            Event::Start(Tag::TableCell) => {
                self.in_cell = self.column < table.alignment.len();
                if self.in_cell {
                    table.cells.push(range);
                    table.rows.last_mut().unwrap_or(&mut table.header).push(String::new());
                    self.column += 1;
                }
            }
            Event::End(TagEnd::TableCell) => self.in_cell = false,
            _ if self.in_cell => {
                let row = table.rows.last_mut().unwrap_or(&mut table.header);
                let cell = row.last_mut().expect("inside a cell");
                match event {
                    Event::Text(s) | Event::Code(s) | Event::InlineMath(s) | Event::DisplayMath(s)
                    | Event::InlineHtml(s) | Event::FootnoteReference(s) => cell.push_str(s),
                    Event::SoftBreak | Event::HardBreak => cell.push(' '),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(self) -> Vec<Table> {
        self.tables
    }
}

/// Keep a one-line cell edit inside its original column, preserving escaped pipes.
pub fn escape_cell(value: &str) -> String {
    let mut result = String::new();
    for ch in value.chars() {
        if ch == '|' && !result.ends_with('\\') {
            result.push('\\');
        }
        result.push(if matches!(ch, '\r' | '\n') { ' ' } else { ch });
    }
    if result.ends_with('\\') {
        result.push(' ');
    }
    result
}

/// Zero-based positions. Row zero is the header.
#[derive(Clone, Copy, Debug)]
pub enum TableEdit {
    InsertRow(usize),
    InsertColumn(usize),
    DeleteRows { first: usize, last: usize },
    DeleteColumn(usize),
}

// Preserve the raw cell contents, including markup and padding. As in the
// Markdown parser, implicit trailing cells on short rows are empty.
fn source_cells(line: &str, width: usize) -> Option<Vec<&str>> {
    let mut cells = Vec::new();
    let mut start = 0;
    for (pipe, _) in line.match_indices('|') {
        if line[..pipe].ends_with('\\') {
            continue;
        }
        if start != 0 || !line[..pipe].trim().is_empty() {
            cells.push(&line[start..pipe]);
        }
        start = pipe + 1;
    }
    if !line[start..].trim().is_empty() {
        cells.push(&line[start..]);
    }
    if cells.len() > width {
        return None;
    }
    cells.resize(width, "  ");
    Some(cells)
}

/// Edit a single parsed pipe table without reformatting its existing cells.
/// The caller supplies the table slice excluding its final newline.
pub fn edit_table_axis(source: &str, edit: TableEdit) -> Option<String> {
    let (_, tables) = super::highlight_with_tables(source);
    let [table] = tables.as_slice() else { return None };
    let width = table.header.len();
    let mut lines: Vec<_> = source.lines().map(str::to_owned).collect();
    if table.truncated || lines.len() != table.rows.len() + 2 || width == 0 {
        return None;
    }
    let newline = if source.contains("\r\n") { "\r\n" } else { "\n" };
    match edit {
        TableEdit::DeleteRows { first, last } if first <= last && last <= table.rows.len() => {
            if first == 0 {
                // Promote the first surviving row and keep alignment in second place.
                if last == table.rows.len() {
                    return None;
                }
                let cells = source_cells(&lines[last + 2], width)?;
                let header = format!("|{}|", cells.join("|"));
                lines[0] = header;
                lines.drain(2..=last + 2);
            } else {
                lines.drain(first + 1..=last + 1);
            }
        }
        TableEdit::DeleteColumn(index) if width > 1 && index < width => {
            for line in &mut lines {
                let mut cells = source_cells(line, width)?;
                cells.remove(index);
                // Outer pipes keep a single remaining column or empty row valid.
                *line = format!("|{}|", cells.join("|"));
            }
        }
        TableEdit::InsertRow(0) => {
            // Keep the alignment line second and preserve the old header as data.
            let header = std::mem::replace(&mut lines[0], format!("|{}", "  |".repeat(width)));
            lines.insert(2, header);
        }
        TableEdit::InsertRow(index) if index <= table.rows.len() + 1 => {
            // The alignment separator occupies line 1.
            lines.insert(index + 1, format!("|{}", "  |".repeat(width)));
        }
        TableEdit::InsertColumn(index) if index <= width && width < MAX_COLUMNS => {
            for (line_number, line) in lines.iter_mut().enumerate() {
                let cell = if line_number == 1 { " --- " } else { "  " };
                let leading = line.trim_start().starts_with('|');
                let trailing = line.trim_end().ends_with('|') && !line.trim_end().ends_with("\\|");
                let pipes: Vec<_> = line.match_indices('|')
                    .filter(|(at, _)| !line[..*at].ends_with('\\'))
                    .map(|(at, _)| at)
                    .skip(usize::from(leading))
                    .collect();
                let present = pipes.len() + usize::from(!trailing);
                if present > width {
                    return None;
                }
                if index == 0 {
                    if leading {
                        let start = line.find('|')? + 1;
                        line.insert_str(start, &format!("{cell}|"));
                    } else {
                        line.insert_str(0, &format!("|{cell}|"));
                    }
                } else if let Some(&pipe) = pipes.get(index - 1) {
                    line.insert_str(pipe, &format!("|{cell}"));
                } else {
                    // Materialize implicit trailing cells on short rows.
                    if !trailing {
                        line.push_str(" |");
                    }
                    for _ in present..index {
                        line.push_str("  |");
                    }
                    line.push_str(cell);
                    line.push('|');
                }
            }
        }
        _ => return None,
    }
    let result = lines.join(newline);
    // Confirm that rewritten delimiters still describe the intended grid.
    if matches!(edit, TableEdit::DeleteRows { first: 0, .. } | TableEdit::DeleteColumn(_)) {
        let (_, updated) = super::highlight_with_tables(&result);
        let [after] = updated.as_slice() else { return None };
        let expected = width - usize::from(matches!(edit, TableEdit::DeleteColumn(_)));
        if after.truncated || after.header.len() != expected || after.rows.len() + 2 != lines.len() {
            return None;
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::{highlight, highlight_with_tables};

    #[test]
    fn tables_keep_alignment_and_cell_text_without_interpreting_formulas() {
        let text = "| **Item** | Qty | Cost |\n| :--- | :---: | ---: |\n| Чай \\| tea | 2 | =B2*3 |\n| [Link](https://example.org) | | 4 |\n";
        let (spans, tables) = highlight_with_tables(text);
        assert_eq!(spans, highlight(text));
        let table = &tables[0];
        assert_eq!(table.header, ["Item", "Qty", "Cost"]);
        assert_eq!(table.alignment, [TableAlignment::Left, TableAlignment::Center, TableAlignment::Right]);
        assert_eq!(table.rows[0], ["Чай | tea", "2", "=B2*3"]);
        assert_eq!(table.rows[1], ["Link", "", "4"]);
        assert_eq!(text[table.cells[0].clone()].trim(), "**Item**");
        assert_eq!(text[table.cells[3].clone()].trim(), "Чай \\| tea");
        assert!(!table.truncated);
    }

    #[test]
    fn editing_a_cell_keeps_pipes_inside_the_column() {
        assert_eq!(escape_cell(r"one|two\|three"), r"one\|two\|three");
        assert_eq!(escape_cell("A\nB"), "A B");
    }

    #[test]
    fn insert_after_a_cell_preserves_alignment_escapes_and_line_endings() {
        let source = "| A | B |\r\n| :--- | ---: |\r\n| x \\| y | **2** |";
        let result = edit_table_axis(source, TableEdit::InsertColumn(1)).unwrap();
        assert_eq!(result, "| A |  | B |\r\n| :--- | --- | ---: |\r\n| x \\| y |  | **2** |");
        let result = edit_table_axis(&result, TableEdit::InsertRow(1)).unwrap();
        let (_, tables) = highlight_with_tables(&result);
        assert_eq!(tables[0].rows[0], ["", "", ""]);
        assert_eq!(tables[0].rows[1], ["x | y", "", "2"]);
        assert_eq!(tables[0].alignment[2], TableAlignment::Right);
    }

    #[test]
    fn append_to_a_header_only_table_and_short_rows_without_outer_pipes() {
        let source = "A | B\n---|---";
        let result = edit_table_axis(source, TableEdit::InsertRow(1)).unwrap();
        assert_eq!(result, "A | B\n---|---\n|  |  |");
        let result = edit_table_axis(&format!("{source}\nx"), TableEdit::InsertColumn(2)).unwrap();
        let (_, tables) = highlight_with_tables(&result);
        assert_eq!(tables[0].header, ["A", "B", ""]);
        assert_eq!(tables[0].rows[0], ["x", "", ""]);
    }

    #[test]
    fn middle_row_insertions_preserve_both_neighbors() {
        let source = "| Name | Cost |\n| :--- | ---: |\n| A | 1 |\n| B | **2** |\n| C | 3 |";
        let result = edit_table_axis(source, TableEdit::InsertRow(2)).unwrap();
        assert_eq!(result, source.replace("| B |", "|  |  |\n| B |"));
        let (_, tables) = highlight_with_tables(&result);
        assert_eq!(tables[0].rows[1], ["", ""]);
        assert_eq!(tables[0].rows[2], ["B", "2"]);
        let header = edit_table_axis(source, TableEdit::InsertRow(0)).unwrap();
        assert!(header.starts_with("|  |  |\n| :--- | ---: |\n| Name | Cost |\n"));
        let left = edit_table_axis(source, TableEdit::InsertColumn(0)).unwrap();
        assert!(left.starts_with("|  | Name | Cost |\n| --- | :--- | ---: |"));
    }

    #[test]
    fn deleting_inserted_axes_restores_the_original_table() {
        let source = "| A | B |\r\n| :--- | ---: |\r\n| x \\| y | **2** |";
        for index in 0..=2 {
            let rows = edit_table_axis(source, TableEdit::InsertRow(index)).unwrap();
            assert_eq!(edit_table_axis(&rows, TableEdit::DeleteRows { first: index, last: index }).unwrap(), source);
            let columns = edit_table_axis(source, TableEdit::InsertColumn(index)).unwrap();
            assert_eq!(edit_table_axis(&columns, TableEdit::DeleteColumn(index)).unwrap(), source);
        }
        let one = edit_table_axis(source, TableEdit::DeleteColumn(1)).unwrap();
        assert_eq!(one, "| A |\r\n| :--- |\r\n| x \\| y |");
        assert!(edit_table_axis(&one, TableEdit::DeleteColumn(0)).is_none());
        let header = edit_table_axis(source, TableEdit::DeleteRows { first: 1, last: 1 }).unwrap();
        assert!(edit_table_axis(&header, TableEdit::DeleteRows { first: 0, last: 0 }).is_none());
    }

    #[test]
    fn deleting_multiple_rows_keeps_the_alignment_and_neighbors() {
        let source = "| Name | Cost |\n| :--- | ---: |\n| A | 1 |\n| B | 2 |\n| C | 3 |\n| D | 4 |";
        let delete = |first, last| edit_table_axis(source, TableEdit::DeleteRows { first, last });
        assert_eq!(delete(2, 3).unwrap(), "| Name | Cost |\n| :--- | ---: |\n| A | 1 |\n| D | 4 |");
        assert_eq!(delete(0, 2).unwrap(), "| C | 3 |\n| :--- | ---: |\n| D | 4 |");
        assert_eq!(delete(1, 4).unwrap(), "| Name | Cost |\n| :--- | ---: |");
        assert!(delete(0, 4).is_none());
    }

    #[test]
    fn wide_tables_limit_only_the_grid() {
        let header = "Name|".repeat(MAX_COLUMNS + 1);
        let separator = "---|".repeat(MAX_COLUMNS + 1);
        let text = format!("|{header}\n|{separator}\n|{header}\n");
        let (spans, tables) = highlight_with_tables(&text);
        assert_eq!(spans, highlight(&text));
        assert!(tables[0].truncated);
        assert_eq!(tables[0].header.len(), MAX_COLUMNS);
        assert_eq!(tables[0].rows[0].len(), MAX_COLUMNS);
    }

    #[test]
    fn separate_tables_ignore_fenced_examples() {
        let sample = "A | B\n---|---\n1 | 2\n";
        let (_, tables) = highlight_with_tables(&format!("{sample}\n```\n{sample}```\n\n{sample}"));
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].rows, tables[1].rows);
        assert_eq!(tables[0].header, tables[1].header);
    }
}
