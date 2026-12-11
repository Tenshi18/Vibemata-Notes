# ADR-0007: Markdown parsing in the core, highlighting in the editor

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
- **Highlighting API:** `markdown::highlight(text) -> Vec<Span>`.
  - Each span is a byte range plus a `Style` (heading, strong, link, code, tag, …).
  - Syntax punctuation (`#`, `**`, `[`, `](url)`, list bullets) is a separate `Markup` style, so the editor can dim it.
  - Inline `#tags` are found by the core using the vault-format rules. They are not found in code, front matter or HTML.
  - Ranges are UTF-8 byte offsets. Each client converts them to its own text offsets: characters in GTK, UTF-16 on Android.
- **Desktop editor:** stays a plain `GtkTextView`. Each `Style` maps to a `GtkTextTag`.
  - Colours follow the light/dark style.
  - The body text uses a proportional font. Code, tables, math and front matter use a monospace font.
- **Updates:** the whole note is re-parsed and its tags replaced:
  - after 80 ms without typing;
  - immediately when a note is loaded.

## Alternatives considered

- **GtkSourceView's Markdown language definition:** regular-expression based, desktop-only, and it would disagree with the core's parse (for example on tags or nested emphasis).
- **comrak:** builds a full syntax tree, which is more than highlighting needs. Its source positions are line/column based.
- **Tree-sitter Markdown:** incremental, but it is a C library with a separate block and inline grammar. It does not support the Obsidian extensions out of the box.

## Consequences

- Each burst of typing re-parses and re-tags the whole note. That is fast for typical notes. Very large notes may need incremental updates later, limited to the edited blocks.
- The preview and the future rich editor will build on the same parse and options.
- Moving to GtkSourceView later is still possible: it is a `GtkTextView` subclass and accepts the same tags. That would bring search and replace, and space drawing.
- `pulldown-cmark`'s wiki-link support decides how `[[…]]` is read. It must be checked against the link-resolution fixtures once those exist (vault format §5).
