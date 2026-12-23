//! Presentation of fenced blocks. Pulldown decides which lines are code.
//! Only inspect fence punctuation outside the parser's code text ranges.

use super::{Range, Spans, Style, without_line_break};

pub(super) struct Fence {
    language: Language,
    block_comment: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Json,
    Plain,
}

impl Fence {
    pub(super) fn new(info: &str) -> Self {
        let language = match info.split_whitespace().next().unwrap_or_default().to_ascii_lowercase().as_str() {
            "rs" | "rust" => Language::Rust,
            "py" | "python" | "python3" => Language::Python,
            "js" | "javascript" | "jsx" => Language::JavaScript,
            "ts" | "typescript" | "tsx" => Language::TypeScript,
            "json" => Language::Json,
            _ => Language::Plain,
        };
        Self { language, block_comment: false }
    }

    /// A lightweight lexical pass, independent of the client and colour theme.
    pub(super) fn tokens(&mut self, source: &str, range: Range<usize>, spans: &mut Spans) {
        use Language::*;
        if self.language == Plain {
            return;
        }
        let slash_comments = matches!(self.language, Rust | JavaScript | TypeScript);
        let mut i = range.start;
        while i < range.end {
            let rest = &source[i..range.end];
            let first = rest.as_bytes()[0];
            let (len, style) = if self.block_comment || (slash_comments && rest.starts_with("/*")) {
                let skip = if self.block_comment { 0 } else { 2 };
                let close = rest[skip..].find("*/").map(|n| n + skip + 2);
                self.block_comment = close.is_none();
                (close.unwrap_or(rest.len()), Style::CodeComment)
            } else if (slash_comments && rest.starts_with("//")) || (self.language == Python && first == b'#') {
                (rest.find('\n').unwrap_or(rest.len()), Style::CodeComment)
            } else if first == b'"'
                || (first == b'\'' && matches!(self.language, Python | JavaScript | TypeScript))
                || (first == b'`' && matches!(self.language, JavaScript | TypeScript))
            {
                let mut escaped = false;
                let mut end = rest.len();
                for (n, byte) in rest.bytes().enumerate().skip(1) {
                    if byte == b'\n' || (!escaped && byte == first) {
                        end = n + 1;
                        break;
                    }
                    escaped = !escaped && byte == b'\\';
                }
                (end, Style::CodeString)
            } else if first.is_ascii_alphanumeric() || first == b'_' {
                let len = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
                if !self.language.keyword(&rest[..len]) {
                    i += len;
                    continue;
                }
                (len, Style::CodeKeyword)
            } else {
                i += rest.chars().next().unwrap().len_utf8();
                continue;
            };
            spans.add(i..i + len, style);
            i += len;
        }
    }
}

impl Language {
    fn keyword(self, word: &str) -> bool {
        use Language::*;
        let common = matches!(word, "if" | "else" | "for" | "while" | "in" | "return" | "break" | "continue"
            | "class" | "async" | "await" | "as" | "import" | "from" | "try" | "finally");
        match self {
            Plain => false,
            Json => matches!(word, "true" | "false" | "null"),
            Python => common || matches!(word, "def" | "lambda" | "elif" | "except" | "with" | "yield" | "raise"
                | "pass" | "is" | "not" | "or" | "and" | "True" | "False" | "None"),
            Rust => matches!(word, "fn" | "mut" | "let" | "pub" | "impl" | "use" | "mod" | "struct" | "enum"
                | "match" | "loop" | "trait" | "type" | "ref" | "self" | "const" | "static" | "move" | "where"
                | "true" | "false" | "if" | "else" | "for" | "while" | "in" | "return" | "break" | "continue"
                | "async" | "await" | "as" | "unsafe" | "crate" | "super" | "dyn"),
            JavaScript | TypeScript => common
                || matches!(word, "function" | "let" | "const" | "var" | "export" | "default" | "new" | "this"
                    | "switch" | "case" | "throw" | "catch" | "extends" | "true" | "false" | "null" | "undefined")
                || (self == TypeScript && matches!(word, "type" | "interface" | "enum" | "implements" | "readonly")),
        }
    }
}

/// Keep the language label and both line breaks. Only the matching closing
/// fence can be hidden, never a lookalike in an unterminated block.
pub(super) fn fences(source: &str, range: &Range<usize>, last_child: usize, spans: &mut Spans) {
    let element = without_line_break(source, range);
    let block = &source[element.clone()];
    let Some(ch @ ('`' | '~')) = block.chars().next() else { return };
    let width = block.len() - block.trim_start_matches(ch).len();
    let opening_end = element.start + width;
    spans.add_markup(element.start..opening_end, element.clone());
    let label = block.find(['\n', '\r']).unwrap_or(block.len());
    let info = &source[opening_end..element.start + label];
    if let Some(language) = info.split_whitespace().next() {
        let start = opening_end + info.len() - info.trim_start().len();
        spans.add_with_element(start..start + language.len(), Style::CodeLabel, element.clone());
    }
    let trimmed = block.trim_end_matches([' ', '\t']);
    let close = element.start + trimmed.trim_end_matches(ch).len();
    let end = element.start + trimmed.len();
    if close > element.start + label && close >= last_child && end - close >= width {
        spans.add_markup(close..end, element);
    }
}
