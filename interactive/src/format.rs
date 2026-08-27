//! A deterministic, comment-preserving formatter for pipe-form DDIR (`.ddp`).
//!
//! The formatter works on a lightweight concrete token stream rather than the
//! lowered AST. That is important: schemas, aliases, comments, and constructor
//! spelling are surface-language information and intentionally disappear while
//! parsing. Delimiter matching gives us enough syntax to lay out statements,
//! pipelines, calls, projections, and case arms without changing any tokens.

use std::fmt;

pub const DEFAULT_WIDTH: usize = 100;
const INDENT: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Word,
    String,
    Symbol,
    Comment,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    text: String,
    /// Newlines between the preceding token and this token in the input.
    newlines_before: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError(String);

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FormatError {}

/// Format one complete `.ddp` program at `width` columns.
pub fn format_ddp(source: &str, width: usize) -> Result<String, FormatError> {
    if width < 40 {
        return Err(FormatError(
            "DDP format width must be at least 40".to_string(),
        ));
    }
    let tokens = lex(source)?;
    let matching = matching_delimiters(&tokens)?;
    let projection_semis = projection_semicolons(&tokens);
    let mut formatter = Formatter {
        tokens: &tokens,
        matching,
        projection_semis,
        width,
        out: Output::default(),
    };
    formatter.format_block(0, tokens.len(), 0)?;
    formatter.out.finish();
    Ok(formatter.out.text)
}

fn lex(source: &str) -> Result<Vec<Token>, FormatError> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut pos = 0;
    let mut newlines = 0;

    while pos < bytes.len() {
        match bytes[pos] {
            b' ' | b'\t' | b'\r' => pos += 1,
            b'\n' => {
                newlines += 1;
                pos += 1;
            }
            b'-' if bytes.get(pos + 1) == Some(&b'-') => {
                let start = pos;
                pos += 2;
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
                tokens.push(Token {
                    kind: Kind::Comment,
                    text: source[start..pos].trim_end().to_string(),
                    newlines_before: std::mem::take(&mut newlines),
                });
            }
            b'"' => {
                let start = pos;
                pos += 1;
                let mut escaped = false;
                while pos < bytes.len() {
                    let byte = bytes[pos];
                    pos += 1;
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        break;
                    }
                }
                if bytes.get(pos.saturating_sub(1)) != Some(&b'"') {
                    return Err(FormatError("unterminated string literal".to_string()));
                }
                tokens.push(Token {
                    kind: Kind::String,
                    text: source[start..pos].to_string(),
                    newlines_before: std::mem::take(&mut newlines),
                });
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = pos;
                pos += 1;
                while pos < bytes.len()
                    && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_')
                {
                    pos += 1;
                }
                tokens.push(Token {
                    kind: Kind::Word,
                    text: source[start..pos].to_string(),
                    newlines_before: std::mem::take(&mut newlines),
                });
            }
            byte if byte.is_ascii_digit() => {
                let start = pos;
                pos += 1;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                tokens.push(Token {
                    kind: Kind::Word,
                    text: source[start..pos].to_string(),
                    newlines_before: std::mem::take(&mut newlines),
                });
            }
            b'$' | b'^' if bytes.get(pos + 1).is_some_and(u8::is_ascii_digit) => {
                let start = pos;
                pos += 2;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                tokens.push(Token {
                    kind: Kind::Word,
                    text: source[start..pos].to_string(),
                    newlines_before: std::mem::take(&mut newlines),
                });
            }
            _ => {
                let start = pos;
                let two = bytes.get(pos..pos + 2);
                if matches!(
                    two,
                    Some(b"::" | b"=>" | b"==" | b"!=" | b"<=" | b">=" | b"&&")
                ) {
                    pos += 2;
                } else {
                    pos += 1;
                }
                let text = &source[start..pos];
                if !matches!(
                    text,
                    "(" | ")"
                        | "{"
                        | "}"
                        | "["
                        | "]"
                        | ","
                        | ";"
                        | ":"
                        | "::"
                        | "."
                        | "="
                        | "=>"
                        | "=="
                        | "!="
                        | "<"
                        | "<="
                        | ">"
                        | ">="
                        | "&&"
                        | "|"
                        | "+"
                        | "-"
                        | "*"
                ) {
                    return Err(FormatError(format!("unexpected character `{text}`")));
                }
                tokens.push(Token {
                    kind: Kind::Symbol,
                    text: text.to_string(),
                    newlines_before: std::mem::take(&mut newlines),
                });
            }
        }
    }

    Ok(tokens)
}

fn matching_delimiters(tokens: &[Token]) -> Result<Vec<Option<usize>>, FormatError> {
    let mut matching = vec![None; tokens.len()];
    let mut stack: Vec<(usize, &str)> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.text.as_str() {
            "(" | "[" | "{" => stack.push((index, token.text.as_str())),
            ")" | "]" | "}" => {
                let Some((open_index, open)) = stack.pop() else {
                    return Err(FormatError(format!("unmatched `{}`", token.text)));
                };
                let expected = match open {
                    "(" => ")",
                    "[" => "]",
                    "{" => "}",
                    _ => unreachable!(),
                };
                if token.text != expected {
                    return Err(FormatError(format!(
                        "mismatched delimiter: `{open}` closed by `{}`",
                        token.text
                    )));
                }
                matching[open_index] = Some(index);
                matching[index] = Some(open_index);
            }
            _ => {}
        }
    }
    if let Some((_, open)) = stack.pop() {
        return Err(FormatError(format!("unclosed `{open}`")));
    }
    Ok(matching)
}

fn projection_semicolons(tokens: &[Token]) -> Vec<bool> {
    let mut result = vec![false; tokens.len()];
    let mut paren_depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        match token.text.as_str() {
            "(" => paren_depth += 1,
            ")" => paren_depth = paren_depth.saturating_sub(1),
            ";" if paren_depth > 0 => result[index] = true,
            _ => {}
        }
    }
    result
}

#[derive(Default)]
struct Output {
    text: String,
    column: usize,
    line_start: bool,
    last_token: Option<usize>,
}

impl Output {
    fn indent(&mut self, indent: usize) {
        if self.line_start {
            self.text.extend(std::iter::repeat_n(' ', indent));
            self.column = indent;
            self.line_start = false;
        }
    }

    fn space(&mut self) {
        if !self.line_start && !self.text.ends_with(' ') {
            self.text.push(' ');
            self.column += 1;
        }
    }

    fn push(&mut self, text: &str) {
        self.text.push_str(text);
        self.column += text.len();
        self.line_start = false;
    }

    fn newline(&mut self) {
        while self.text.ends_with(' ') {
            self.text.pop();
        }
        if !self.text.ends_with('\n') {
            self.text.push('\n');
        }
        self.column = 0;
        self.line_start = true;
        self.last_token = None;
    }

    fn blank_line(&mut self) {
        self.newline();
        if !self.text.ends_with("\n\n") {
            self.text.push('\n');
        }
    }

    fn finish(&mut self) {
        while self.text.ends_with("\n\n") {
            self.text.pop();
        }
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }
}

struct Formatter<'a> {
    tokens: &'a [Token],
    matching: Vec<Option<usize>>,
    projection_semis: Vec<bool>,
    width: usize,
    out: Output,
}

impl Formatter<'_> {
    fn format_block(
        &mut self,
        mut pos: usize,
        end: usize,
        indent: usize,
    ) -> Result<(), FormatError> {
        while pos < end {
            if self.tokens[pos].newlines_before >= 2 {
                self.out.blank_line();
            }
            if self.tokens[pos].kind == Kind::Comment {
                self.write_comment(pos, indent);
                self.out.newline();
                pos += 1;
                continue;
            }

            if self.is_scope_start(pos, end) {
                self.out.indent(indent);
                self.write_token(pos);
                self.write_token(pos + 1);
                self.write_token(pos + 2);
                self.out.newline();
                let close = self.matching[pos + 2].unwrap();
                self.format_block(pos + 3, close, indent + INDENT)?;
                self.out.indent(indent);
                self.write_token(close);
                pos = close + 1;
                if pos < end
                    && self.tokens[pos].kind == Kind::Comment
                    && self.tokens[pos].newlines_before == 0
                {
                    self.write_inline_comment(pos);
                    pos += 1;
                }
                self.out.newline();
                continue;
            }

            let semi = self.find_statement_end(pos, end)?;
            self.format_statement(pos, semi, indent);
            pos = semi + 1;
            if pos < end
                && self.tokens[pos].kind == Kind::Comment
                && self.tokens[pos].newlines_before == 0
            {
                self.write_inline_comment(pos);
                pos += 1;
            }
            self.out.newline();
        }
        Ok(())
    }

    fn is_scope_start(&self, pos: usize, end: usize) -> bool {
        pos + 2 < end
            && self.tokens[pos].kind == Kind::Word
            && self.tokens[pos + 1].text == ":"
            && self.tokens[pos + 2].text == "{"
    }

    fn find_statement_end(&self, mut pos: usize, end: usize) -> Result<usize, FormatError> {
        while pos < end {
            if self.tokens[pos].text == ";" {
                return Ok(pos);
            }
            if let Some(close) = self.matching[pos] {
                if matches!(self.tokens[pos].text.as_str(), "(" | "[" | "{") {
                    pos = close + 1;
                    continue;
                }
            }
            pos += 1;
        }
        Err(FormatError("statement has no terminating `;`".to_string()))
    }

    fn format_statement(&mut self, start: usize, semi: usize, indent: usize) {
        self.out.indent(indent);
        let eq = self.find_top_level(start, semi, "=");
        let expression_start = eq.map_or(start, |eq| eq + 1);
        let force_pipeline = self.count_top_level(expression_start, semi, "|") > 1;
        let flat = self.flat_range(start, semi + 1);
        if !force_pipeline
            && flat
                .as_ref()
                .is_some_and(|text| self.out.column + text.len() <= self.width)
        {
            self.write_flat(start, semi + 1, flat.unwrap());
            return;
        }

        if let Some(eq) = eq {
            self.render_range(start, eq + 1, indent, false, false, false, false);
            self.out.newline();
            let rhs_indent = indent + INDENT;
            self.out.indent(rhs_indent);
            self.render_range(eq + 1, semi, rhs_indent, true, false, false, false);
        } else {
            self.render_range(start, semi, indent, true, false, false, false);
        }
        self.write_token(semi);
    }

    fn find_top_level(&self, mut pos: usize, end: usize, needle: &str) -> Option<usize> {
        while pos < end {
            if self.tokens[pos].text == needle {
                return Some(pos);
            }
            if let Some(close) = self.matching[pos] {
                if matches!(self.tokens[pos].text.as_str(), "(" | "[" | "{") {
                    pos = close + 1;
                    continue;
                }
            }
            pos += 1;
        }
        None
    }

    fn count_top_level(&self, mut pos: usize, end: usize, needle: &str) -> usize {
        let mut count = 0;
        while pos < end {
            if self.tokens[pos].text == needle {
                count += 1;
            }
            if let Some(close) = self.matching[pos] {
                if matches!(self.tokens[pos].text.as_str(), "(" | "[" | "{") {
                    pos = close + 1;
                    continue;
                }
            }
            pos += 1;
        }
        count
    }

    fn render_range(
        &mut self,
        mut pos: usize,
        end: usize,
        indent: usize,
        break_pipes: bool,
        break_commas: bool,
        break_semis: bool,
        wrap_binary: bool,
    ) {
        while pos < end {
            let token = &self.tokens[pos];
            if self.out.line_start && token.kind != Kind::Comment {
                self.out.indent(indent);
            }
            if token.kind == Kind::Comment {
                if token.newlines_before == 0 && !self.out.line_start {
                    self.write_inline_comment(pos);
                } else {
                    self.out.newline();
                    self.write_comment(pos, indent);
                }
                self.out.newline();
                pos += 1;
                continue;
            }
            if break_pipes && token.text == "|" && !self.out.line_start {
                self.out.newline();
                self.out.indent(indent);
            }
            if break_pipes
                && matches!(token.text.as_str(), "+" | "-")
                && !self.is_unary_minus(pos)
                && self.binary_operand_would_overflow(pos, end)
                && !self.out.line_start
            {
                self.out.newline();
                self.out.indent(indent);
            }
            if wrap_binary
                && matches!(token.text.as_str(), "+" | "&&")
                && self.binary_operand_would_overflow(pos, end)
                && !self.out.line_start
            {
                self.out.newline();
                self.out.indent(indent + INDENT);
            }
            if break_commas && token.text == "," {
                self.write_token(pos);
                if pos + 1 < end
                    && self.tokens[pos + 1].kind == Kind::Comment
                    && self.tokens[pos + 1].newlines_before == 0
                {
                    self.write_inline_comment(pos + 1);
                    pos += 1;
                }
                self.out.newline();
                self.out.indent(indent);
                pos += 1;
                continue;
            }
            if break_semis && token.text == ";" {
                self.write_token(pos);
                if pos + 1 < end
                    && self.tokens[pos + 1].kind == Kind::Comment
                    && self.tokens[pos + 1].newlines_before == 0
                {
                    self.write_inline_comment(pos + 1);
                    pos += 1;
                }
                self.out.newline();
                self.out.indent(indent);
                pos += 1;
                continue;
            }
            if matches!(token.text.as_str(), "(" | "{" | "[") {
                let close = self.matching[pos].unwrap();
                self.render_group(pos, close, indent);
                pos = close + 1;
                continue;
            }
            self.write_token(pos);
            pos += 1;
        }
    }

    fn render_group(&mut self, open: usize, close: usize, indent: usize) {
        let flat = self.flat_range(open, close + 1);
        let has_pipes = self.find_top_level(open + 1, close, "|").is_some();
        let is_case_group = self.tokens[open].text == "{";
        let fits = flat.as_ref().is_some_and(|text| {
            !has_pipes
                && !is_case_group
                && self.out.column + self.space_before(open) + text.len() <= self.width
        });
        if self.tokens[open].text == "[" || fits {
            if let Some(flat) = flat {
                self.write_flat(open, close + 1, flat);
                return;
            }
        }

        self.write_token(open);
        if close == open + 1 {
            self.write_token(close);
            return;
        }
        let child_indent = indent + INDENT;
        self.out.newline();
        self.out.indent(child_indent);
        let has_commas = self.find_top_level(open + 1, close, ",").is_some();
        let break_semis = self
            .find_top_level(open + 1, close, ";")
            .is_some_and(|semi| semi > open + 1 && semi + 1 < close);
        self.render_range(
            open + 1,
            close,
            child_indent,
            has_pipes,
            has_commas,
            break_semis,
            true,
        );
        self.out.newline();
        self.out.indent(indent);
        self.write_token(close);
    }

    fn write_comment(&mut self, index: usize, indent: usize) {
        self.out.indent(indent);
        self.out.push(&self.tokens[index].text);
        self.out.last_token = None;
    }

    fn write_inline_comment(&mut self, index: usize) {
        if !self.out.line_start {
            self.out.push("  ");
        }
        self.out.push(&self.tokens[index].text);
        self.out.last_token = None;
    }

    fn write_flat(&mut self, start: usize, end: usize, text: String) {
        if self.space_before(start) != 0 {
            self.out.space();
        }
        self.out.push(&text);
        self.out.last_token = (start..end)
            .rev()
            .find(|index| self.tokens[*index].kind != Kind::Comment);
    }

    fn write_token(&mut self, index: usize) {
        if self.space_before(index) != 0 {
            self.out.space();
        }
        self.out.indent(self.out.column);
        self.out.push(&self.tokens[index].text);
        self.out.last_token = Some(index);
    }

    fn space_before(&self, current: usize) -> usize {
        let Some(previous) = self.out.last_token else {
            return 0;
        };
        usize::from(self.needs_space(previous, current))
    }

    fn flat_range(&self, start: usize, end: usize) -> Option<String> {
        if self.tokens[start..end]
            .iter()
            .any(|token| token.kind == Kind::Comment)
        {
            return None;
        }
        let mut text = String::new();
        let mut previous = None;
        for index in start..end {
            if let Some(previous) = previous {
                if self.needs_space(previous, index) {
                    text.push(' ');
                }
            }
            text.push_str(&self.tokens[index].text);
            previous = Some(index);
        }
        Some(text)
    }

    fn needs_space(&self, previous: usize, current: usize) -> bool {
        let prev = self.tokens[previous].text.as_str();
        let curr = self.tokens[current].text.as_str();

        if curr == ";" {
            return self.projection_semis[current] && prev != "(";
        }
        if prev == ";" {
            return self.projection_semis[previous] && curr != ")";
        }
        if matches!(curr, ")" | "]" | "}" | "," | "." | "::" | ":") {
            return false;
        }
        if matches!(prev, "(" | "[" | "." | "::") {
            return false;
        }
        if curr == "(" {
            return prev == "as" || prev == "," || is_operator(prev);
        }
        if curr == "[" {
            return false;
        }
        if curr == "{" || prev == "}" {
            return true;
        }
        if prev == "," || prev == ":" {
            return true;
        }
        if self.is_unary_minus(previous) {
            return false;
        }
        if self.is_unary_minus(current) {
            return !matches!(prev, "(" | "[" | "," | ";");
        }
        if is_operator(prev) || is_operator(curr) {
            return true;
        }
        true
    }

    fn is_unary_minus(&self, index: usize) -> bool {
        if self.tokens[index].text != "-" {
            return false;
        }
        let previous = (0..index)
            .rev()
            .find(|i| self.tokens[*i].kind != Kind::Comment);
        previous.is_none_or(|previous| {
            matches!(
                self.tokens[previous].text.as_str(),
                "(" | "["
                    | "{"
                    | ","
                    | ";"
                    | "="
                    | "=>"
                    | "=="
                    | "!="
                    | "<"
                    | "<="
                    | ">"
                    | ">="
                    | "&&"
                    | "|"
                    | "+"
                    | "-"
                    | "*"
            )
        })
    }

    fn binary_operand_would_overflow(&self, operator: usize, end: usize) -> bool {
        let mut pos = operator + 1;
        while pos < end {
            if matches!(
                self.tokens[pos].text.as_str(),
                "," | ";" | "|" | "+" | "-" | "&&"
            ) {
                break;
            }
            if let Some(close) = self.matching[pos] {
                if matches!(self.tokens[pos].text.as_str(), "(" | "[" | "{") {
                    pos = close + 1;
                    continue;
                }
            }
            pos += 1;
        }
        let operand = self
            .flat_range(operator + 1, pos)
            .map_or(0, |text| text.len());
        // Leave one column for the enclosing statement terminator or closing
        // delimiter; otherwise a perfectly packed expression becomes a
        // one-column overflow when `;` or `)` is emitted.
        self.out.column + self.tokens[operator].text.len() + operand + 2 >= self.width
    }
}

fn is_operator(text: &str) -> bool {
    matches!(
        text,
        "=" | "=>" | "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "|" | "+" | "-" | "*"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_a_long_aliased_pipeline() {
        let input = "let s2(line, pos ; c0, c1) = (chars | map(line, pos + 1 ; pos, code) | as (line, next ; pos, c0)) as prefix\n               | join(chars as char, (prefix.line, prefix.pos ; prefix.c0, char.code));";
        let expected = r#"let s2(line, pos ; c0, c1) =
    (
        chars
        | map(line, pos + 1 ; pos, code)
        | as (line, next ; pos, c0)
    ) as prefix
    | join(chars as char, (prefix.line, prefix.pos ; prefix.c0, char.code));
"#;
        assert_eq!(format_ddp(input, 100).unwrap(), expected);
    }

    #[test]
    fn packs_collection_addition_before_the_next_pipe() {
        let input = "let symm(row,col;next_row,next_col)=e1+e2+r1+r2+s4|count|filter(count==2)|map(row,col;next_row,next_col);";
        let expected = r#"let symm(row, col ; next_row, next_col) =
    e1 + e2 + r1 + r2 + s4
    | count
    | filter(count == 2)
    | map(row, col ; next_row, next_col);
"#;
        assert_eq!(format_ddp(input, 100).unwrap(), expected);
    }

    #[test]
    fn breaks_a_multi_stage_pipeline_even_when_it_fits() {
        let input = "let nodes(node;label)=edges|map(dst;dst)|as(node;label)|enter_at(label);";
        let expected = r#"let nodes(node ; label) =
    edges
    | map(dst ; dst)
    | as (node ; label)
    | enter_at(label);
"#;
        assert_eq!(format_ddp(input, 100).unwrap(), expected);
    }

    #[test]
    fn preserves_comments_and_is_idempotent() {
        let input = r#"-- before
let raw(row,col;code)=input 0; -- after

scope:{
-- body
var rows(row,col;)=raw|filter(code >= 0)|distinct;
}
"#;
        let once = format_ddp(input, 80).unwrap();
        let twice = format_ddp(&once, 80).unwrap();
        assert_eq!(once, twice);
        crate::parse::pipe::parse(&once);
        assert!(once.contains(";  -- after"));
        assert!(once.contains("\n\n"));
    }

    #[test]
    fn formatting_preserves_the_concrete_token_stream() {
        let input = r#"con Pair(2)=0;
let raw(a;b)=input 0;
let x(a;b)=raw|map(a;case b { Pair(left,right)=>left + -right, _=>0, }); -- tail
export "result"=x|inspect(done);
"#;
        let formatted = format_ddp(input, 60).unwrap();
        let token_stream = |source: &str| {
            lex(source)
                .unwrap()
                .into_iter()
                .map(|token| (token.kind, token.text))
                .collect::<Vec<_>>()
        };
        assert_eq!(token_stream(input), token_stream(&formatted));
        crate::parse::pipe::parse(&formatted);
    }
}
