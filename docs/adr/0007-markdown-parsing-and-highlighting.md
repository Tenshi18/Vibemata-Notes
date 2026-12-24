# ADR-0007: Markdown parsing in the core; live preview and source modes in the editor

- Status: Accepted
- Date: 2026-12-11

## Context

The source editor needs Markdown syntax highlighting, and the preview, tags, links and search will need a full parse. Requirements §1 put parsing in the shared core, so that both clients read notes the same way. Requirements §2 list the syntax to support: headings, tables, task lists, code blocks, footnotes, math, wiki-links and front matter.

## Decision

- **Parser:** `pulldown-cmark` in `vibemata-core`. It is pure Rust, CommonMark-compliant, fast, and reports the source byte range of every element. Its extensions match the vault format:
  - tables, task lists and strikethrough;
  - footnotes and `$`/`$$` math;
  - wiki-links and embeds (`[[…]]`, `![[…]]`);
  - YAML front matter.

  One function (`markdown::parser_options`) defines these, and every parse uses it.
  The core also pairs `==` delimiters in plain text events according to the vault format (§2). Both highlighting and metadata extraction use the same matcher. Index snapshot version 2 refreshes cached heading text and link labels.
- **Highlighting API:** `markdown::highlight(text) -> Vec<Span>`.
  - Each span is a byte range plus a `Style` (heading, strong, link, code, tag, …).
  - Syntax punctuation is a separate `Markup` style, so the editor can dim or hide it. That covers `#`, `**`, `[`, `](url)`, backticks, `$` and `>`.
  - `Markup` never includes a line break that the rendered text needs. For example, the line break after a heading is not part of it.
  - List bullets and numbers have their own `ListMarker` style, because they stay visible.
  - Inline `#tags` are found by the core using the vault-format rules. They are not found in code, front matter or HTML.
  - Ranges are UTF-8 byte offsets. Each client converts them to its own text offsets: characters in GTK, UTF-16 on Android.
- **Desktop editor:** stays a plain `GtkTextView`. Each `Style` maps to a `GtkTextTag`.
  - Colours follow the light/dark style.
  - Body text uses the theme's proportional font at 12 pt. Code, tables, math and front matter use a monospace font.
  - Live preview displays pipe tables inline in document order, including during OCR review. The core collects plain text, column alignment and cell byte ranges during highlighting. GTK overlays render visible rows. An inline GTK text field occupies the active cell. When the document caret lands on a rendered row, typing routes the first keystroke into the nearest cell. The hidden alignment line maps to the first header cell. Keyboard focus outlines the destination cell and hides the compressed Markdown caret. A click in either table margin ends editing. Dragging there selects whole rows. For selections within one table, only the rows draw the highlight. Selections spanning prose retain the native text highlight. Cell edits update the underlying buffer immediately, preserving the cell padding and bold delimiters. Tab navigation follows document order within the table. Two labeled pairs of insertion controls follow the active cell. Row controls sit to the left and column controls sit above the header. Hovering highlights the exact insertion boundary, even when the controls spread apart to fit a narrow column. Each control retains its exact insertion position across focus changes. Selecting text keeps the grid rendered in Live Preview. Delete and Backspace expand partial table selections to whole rows and preserve the alignment line. A complete table selection removes the table. Source mode and the inline text field retain ordinary text deletion. The active cell menu can delete a row or column while retaining at least one header row and one column. Deleting the header promotes the first data row. The core edits the pipe table, including its alignment line, in one undoable buffer operation. Formulas, HTML and links in cells are inert. Tables exceeding the preview budget (128 columns per table and 100,000 cells across the document) stay in source form.
  - Both modes use 32 px side margins in the main editor. List and quote indents are relative to the left margin. Line and heading spacing are display properties and leave the Markdown unchanged.
  - Highlights use an amber background. Inline code has a tinted background and monospace text. Code blocks have inset text and a shaded paragraph background. The core identifies the fence label and basic keyword, string and comment spans in Rust, Python, JavaScript, TypeScript and JSON blocks. This lightweight scanner does not validate code. Other languages retain plain monospace styling.
- **Two editing modes in the same `GtkTextView`.** Ctrl+E or the "Source" button switches between them:
  - **Live preview** (the default): `Markup` gets an invisible tag. It is shown dimmed, so it can be edited, only while the cursor or selection touches the element it belongs to:
    - `**` while the cursor is inside the bold text or at its edge;
    - `#` while the cursor is on the heading;
    - `>` while the cursor is on that quote line.

    The core reports each markup span's element for this.

    Moving into a highlight reveals both `==` delimiters. Moving into a fenced block reveals the opening and closing fences together. Outside the active block, the first word of the info string appears in a tinted header with its original capitalization. The line breaks stay visible throughout.

    Block quotes have a vertical bar along the outer quote. A thematic break has a horizontal line until the cursor or selection touches it. Both use non-interactive overlays positioned after layout, with no characters inserted into the note.

    **Task markers** are drawn as checkboxes:
    - The bullet and marker together (`- [ ]`) are painted in the view's background colour, so they keep their space but cannot be seen. A transparent colour does not work: GTK draws alpha 0 as opaque, and a tiny alpha stopped all text from being drawn.
    - A `GtkCheckButton` is placed over it as a text-view overlay and repositioned after layout. They are also repositioned when the view's height changes: at startup the text is laid out before the view has its height. Nothing is placed before the view has a width and a height; checkboxes placed then were not drawn, and without the height trigger they stayed hidden until another note was opened.
    - Clicking the checkbox rewrites the character between the brackets as one undoable edit. The checkbox takes no input itself. Otherwise the text view takes the press first, moves the cursor into the marker and reveals the source. Instead, a click gesture in the capture phase on the editor's scrolled window handles presses on checkboxes before the text view sees them.
    - The text after a checked task, to the end of its line, is struck through.
    - The checkbox is centred over the whole `- [ ]`. The `- ` is not made invisible, because GTK reported the position of text after invisible text on the same line as if the invisible text were still there, which put the checkbox about one `- ` too far right. Instead, the `- ` is shrunk to almost no width (`scale` 0.01), and the `[ ]` uses regular monospace at 75 % size instead of bold, so task text starts close to bullet text. Monospace keeps `[ ]` and `[x]` equally wide, so checking a task does not shift its text.
    - The caret or selection reveals the exact source marker, including its bullet and the case of `[x]` or `[X]`. The reveal area includes both edges and one following space or tab. Moving farther into the task text restores the clickable checkbox. Source mode always shows the Markdown.
    - On a checked task, only the task text is struck through, not the whitespace around it.

    **Bullets** (`-`, `*`, `+`) of other list items are painted the same way, and a `•` label is drawn over them in the same way. Numbered items keep their numbers.

    Child anchors were rejected for this, because they would insert characters into the buffer.
  - **Enter in a list item** starts the next item, as `markdown::list_enter` decides:
    - the same bullet, or the next number;
    - an unchecked `[ ]` after a task;
    - the same indentation.

    In a numbered list, `markdown::list_number_edits` advances the consecutive sibling numbers below the insertion, including an empty final item. It skips nested lines and stops at a blank line, a different delimiter, a numbering restart or the end of the list. When Backspace joins lines or removes a selection spanning lines, it closes gaps in the following ascending sibling numbers. At the start of a numbered line, Ctrl+Delete uses GTK word deletion and shifts the following items down to reuse the removed number. On an empty line between ascending numbered items it removes the line break and preserves the next marker. Repeated or decreasing numbers start a separate run. Each insertion or join and its number changes form one undo step.

    Enter on an empty item removes its marker. The decision is in the core, so both clients behave the same. The text reads as rendered but the file is untouched. Hidden characters are still saved, and copying a selection copies its full source, because a selection reveals every element it touches.
  - **Source:** all syntax is visible and dimmed.

  Both modes use the same widget and buffer. Switching keeps the cursor, undo history, unsaved edits and scroll position, as Requirements §2 ask.
- **Updates:**
  - After every edit, the whole note is re-parsed and its tags replaced. This runs in a high-priority idle callback before GTK lays out and draws the next frame, so typed text never shows unstyled.
  - Notes over 100,000 characters wait instead for an 80 ms pause in typing.
  - When the cursor moves, only the markup whose visibility changes is re-tagged.
  - A loaded note is styled at once.

## Alternatives considered

- **GtkSourceView's Markdown language definition:** regular-expression based, desktop-only, and it would disagree with the core's parse (for example on tags or nested emphasis).
- **comrak:** builds a full syntax tree, which is more than highlighting needs. Its source positions are line/column based.
- **Tree-sitter Markdown:** incremental, but it is a C library with a separate block and inline grammar. It does not support the Obsidian extensions out of the box.
- **A separate read-only preview widget built from the parse:** it would duplicate layout work, lose the cursor position on every switch, and still not be editable. Live preview gives an editable rendered view with no second widget.

## Consequences

- Live preview is a step towards the rich editor in Requirements §2 (future), not the whole of it. These parts still show as source:
  - images (alt text only);
  - math rendering;
  - front matter (not shown as a properties view).

  Each can later be rendered with child widgets or paintables placed over the source. That never changes the file text.
- Text shifts slightly when the cursor enters or leaves an element and its markup appears or disappears. This is the same trade-off as Obsidian's Live Preview.
- Each keystroke re-parses and re-tags the whole note. That is fast for typical notes. Very large notes may need incremental updates later, limited to the edited blocks.
- A read-only reading mode, if needed, can be live preview with nothing revealed and editing turned off.
- Moving to GtkSourceView later is still possible: it is a `GtkTextView` subclass and accepts the same tags. That would bring search and replace, and space drawing.
- `pulldown-cmark`'s wiki-link support decides how `[[…]]` is read. It must be checked against the link-resolution fixtures once those exist (vault format §5).
