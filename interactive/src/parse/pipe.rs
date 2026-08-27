//! Pipe syntax parser for .ddp files — and the surface-language reference.
//!
//! A program is a sequence of statements; an expression is a source piped
//! through operators (`expr | op | op`). Two layers: the *collection* language
//! (the dataflow graph) and the *scalar* language ([`Term`], per-row value
//! computation over [`crate::ir::Value`]).
//!
//! # Collection language
//!
//! Sources: `input N` (positional input), `import "name"` (named trace),
//! `name` (a `let`/`var` in scope), `scope::field` (a child scope's export).
//! Operators chain with `|`:
//!
//! - `| key(k… ; v…)` — reshape to `(key ; val)`; `map` is an alias.
//! - `| join(other, (k… ; v…))` — equijoin on the key.
//! - `| min` / `| distinct` / `| count` / `| collect` — reduce; `collect` is
//!   NEST (gather a key's values into a `List`).
//! - `| filter(term)` — keep rows where `term` is truthy (a nonzero `Int`).
//! - `| flatmap(term)` — UNNEST: explode a `List`-valued `term` into one row
//!   per element, value `tuple(pos, element)`.
//! - `| negate` · `| arrange` · `| inspect(label)` · `| enter_at(term)` ·
//!   `| lift_iter`.
//! - `a + b` (concat), `a - b` (concat with `b` negated).
//!
//! Statements: `let x = …;`, `var x = …;` (a feedback variable, for
//! recursion), `name: { … }` (a nested scope), `export "name" = …;` (a
//! program output, root scope only). A relation can persist names for its key
//! and value fields with `let edges(src ; dst) = …;`; tuple patterns may be
//! nested and `_` ignores a field. Headers are collected before bodies are
//! parsed, so names work for forward references and recursive `var`s without
//! changing dataflow semantics or becoming runtime values. `| as (k… ; v…)`
//! labels an intermediate pipeline shape, while `edges as e` gives a relation
//! a local alias (most useful in joins). `con Name(arity) = tag;` declares a
//! constructor (see below); it is parse-time only and emits no IR.
//!
//! # Scalar language (`Term`)
//!
//! Evaluated against an environment of input rows. Persisted field names are
//! the normal surface syntax; join collisions must be qualified (`left.id`,
//! `right.id`). The positional forms remain available for compatibility:
//! linear ops bind `$0` = key, `$1` = value; a join binds `$0` = key, `$1` =
//! left value, `$2` = right value.
//!
//! - Access: `$n` is a whole row — in a projection it *splices* the row's
//!   fields; `$n[i]` selects field `i`; chains as `$n[i][j]`.
//! - Arithmetic / compare / logic: `+ - *`, `== != < <= > >=`, `&&`,
//!   `or(a, b)`, `not(x)`, unary `-x`.
//! - Products: `tuple(a, …)`; index with `v[i]` or `proj(v, i)`; `len(v)`.
//! - Lists: `list(a, …)`; eliminated by `flatmap` / `collect` / `fold`.
//! - Sums: `inject(tag, payload)` (alias `variant`); test with `istag(tag, v)`.
//! - Constructors (sugar): after `con Name(arity) = tag;`, a call `Name(a, b)`
//!   desugars to `inject(tag, tuple(a, b))`.
//! - Pattern match: `case scrut { Ctor(a, b) => arm, …, _ => default }` — each
//!   arm binds the matched variant's payload fields by name.
//! - Fold: `fold(list, init, (acc, item) => step)`. The legacy three-argument
//!   form binds `^0` = item and `^1` = accumulator.
//! - Binders: `^k` refers to the k-th enclosing `case`/`fold` binder (de
//!   Bruijn, innermost = 0); `case` patterns also bind payload fields by name.
//! - Conditional: `if(cond, then, els)`.
//!
//! The applicative front-end ([`super::applicative`], `.ddir` files) parses the
//! same scalar grammar with an S-expression operator syntax (`MAP`, `JOIN`, …).

use std::collections::{HashMap, HashSet};

use super::*;

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Let, Var, Export, Con, Case, Fold, As,
    Input, Import, Key, Map, Join, Min, Distinct, Count, Collect, Arrange, Negate, Filter, EnterAt, LiftIter, FlatMap, Inspect,
    Ident(String), Int(i64), Str(String),
    Dollar, Caret, LParen, RParen, LBrace, RBrace, LBracket, RBracket, Dot,
    Comma, Semi, Colon, ColonColon, Eq, EqEq, NotEq, Lt, LtEq, Gt, GtEq, AndAnd, FatArrow,
    Pipe, Plus, Minus, Star, Eof,
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&ch) = chars.peek() {
        match ch {
            ' ' | '\t' | '\n' | '\r' => { chars.next(); },
            '-' if chars.clone().nth(1).map_or(false, |c| c == '-') => {
                while let Some(&c) = chars.peek() { chars.next(); if c == '\n' { break; } }
            },
            '(' => { chars.next(); tokens.push(Token::LParen); },
            ')' => { chars.next(); tokens.push(Token::RParen); },
            '{' => { chars.next(); tokens.push(Token::LBrace); },
            '}' => { chars.next(); tokens.push(Token::RBrace); },
            '[' => { chars.next(); tokens.push(Token::LBracket); },
            ']' => { chars.next(); tokens.push(Token::RBracket); },
            '.' => { chars.next(); tokens.push(Token::Dot); },
            ',' => { chars.next(); tokens.push(Token::Comma); },
            ';' => { chars.next(); tokens.push(Token::Semi); },
            '|' => { chars.next(); tokens.push(Token::Pipe); },
            '&' => { chars.next(); if chars.peek() == Some(&'&') { chars.next(); tokens.push(Token::AndAnd); } else { panic!("Expected && after &"); } },
            '+' => { chars.next(); tokens.push(Token::Plus); },
            '*' => { chars.next(); tokens.push(Token::Star); },
            '^' => { chars.next(); tokens.push(Token::Caret); },
            '=' => { chars.next(); match chars.peek() { Some(&'=') => { chars.next(); tokens.push(Token::EqEq); }, Some(&'>') => { chars.next(); tokens.push(Token::FatArrow); }, _ => tokens.push(Token::Eq) } },
            '!' => { chars.next(); if chars.peek() == Some(&'=') { chars.next(); tokens.push(Token::NotEq); } else { panic!("Expected != after !"); } },
            '<' => { chars.next(); if chars.peek() == Some(&'=') { chars.next(); tokens.push(Token::LtEq); } else { tokens.push(Token::Lt); } },
            '>' => { chars.next(); if chars.peek() == Some(&'=') { chars.next(); tokens.push(Token::GtEq); } else { tokens.push(Token::Gt); } },
            '$' => { chars.next(); tokens.push(Token::Dollar); },
            '"' => {
                // String literal: the quoted name in `import "..."` / `export "..." = ...`.
                // Names carry no escapes, so read verbatim up to the closing quote.
                chars.next();
                let mut s = String::new();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' { closed = true; break; }
                    s.push(c);
                }
                if !closed { panic!("Unterminated string literal"); }
                tokens.push(Token::Str(s));
            },
            '-' => { chars.next(); tokens.push(Token::Minus); },
            ':' => { chars.next(); if chars.peek() == Some(&':') { chars.next(); tokens.push(Token::ColonColon); } else { tokens.push(Token::Colon); } },
            c if c.is_ascii_digit() => {
                let mut num = String::new();
                while let Some(&c) = chars.peek() { if c.is_ascii_digit() { num.push(c); chars.next(); } else { break; } }
                tokens.push(Token::Int(num.parse().unwrap()));
            },
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut ident = String::new();
                while let Some(&c) = chars.peek() { if c.is_ascii_alphanumeric() || c == '_' { ident.push(c); chars.next(); } else { break; } }
                tokens.push(match ident.as_str() {
                    "let" => Token::Let, "var" => Token::Var, "export" => Token::Export,
                    "as" => Token::As,
                    "con" => Token::Con, "case" => Token::Case, "fold" => Token::Fold,
                    "input" => Token::Input, "import" => Token::Import,
                    "key" => Token::Key, "map" => Token::Map,
                    "join" => Token::Join, "min" => Token::Min, "distinct" => Token::Distinct,
                    "count" => Token::Count, "collect" => Token::Collect,
                    "flatmap" => Token::FlatMap,
                    "arrange" => Token::Arrange, "negate" => Token::Negate,
                    "filter" => Token::Filter, "enter_at" => Token::EnterAt, "inspect" => Token::Inspect,
                    "lift_iter" => Token::LiftIter,
                    _ => Token::Ident(ident),
                });
            },
            other => panic!("Unexpected character: {:?}", other),
        }
    }
    tokens.push(Token::Eof);
    tokens
}

/// A name pattern attached to a collection binding. Top-level patterns name
/// key/value fields; nested tuple patterns name paths within a field.
#[derive(Debug, Clone)]
enum FieldPattern {
    Name(String),
    Ignore,
    Tuple(Vec<FieldPattern>),
}

#[derive(Debug, Clone)]
struct SchemaDecl {
    key: Vec<FieldPattern>,
    val: Vec<FieldPattern>,
}

/// Surface-only row schema. Terms are paths rooted at `$0` (key) or `$1`
/// (value), exactly as the scalar evaluator expects. The schema is erased as
/// the parser produces the ordinary positional AST.
#[derive(Debug, Clone)]
struct Schema {
    key: Vec<Term>,
    val: Vec<Term>,
    fields: HashMap<String, Term>,
    known: bool,
}

impl Schema {
    fn unknown() -> Self {
        Self { key: Vec::new(), val: Vec::new(), fields: HashMap::new(), known: false }
    }

    fn projected(key_names: Vec<Option<String>>, val_names: Vec<Option<String>>) -> Self {
        let key = (0..key_names.len()).map(|i| project(Term::Var(0), i)).collect::<Vec<_>>();
        let val = (0..val_names.len()).map(|i| project(Term::Var(1), i)).collect::<Vec<_>>();
        let mut fields = HashMap::new();
        let mut ambiguous = HashSet::new();
        for (name, term) in key_names.into_iter().zip(key.iter().cloned())
            .chain(val_names.into_iter().zip(val.iter().cloned()))
        {
            if let Some(name) = name {
                if ambiguous.contains(&name) {
                    continue;
                } else if fields.remove(&name).is_some() {
                    ambiguous.insert(name);
                } else {
                    fields.insert(name, term);
                }
            }
        }
        Self { key, val, fields, known: true }
    }

    fn declared(decl: &SchemaDecl) -> Self {
        let key = (0..decl.key.len()).map(|i| project(Term::Var(0), i)).collect::<Vec<_>>();
        let val = (0..decl.val.len()).map(|i| project(Term::Var(1), i)).collect::<Vec<_>>();
        let mut fields = HashMap::new();
        bind_patterns(&decl.key, &key, &mut fields);
        bind_patterns(&decl.val, &val, &mut fields);
        Self { key, val, fields, known: true }
    }

    fn relabel(&self, decl: &SchemaDecl, relation: &str) -> Self {
        let (key, val) = if self.known {
            assert_eq!(self.key.len(), decl.key.len(), "schema for `{relation}` names {} key fields, expression has {}", decl.key.len(), self.key.len());
            assert_eq!(self.val.len(), decl.val.len(), "schema for `{relation}` names {} value fields, expression has {}", decl.val.len(), self.val.len());
            (self.key.clone(), self.val.clone())
        } else {
            ((0..decl.key.len()).map(|i| project(Term::Var(0), i)).collect(),
             (0..decl.val.len()).map(|i| project(Term::Var(1), i)).collect())
        };
        let mut fields = HashMap::new();
        bind_patterns(&decl.key, &key, &mut fields);
        bind_patterns(&decl.val, &val, &mut fields);
        Self { key, val, fields, known: true }
    }

    fn replace_value_with(&self, slots: Vec<Term>, names: &[&str]) -> Self {
        let mut fields = self.fields.iter()
            .filter(|(_, term)| root_var(term) == Some(0))
            .map(|(name, term)| (name.clone(), term.clone()))
            .collect::<HashMap<_, _>>();
        for (name, term) in names.iter().zip(slots.iter()) {
            insert_field(&mut fields, (*name).to_string(), term.clone());
        }
        Self { key: self.key.clone(), val: slots, fields, known: self.known }
    }

    fn for_join(&self, value_var: usize) -> Self {
        Self {
            key: self.key.iter().map(|t| rebase_vars(t, value_var)).collect(),
            val: self.val.iter().map(|t| rebase_vars(t, value_var)).collect(),
            fields: self.fields.iter().map(|(n, t)| (n.clone(), rebase_vars(t, value_var))).collect(),
            known: self.known,
        }
    }
}

fn project(term: Term, field: usize) -> Term { Term::Proj(Box::new(term), field) }

fn root_var(term: &Term) -> Option<usize> {
    match term {
        Term::Var(i) => Some(*i),
        Term::Proj(inner, _) => root_var(inner),
        _ => None,
    }
}

fn insert_field(fields: &mut HashMap<String, Term>, name: String, term: Term) {
    if name != "_" {
        assert!(fields.insert(name.clone(), term).is_none(), "duplicate field name `{name}` in schema");
    }
}

fn bind_patterns(patterns: &[FieldPattern], slots: &[Term], fields: &mut HashMap<String, Term>) {
    assert_eq!(patterns.len(), slots.len());
    for (pattern, slot) in patterns.iter().zip(slots) { bind_pattern(pattern, slot.clone(), fields); }
}

fn bind_pattern(pattern: &FieldPattern, term: Term, fields: &mut HashMap<String, Term>) {
    match pattern {
        FieldPattern::Name(name) => insert_field(fields, name.clone(), term),
        FieldPattern::Ignore => {},
        FieldPattern::Tuple(patterns) => {
            for (i, pattern) in patterns.iter().enumerate() {
                bind_pattern(pattern, project(term.clone(), i), fields);
            }
        }
    }
}

fn rebase_vars(term: &Term, value_var: usize) -> Term {
    match term {
        Term::Var(0) => Term::Var(0),
        Term::Var(1) => Term::Var(value_var),
        Term::Var(i) => Term::Var(*i),
        Term::Bound(k) => Term::Bound(*k),
        Term::Int(n) => Term::Int(*n),
        Term::Tuple(xs) => Term::Tuple(xs.iter().map(|x| rebase_vars(x, value_var)).collect()),
        Term::List(xs) => Term::List(xs.iter().map(|x| rebase_vars(x, value_var)).collect()),
        Term::Spread(x) => Term::Spread(Box::new(rebase_vars(x, value_var))),
        Term::Proj(x, i) => Term::Proj(Box::new(rebase_vars(x, value_var)), *i),
        Term::Inject(tag, x) => Term::Inject(Box::new(rebase_vars(tag, value_var)), Box::new(rebase_vars(x, value_var))),
        Term::Case { scrutinee, arms, default } => Term::Case {
            scrutinee: Box::new(rebase_vars(scrutinee, value_var)),
            arms: arms.iter().map(|x| rebase_vars(x, value_var)).collect(),
            default: default.as_ref().map(|x| Box::new(rebase_vars(x, value_var))),
        },
        Term::Fold { list, init, step } => Term::Fold {
            list: Box::new(rebase_vars(list, value_var)),
            init: Box::new(rebase_vars(init, value_var)),
            step: Box::new(rebase_vars(step, value_var)),
        },
        Term::If { cond, then, els } => Term::If {
            cond: Box::new(rebase_vars(cond, value_var)),
            then: Box::new(rebase_vars(then, value_var)),
            els: Box::new(rebase_vars(els, value_var)),
        },
        Term::Unary(op, x) => Term::Unary(*op, Box::new(rebase_vars(x, value_var))),
        Term::Binary(op, l, r) => Term::Binary(*op, Box::new(rebase_vars(l, value_var)), Box::new(rebase_vars(r, value_var))),
        Term::Hash(xs) => Term::Hash(xs.iter().map(|x| rebase_vars(x, value_var)).collect()),
    }
}

#[derive(Debug)]
struct ParsedExpr {
    expr: Expr,
    schema: Schema,
    alias: Option<String>,
}

fn parse_field_pattern_at(tokens: &[Token], pos: &mut usize) -> FieldPattern {
    match tokens.get(*pos).cloned() {
        Some(Token::Ident(name)) => {
            *pos += 1;
            if name == "_" { FieldPattern::Ignore } else { FieldPattern::Name(name) }
        },
        Some(Token::Count) => { *pos += 1; FieldPattern::Name("count".to_string()) },
        Some(Token::LParen) => {
            *pos += 1;
            let mut fields = Vec::new();
            if tokens.get(*pos) != Some(&Token::RParen) {
                fields.push(parse_field_pattern_at(tokens, pos));
                while tokens.get(*pos) == Some(&Token::Comma) {
                    *pos += 1;
                    if tokens.get(*pos) == Some(&Token::RParen) { break; }
                    fields.push(parse_field_pattern_at(tokens, pos));
                }
            }
            assert_eq!(tokens.get(*pos), Some(&Token::RParen), "unterminated tuple pattern in schema");
            *pos += 1;
            FieldPattern::Tuple(fields)
        },
        other => panic!("expected field name or tuple pattern in schema, got {other:?}"),
    }
}

fn parse_pattern_list_at(tokens: &[Token], pos: &mut usize, terminators: &[Token]) -> Vec<FieldPattern> {
    let mut fields = Vec::new();
    if terminators.contains(tokens.get(*pos).unwrap_or(&Token::Eof)) { return fields; }
    fields.push(parse_field_pattern_at(tokens, pos));
    while tokens.get(*pos) == Some(&Token::Comma) {
        *pos += 1;
        if terminators.contains(tokens.get(*pos).unwrap_or(&Token::Eof)) { break; }
        fields.push(parse_field_pattern_at(tokens, pos));
    }
    fields
}

fn parse_schema_decl_at(tokens: &[Token], pos: &mut usize) -> SchemaDecl {
    assert_eq!(tokens.get(*pos), Some(&Token::LParen));
    *pos += 1;
    let key = parse_pattern_list_at(tokens, pos, &[Token::Semi, Token::RParen]);
    let val = if tokens.get(*pos) == Some(&Token::Semi) {
        *pos += 1;
        parse_pattern_list_at(tokens, pos, &[Token::RParen])
    } else {
        Vec::new()
    };
    assert_eq!(tokens.get(*pos), Some(&Token::RParen), "unterminated relation schema");
    *pos += 1;
    SchemaDecl { key, val }
}

/// Collect all annotated relation headers before parsing any bodies. This is
/// what keeps field-name resolution compatible with forward references and
/// synchronous recursive `var`s: source order never enters name resolution.
fn scan_schema_headers(tokens: &[Token]) -> HashMap<String, Schema> {
    fn skip_statement(tokens: &[Token], pos: &mut usize) {
        let (mut parens, mut braces, mut brackets) = (0usize, 0usize, 0usize);
        loop {
            match tokens.get(*pos).unwrap_or(&Token::Eof) {
                Token::LParen => parens += 1,
                Token::RParen => parens = parens.saturating_sub(1),
                Token::LBrace => braces += 1,
                Token::RBrace => braces = braces.saturating_sub(1),
                Token::LBracket => brackets += 1,
                Token::RBracket => brackets = brackets.saturating_sub(1),
                Token::Semi if parens == 0 && braces == 0 && brackets == 0 => { *pos += 1; return; },
                Token::Eof => return,
                _ => {},
            }
            *pos += 1;
        }
    }

    fn scan_scope(tokens: &[Token], pos: &mut usize, path: &mut Vec<String>, out: &mut HashMap<String, Schema>) {
        while !matches!(tokens.get(*pos), Some(Token::RBrace | Token::Eof) | None) {
            match tokens.get(*pos) {
                Some(Token::Let | Token::Var) => {
                    *pos += 1;
                    let name = match tokens.get(*pos).cloned() {
                        Some(Token::Ident(name)) => name,
                        other => panic!("expected relation name after let/var, got {other:?}"),
                    };
                    *pos += 1;
                    if tokens.get(*pos) == Some(&Token::LParen) {
                        let decl = parse_schema_decl_at(tokens, pos);
                        let mut qualified = path.clone();
                        qualified.push(name);
                        out.insert(qualified.join("::"), Schema::declared(&decl));
                    }
                    skip_statement(tokens, pos);
                },
                Some(Token::Ident(name)) if tokens.get(*pos + 1) == Some(&Token::Colon)
                    && tokens.get(*pos + 2) == Some(&Token::LBrace) =>
                {
                    let name = name.clone();
                    *pos += 3;
                    path.push(name);
                    scan_scope(tokens, pos, path, out);
                    path.pop();
                    assert_eq!(tokens.get(*pos), Some(&Token::RBrace));
                    *pos += 1;
                },
                _ => skip_statement(tokens, pos),
            }
        }
    }

    let mut out = HashMap::new();
    let mut pos = 0;
    scan_scope(tokens, &mut pos, &mut Vec::new(), &mut out);
    out
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Declared constructors: name -> (tag, arity). Populated by `con` decls,
    /// used to desugar `Name(args)` and pattern `case` arms.
    cons: std::collections::HashMap<String, (i64, usize)>,
    /// In-scope pattern binders, innermost last: (name, binder-depth, field).
    /// A use resolves to `Proj(Bound(cur_depth - binder_depth), field)`, so the
    /// de Bruijn index tracks nesting (a fold/case between binding and use).
    binders: Vec<(String, usize, Option<usize>)>,
    /// Number of `case`/`fold` binders currently in scope.
    depth: usize,
    /// Schemas are keyed by their fully-qualified relation name. Annotated
    /// headers are preloaded before parsing; inferred schemas replace them as
    /// statements are elaborated.
    schemas: HashMap<String, Schema>,
    scope_path: Vec<String>,
    /// Scalar field environment for the operator currently being parsed.
    fields: HashMap<String, Option<Term>>,
    qualified_fields: HashMap<(String, String), Term>,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        let schemas = scan_schema_headers(&tokens);
        Parser {
            tokens,
            pos: 0,
            cons: HashMap::new(),
            binders: Vec::new(),
            depth: 0,
            schemas,
            scope_path: Vec::new(),
            fields: HashMap::new(),
            qualified_fields: HashMap::new(),
        }
    }
    fn peek(&self) -> &Token { &self.tokens[self.pos] }
    fn next(&mut self) -> Token { let t = self.tokens[self.pos].clone(); self.pos += 1; t }
    fn expect(&mut self, expected: &Token) { let t = self.next(); assert_eq!(&t, expected, "Expected {:?}, got {:?}", expected, t); }

    fn parse_program(&mut self) -> Vec<Stmt> {
        let mut stmts = Vec::new();
        while *self.peek() != Token::Eof && *self.peek() != Token::RBrace {
            // `con Name(arity) = tag;` is a parse-time declaration (no IR).
            if *self.peek() == Token::Con {
                self.next();
                let name = self.parse_ident();
                self.expect(&Token::LParen);
                let arity = match self.next() { Token::Int(n) => n as usize, o => panic!("con: expected arity, got {:?}", o) };
                self.expect(&Token::RParen);
                self.expect(&Token::Eq);
                let tag = match self.next() { Token::Int(n) => n, o => panic!("con: expected tag, got {:?}", o) };
                self.expect(&Token::Semi);
                self.cons.insert(name, (tag, arity));
                continue;
            }
            stmts.push(self.parse_stmt());
        }
        stmts
    }

    /// Resolve a bare name to a pattern binder, if any.
    fn resolve_binder(&self, name: &str) -> Option<Term> {
        self.binders.iter().rev().find(|(n, _, _)| n == name).map(|(_, level, field)| {
            let bound = Term::Bound(self.depth - *level);
            field.map_or(bound.clone(), |field| project(bound, field))
        })
    }

    fn qualified_name(&self, name: &str) -> String {
        let mut path = self.scope_path.clone();
        path.push(name.to_string());
        path.join("::")
    }

    fn lookup_schema(&self, name: &str) -> Schema {
        for depth in (0..=self.scope_path.len()).rev() {
            let mut path = self.scope_path[..depth].to_vec();
            path.push(name.to_string());
            if let Some(schema) = self.schemas.get(&path.join("::")) { return schema.clone(); }
        }
        Schema::unknown()
    }

    fn lookup_qualified_schema(&self, scope: &str, field: &str) -> Schema {
        for depth in (0..=self.scope_path.len()).rev() {
            let mut path = self.scope_path[..depth].to_vec();
            path.push(scope.to_string());
            path.push(field.to_string());
            if let Some(schema) = self.schemas.get(&path.join("::")) { return schema.clone(); }
        }
        Schema::unknown()
    }

    fn parse_optional_schema_decl(&mut self) -> Option<SchemaDecl> {
        if *self.peek() != Token::LParen { return None; }
        let mut pos = self.pos;
        let decl = parse_schema_decl_at(&self.tokens, &mut pos);
        self.pos = pos;
        Some(decl)
    }

    fn install_schema(&mut self, name: &str, parsed: &ParsedExpr, decl: Option<&SchemaDecl>) {
        let schema = decl.map_or_else(|| parsed.schema.clone(), |decl| parsed.schema.relabel(decl, name));
        self.schemas.insert(self.qualified_name(name), schema);
    }

    fn parse_stmt(&mut self) -> Stmt {
        match self.peek().clone() {
            Token::Let => {
                self.next();
                let n = self.parse_ident();
                let decl = self.parse_optional_schema_decl();
                self.expect(&Token::Eq);
                let parsed = self.parse_pipe_expr();
                self.expect(&Token::Semi);
                self.install_schema(&n, &parsed, decl.as_ref());
                Stmt::Let(n, parsed.expr)
            },
            Token::Var => {
                self.next();
                let n = self.parse_ident();
                let decl = self.parse_optional_schema_decl();
                self.expect(&Token::Eq);
                let parsed = self.parse_pipe_expr();
                self.expect(&Token::Semi);
                self.install_schema(&n, &parsed, decl.as_ref());
                Stmt::Var(n, parsed.expr)
            },
            Token::Export => {
                self.next();
                let name = match self.next() {
                    Token::Str(s) => s,
                    o => panic!("Expected string literal after `export`, got {:?}", o),
                };
                self.expect(&Token::Eq);
                let e = self.parse_pipe_expr().expr;
                self.expect(&Token::Semi);
                Stmt::Export(name, e)
            },
            Token::Ident(_) => {
                let n = self.parse_ident(); self.expect(&Token::Colon);
                self.expect(&Token::LBrace);
                self.scope_path.push(n.clone());
                let b = self.parse_program();
                self.scope_path.pop();
                self.expect(&Token::RBrace);
                Stmt::Scope(n, b)
            },
            other => panic!("Unexpected token: {:?}", other),
        }
    }

    fn parse_ident(&mut self) -> String { match self.next() { Token::Ident(s) => s, other => panic!("Expected ident, got {:?}", other) } }

    fn parse_field_ident(&mut self) -> String {
        match self.next() {
            Token::Ident(s) => s,
            Token::Count => "count".to_string(),
            other => panic!("Expected field name, got {:?}", other),
        }
    }

    fn parse_pipe_expr(&mut self) -> ParsedExpr {
        let mut expr = self.parse_concat_expr();
        while *self.peek() == Token::Pipe {
            self.next();
            expr = self.parse_pipe_op(expr);
        }
        expr
    }

    fn parse_concat_expr(&mut self) -> ParsedExpr {
        let first = self.parse_atom();
        let mut parts = vec![first];
        loop {
            match self.peek() {
                Token::Plus => { self.next(); parts.push(self.parse_atom()); },
                Token::Minus => {
                    self.next();
                    let rhs = self.parse_atom();
                    parts.push(ParsedExpr { expr: Expr::Negate(Box::new(rhs.expr)), schema: rhs.schema, alias: rhs.alias });
                },
                _ => break,
            }
        }
        if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            let schema = parts[0].schema.clone();
            ParsedExpr { expr: Expr::Concat(parts.into_iter().map(|p| p.expr).collect()), schema, alias: None }
        }
    }

    fn parse_atom(&mut self) -> ParsedExpr {
        let mut parsed = match self.peek().clone() {
            Token::Input => {
                self.next();
                match self.next() {
                    Token::Int(n) => ParsedExpr { expr: Expr::Input(n as usize), schema: Schema::unknown(), alias: None },
                    o => panic!("Expected int, got {:?}", o),
                }
            },
            Token::Import => {
                self.next();
                match self.next() {
                    Token::Str(s) => ParsedExpr { expr: Expr::Import(s), schema: Schema::unknown(), alias: None },
                    o => panic!("Expected string literal after `import`, got {:?}", o),
                }
            },
            Token::Ident(_) => {
                let n = self.parse_ident();
                if *self.peek() == Token::ColonColon {
                    self.next();
                    let f = self.parse_ident();
                    let schema = self.lookup_qualified_schema(&n, &f);
                    ParsedExpr { expr: Expr::Qualified(n, f), schema, alias: None }
                } else {
                    let schema = self.lookup_schema(&n);
                    ParsedExpr { expr: Expr::Name(n), schema, alias: None }
                }
            },
            Token::LParen => { self.next(); let e = self.parse_pipe_expr(); self.expect(&Token::RParen); e },
            other => panic!("Unexpected token in atom: {:?}", other),
        };
        if *self.peek() == Token::As && matches!(self.tokens.get(self.pos + 1), Some(Token::Ident(_))) {
            self.next();
            parsed.alias = Some(self.parse_ident());
        }
        parsed
    }

    fn parse_join_arg(&mut self) -> ParsedExpr {
        let mut expr = self.parse_atom();
        while *self.peek() == Token::Pipe { self.next(); expr = self.parse_pipe_op(expr); }
        expr
    }

    fn parse_pipe_op(&mut self, lhs: ParsedExpr) -> ParsedExpr {
        match self.peek().clone() {
            Token::Key | Token::Map => {
                self.next();
                self.set_unary_env(&lhs.schema);
                let (projection, schema) = self.parse_projection();
                self.clear_scalar_env();
                ParsedExpr { expr: Expr::Map(Box::new(lhs.expr), projection), schema, alias: lhs.alias }
            },
            Token::Join => {
                self.next();
                self.expect(&Token::LParen);
                let rhs = self.parse_join_arg();
                self.expect(&Token::Comma);
                self.set_join_env(&lhs, &rhs);
                let (projection, schema) = self.parse_projection();
                self.clear_scalar_env();
                self.expect(&Token::RParen);
                ParsedExpr {
                    expr: Expr::Join(Box::new(lhs.expr), Box::new(rhs.expr), projection),
                    schema,
                    alias: None,
                }
            },
            Token::Min => {
                self.next();
                ParsedExpr { expr: Expr::Reduce(Box::new(lhs.expr), Reducer::Min), schema: lhs.schema, alias: lhs.alias }
            },
            Token::Distinct => {
                self.next();
                let schema = lhs.schema.replace_value_with(Vec::new(), &[]);
                ParsedExpr { expr: Expr::Reduce(Box::new(lhs.expr), Reducer::Distinct), schema, alias: lhs.alias }
            },
            Token::Count => {
                self.next();
                let schema = lhs.schema.replace_value_with(vec![project(Term::Var(1), 0)], &["count"]);
                ParsedExpr { expr: Expr::Reduce(Box::new(lhs.expr), Reducer::Count), schema, alias: lhs.alias }
            },
            Token::Collect => {
                self.next();
                let schema = lhs.schema.replace_value_with(vec![Term::Var(1)], &["values"]);
                ParsedExpr { expr: Expr::Reduce(Box::new(lhs.expr), Reducer::Collect), schema, alias: lhs.alias }
            },
            Token::FlatMap => {
                self.next();
                self.expect(&Token::LParen);
                self.set_unary_env(&lhs.schema);
                let list = self.parse_term();
                self.clear_scalar_env();
                self.expect(&Token::RParen);
                let mut schema = lhs.schema.replace_value_with(
                    vec![project(Term::Var(1), 0), project(Term::Var(1), 1)],
                    &["position", "item"],
                );
                schema.known = true;
                ParsedExpr { expr: Expr::FlatMap(Box::new(lhs.expr), list), schema, alias: lhs.alias }
            },
            Token::Arrange => {
                self.next();
                ParsedExpr { expr: Expr::Arrange(Box::new(lhs.expr)), schema: lhs.schema, alias: lhs.alias }
            },
            Token::Negate => {
                self.next();
                ParsedExpr { expr: Expr::Negate(Box::new(lhs.expr)), schema: lhs.schema, alias: lhs.alias }
            },
            Token::Filter => {
                self.next();
                self.expect(&Token::LParen);
                self.set_unary_env(&lhs.schema);
                let condition = self.parse_term();
                self.clear_scalar_env();
                self.expect(&Token::RParen);
                ParsedExpr { expr: Expr::Filter(Box::new(lhs.expr), condition), schema: lhs.schema, alias: lhs.alias }
            },
            Token::EnterAt => {
                self.next();
                self.expect(&Token::LParen);
                self.set_unary_env(&lhs.schema);
                let function = self.parse_term();
                self.clear_scalar_env();
                self.expect(&Token::RParen);
                ParsedExpr { expr: Expr::EnterAt(Box::new(lhs.expr), function), schema: lhs.schema, alias: lhs.alias }
            },
            Token::LiftIter => {
                self.next();
                let mut schema = lhs.schema.clone();
                let iter = project(Term::Var(1), schema.val.len());
                schema.val.push(iter.clone());
                insert_field(&mut schema.fields, "iteration".to_string(), iter);
                ParsedExpr { expr: Expr::LiftIter(Box::new(lhs.expr)), schema, alias: lhs.alias }
            },
            Token::Inspect => {
                self.next(); self.expect(&Token::LParen); let l = self.parse_ident(); self.expect(&Token::RParen);
                ParsedExpr { expr: Expr::Inspect(Box::new(lhs.expr), l), schema: lhs.schema, alias: lhs.alias }
            },
            Token::As => {
                self.next();
                let mut pos = self.pos;
                let decl = parse_schema_decl_at(&self.tokens, &mut pos);
                self.pos = pos;
                let schema = lhs.schema.relabel(&decl, "pipeline");
                ParsedExpr { expr: lhs.expr, schema, alias: lhs.alias }
            },
            other => panic!("Expected pipe operator, got {:?}", other),
        }
    }

    fn set_unary_env(&mut self, schema: &Schema) {
        self.fields = schema.fields.iter().map(|(name, term)| (name.clone(), Some(term.clone()))).collect();
        self.qualified_fields.clear();
    }

    fn add_unqualified(&mut self, name: &str, term: Term) {
        match self.fields.entry(name.to_string()) {
            std::collections::hash_map::Entry::Vacant(entry) => { entry.insert(Some(term)); },
            std::collections::hash_map::Entry::Occupied(mut entry) => { entry.insert(None); },
        }
    }

    fn set_join_env(&mut self, lhs: &ParsedExpr, rhs: &ParsedExpr) {
        self.fields.clear();
        self.qualified_fields.clear();
        let left = lhs.schema.for_join(1);
        let right = rhs.schema.for_join(2);
        for (name, term) in left.fields.iter().chain(right.fields.iter()) {
            self.add_unqualified(name, term.clone());
        }
        if let Some(alias) = &lhs.alias {
            for (name, term) in &left.fields {
                self.qualified_fields.insert((alias.clone(), name.clone()), term.clone());
            }
        }
        if let Some(alias) = &rhs.alias {
            for (name, term) in &right.fields {
                self.qualified_fields.insert((alias.clone(), name.clone()), term.clone());
            }
        }
    }

    fn clear_scalar_env(&mut self) {
        self.fields.clear();
        self.qualified_fields.clear();
    }

    fn parse_projection(&mut self) -> (Projection, Schema) {
        self.expect(&Token::LParen);
        self.parse_projection_inner()
    }

    // A projection `(k1, k2 ; v1, v2)` builds `key = tuple(k1, k2)` and
    // `val = tuple(v1, v2)`. A bare `$n` field splices the whole input row's
    // fields (`Spread`), matching the flat-row concatenation of the original
    // `[i64]` model; any other field is one (possibly nested) element.
    fn parse_projection_inner(&mut self) -> (Projection, Schema) {
        let key = self.parse_field_list_until(&[Token::Semi, Token::RParen]);
        let val = if *self.peek() == Token::Semi {
            self.next();
            self.parse_field_list_until(&[Token::RParen])
        } else {
            vec![]
        };
        self.expect(&Token::RParen);
        let key_names = key.iter().map(|(_, name)| name.clone()).collect();
        let val_names = val.iter().map(|(_, name)| name.clone()).collect();
        let schema = Schema::projected(key_names, val_names);
        let projection = Projection {
            key: Term::Tuple(key.into_iter().map(|(term, _)| term).collect()),
            val: Term::Tuple(val.into_iter().map(|(term, _)| term).collect()),
        };
        (projection, schema)
    }

    /// Parse a comma-separated list of projection fields up to (not consuming)
    /// any token in `terminators`.
    fn parse_field_list_until(&mut self, terminators: &[Token]) -> Vec<(Term, Option<String>)> {
        if terminators.contains(self.peek()) { return vec![]; }
        let mut fields = vec![self.parse_proj_field()];
        while *self.peek() == Token::Comma { self.next(); fields.push(self.parse_proj_field()); }
        fields
    }

    /// A single projection field. A bare `$n` (no index) splices.
    fn parse_proj_field(&mut self) -> (Term, Option<String>) {
        if *self.peek() == Token::Dollar
            && matches!(self.tokens.get(self.pos + 1), Some(Token::Int(_)))
            && self.tokens.get(self.pos + 2) != Some(&Token::LBracket)
        {
            self.next();
            let n = match self.next() { Token::Int(n) => n as usize, o => panic!("Expected int, got {:?}", o) };
            return (Term::Spread(Box::new(Term::Var(n))), None);
        }
        let start = self.pos;
        let term = self.parse_term();
        let name = match &self.tokens[start..self.pos] {
            [Token::Ident(name)] => Some(name.clone()),
            [Token::Ident(_), Token::Dot, Token::Ident(name)] => Some(name.clone()),
            [Token::Count] => Some("count".to_string()),
            [Token::Ident(_), Token::Dot, Token::Count] => Some("count".to_string()),
            _ => None,
        };
        (term, name)
    }

    // ---- General scalar term grammar (shared shape with applicative.rs). ----

    fn parse_term(&mut self) -> Term { self.parse_logic() }

    fn parse_logic(&mut self) -> Term {
        let mut left = self.parse_cmp();
        while *self.peek() == Token::AndAnd {
            self.next();
            left = Term::Binary(BinOp::And, Box::new(left), Box::new(self.parse_cmp()));
        }
        left
    }

    fn parse_cmp(&mut self) -> Term {
        let left = self.parse_add();
        let op = match self.peek() {
            Token::EqEq => BinOp::Eq, Token::NotEq => BinOp::Ne,
            Token::Lt => BinOp::Lt, Token::LtEq => BinOp::Le,
            Token::Gt => BinOp::Gt, Token::GtEq => BinOp::Ge,
            _ => return left,
        };
        self.next();
        Term::Binary(op, Box::new(left), Box::new(self.parse_add()))
    }

    fn parse_add(&mut self) -> Term {
        let mut left = self.parse_mul();
        loop {
            let op = match self.peek() { Token::Plus => BinOp::Add, Token::Minus => BinOp::Sub, _ => break };
            self.next();
            left = Term::Binary(op, Box::new(left), Box::new(self.parse_mul()));
        }
        left
    }

    fn parse_mul(&mut self) -> Term {
        let mut left = self.parse_unary();
        while *self.peek() == Token::Star {
            self.next();
            left = Term::Binary(BinOp::Mul, Box::new(left), Box::new(self.parse_unary()));
        }
        left
    }

    fn parse_unary(&mut self) -> Term {
        if *self.peek() == Token::Minus { self.next(); return Term::Unary(UnOp::Neg, Box::new(self.parse_unary())); }
        self.parse_primary_term()
    }

    fn parse_primary_term(&mut self) -> Term {
        let mut base = match self.peek().clone() {
            Token::Dollar => {
                self.next();
                let n = match self.next() { Token::Int(n) => n as usize, o => panic!("Expected int after $, got {:?}", o) };
                Term::Var(n)
            }
            Token::Caret => {
                self.next();
                let k = match self.next() { Token::Int(k) => k as usize, o => panic!("Expected int after ^, got {:?}", o) };
                Term::Bound(k)
            }
            Token::Int(n) => { self.next(); Term::Int(n) }
            Token::Count if self.fields.contains_key("count") => {
                self.next();
                match self.fields.get("count") {
                    Some(Some(term)) => term.clone(),
                    Some(None) => panic!("ambiguous field `count` in join; qualify it with a relation alias"),
                    None => unreachable!(),
                }
            }
            Token::Minus => { self.next(); Term::Unary(UnOp::Neg, Box::new(self.parse_unary())) }
            Token::LParen => { self.next(); let t = self.parse_term(); self.expect(&Token::RParen); t }
            Token::Case => self.parse_pattern_case(),
            Token::Fold => self.parse_fold(),
            Token::Ident(name) => {
                self.next();
                if *self.peek() == Token::Dot {
                    self.next();
                    let field = self.parse_field_ident();
                    self.qualified_fields.get(&(name.clone(), field.clone())).cloned()
                        .unwrap_or_else(|| panic!("unknown qualified field `{name}.{field}` in this join"))
                } else if *self.peek() == Token::LParen {
                    if let Some(&(tag, arity)) = self.cons.get(&name) {
                        // Named constructor: `Name(a, b)` => inject(tag, tuple(a, b)).
                        let args = self.parse_args();
                        assert_eq!(args.len(), arity, "constructor `{}` expects {} args, got {}", name, arity, args.len());
                        Term::Inject(Box::new(Term::Int(tag)), Box::new(Term::Tuple(args)))
                    } else {
                        self.parse_builtin(&name)
                    }
                } else {
                    self.resolve_binder(&name)
                        .or_else(|| match self.fields.get(&name) {
                            Some(Some(term)) => Some(term.clone()),
                            Some(None) => panic!("ambiguous field `{name}` in join; qualify it with a relation alias"),
                            None => None,
                        })
                        .unwrap_or_else(|| panic!("unknown name in term: `{}` (not a field, binder, or builtin)", name))
                }
            }
            other => panic!("Unexpected token in term: {:?}", other),
        };
        // Postfix field projection: `base[i]` on any primary ($n, a binder, a
        // parenthesized term, …), chaining `base[i][j]`.
        while *self.peek() == Token::LBracket {
            self.next();
            let i = match self.next() { Token::Int(i) => i as usize, o => panic!("Expected int index, got {:?}", o) };
            self.expect(&Token::RBracket);
            base = Term::Proj(Box::new(base), i);
        }
        base
    }

    /// `fold(list, init, step)` retains the positional form (`^0` = item,
    /// `^1` = accumulator). `fold(list, init, (acc, item) => step)` gives those
    /// two stack slots stable source names without changing the IR.
    fn parse_fold(&mut self) -> Term {
        self.expect(&Token::Fold);
        self.expect(&Token::LParen);
        let list = Box::new(self.parse_term());
        self.expect(&Token::Comma);
        let init = Box::new(self.parse_term());
        self.expect(&Token::Comma);
        let named = if *self.peek() == Token::LParen
            && matches!(self.tokens.get(self.pos + 1), Some(Token::Ident(_)))
            && self.tokens.get(self.pos + 2) == Some(&Token::Comma)
            && matches!(self.tokens.get(self.pos + 3), Some(Token::Ident(_)))
            && self.tokens.get(self.pos + 4) == Some(&Token::RParen)
            && self.tokens.get(self.pos + 5) == Some(&Token::FatArrow)
        {
            self.next();
            let acc = self.parse_ident();
            self.expect(&Token::Comma);
            let item = self.parse_ident();
            self.expect(&Token::RParen);
            self.expect(&Token::FatArrow);
            Some((acc, item))
        } else {
            None
        };
        let old_depth = self.depth;
        self.depth += 2;                       // accumulator, item
        if let Some((acc, item)) = &named {
            self.binders.push((acc.clone(), old_depth + 1, None));
            self.binders.push((item.clone(), old_depth + 2, None));
        }
        let step = Box::new(self.parse_term());
        if named.is_some() {
            self.binders.pop();
            self.binders.pop();
        }
        self.depth = old_depth;
        self.expect(&Token::RParen);
        Term::Fold { list, init, step }
    }

    /// `case scrut { Ctor(a, b) => arm, …, _ => default }` — pattern match on a
    /// declared constructor, binding its payload fields by name in the arm.
    fn parse_pattern_case(&mut self) -> Term {
        self.expect(&Token::Case);
        let scrutinee = Box::new(self.parse_term());
        self.expect(&Token::LBrace);
        let mut tagged: Vec<(i64, Term)> = Vec::new();
        let mut default: Option<Box<Term>> = None;
        while *self.peek() != Token::RBrace {
            let name = self.parse_ident();
            if name == "_" {
                self.expect(&Token::FatArrow);
                default = Some(Box::new(self.parse_term()));
            } else {
                let (tag, arity) = *self.cons.get(&name)
                    .unwrap_or_else(|| panic!("unknown constructor in pattern: `{}`", name));
                self.expect(&Token::LParen);
                let mut names = Vec::new();
                if *self.peek() != Token::RParen {
                    names.push(self.parse_ident());
                    while *self.peek() == Token::Comma { self.next(); names.push(self.parse_ident()); }
                }
                self.expect(&Token::RParen);
                assert_eq!(names.len(), arity, "pattern `{}` expects {} binders, got {}", name, arity, names.len());
                self.expect(&Token::FatArrow);
                // The matched arm binds the payload; its fields are named.
                self.depth += 1;
                let level = self.depth;
                for (i, n) in names.iter().enumerate() { self.binders.push((n.clone(), level, Some(i))); }
                let arm = self.parse_term();
                for _ in 0..names.len() { self.binders.pop(); }
                self.depth -= 1;
                tagged.push((tag, arm));
            }
            if *self.peek() == Token::Comma { self.next(); }
        }
        self.expect(&Token::RBrace);
        // `Case` indexes arms by tag; fill any gaps with the default (which must
        // exist if the matched tags aren't contiguous from 0).
        let max_tag = tagged.iter().map(|(t, _)| *t).max().unwrap_or(-1);
        let mut arms: Vec<Term> = Vec::new();
        for t in 0..=max_tag {
            match tagged.iter().find(|(tt, _)| *tt == t) {
                Some((_, arm)) => arms.push(arm.clone()),
                None => match &default {
                    Some(d) => arms.push((**d).clone()),
                    None => panic!("case has no arm for tag {} and no `_` default", t),
                },
            }
        }
        Term::Case { scrutinee, arms, default }
    }

    /// Parse the argument list `( t , t , ... )` of a builtin call.
    fn parse_args(&mut self) -> Vec<Term> {
        self.expect(&Token::LParen);
        let mut args = Vec::new();
        if *self.peek() != Token::RParen {
            args.push(self.parse_term());
            while *self.peek() == Token::Comma { self.next(); args.push(self.parse_term()); }
        }
        self.expect(&Token::RParen);
        args
    }

    /// Function-call style ADT operators: `tuple`, `list`, `inject`, `case`,
    /// `fold`, `proj`, `len`, `istag`, `not`, `or`, `if`.
    fn parse_builtin(&mut self, name: &str) -> Term {
        let mut args = self.parse_args();
        super::build_builtin(name, &mut args)
    }
}

pub fn parse(input: &str) -> Vec<Stmt> { let tokens = tokenize(input); let mut p = Parser::new(tokens); p.parse_program() }

/// Parse a single scalar [`Term`] from a string — the same expression language
/// used in `filter`/`map`/`flatmap` arguments. A *closed* term (no `$n` input
/// references) evaluates to a constant [`crate::ir::Value`], which is how the
/// server accepts structured (ADT) values on input.
pub fn parse_term(input: &str) -> Term { let tokens = tokenize(input); let mut p = Parser::new(tokens); p.parse_term() }
