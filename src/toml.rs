//! A parser for the subset of TOML 1.0 used by the configuration file: tables,
//! single-line strings, decimal integers, floats, booleans, arrays and inline
//! tables. What it accepts means the same as in TOML; the rest is an error.

use std::collections::HashMap;
use std::fmt;

#[cfg(test)]
mod tests;

/// Deepest allowed nesting of tables and arrays, which bounds the recursion
/// when parsing, cloning and dropping a document.
const MAX_DEPTH: usize = 128;

/// A place in the input, both 1-based. The column counts characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pos {
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub pos: Pos,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Pos { line, column } = self.pos;
        write!(f, "line {line}, column {column}: {}", self.message)
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone)]
pub struct Value {
    pub pos: Pos,
    pub data: Data,
}

#[derive(Debug, Clone)]
pub enum Data {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Array(Vec<Value>),
    Table(Table),
}

/// How a table came to be, which decides what may still be added to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A parent in a header such as `[parent.child]`.
    Implicit,
    /// Named by its own header, or the root.
    Header,
    /// Created by a dotted key.
    Dotted,
    /// Written as `{ ... }`; closed for good.
    Inline,
}

/// Keys and values in the order they appear in the document.
#[derive(Clone)]
pub struct Table {
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    origin: Origin,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub key: String,
    /// Where the key is written.
    pub pos: Pos,
    pub value: Value,
}

impl Table {
    fn new(origin: Origin) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            origin,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.index.get(key).map(|&i| &self.entries[i].value)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Appends an entry whose key is not yet present and returns its index.
    fn push(&mut self, key: &Key, value: Value) -> usize {
        let i = self.entries.len();
        self.index.insert(key.name.clone(), i);
        self.entries.push(Entry {
            key: key.name.clone(),
            pos: key.pos,
            value,
        });
        i
    }

    /// Follows the parents of a key, creating missing tables. A header may
    /// pass through any table but an inline one; a dotted key only through
    /// tables made by dotted keys.
    fn descend(&mut self, parents: &[Key], dotted: bool) -> Result<&mut Table, Error> {
        let mut table = self;
        for key in parents {
            let i = match table.index.get(&key.name) {
                Some(&i) => i,
                None => {
                    let origin = if dotted {
                        Origin::Dotted
                    } else {
                        Origin::Implicit
                    };
                    let data = Data::Table(Table::new(origin));
                    table.push(key, Value { pos: key.pos, data })
                }
            };
            table = match &mut table.entries[i].value.data {
                Data::Table(t)
                    if t.origin == Origin::Dotted || (!dotted && t.origin != Origin::Inline) =>
                {
                    t
                }
                _ => return error(key.pos, format!("cannot extend key {:?}", key.name)),
            };
        }
        Ok(table)
    }

    /// Stores `value` under a possibly dotted key.
    fn insert(&mut self, path: &[Key], value: Value) -> Result<(), Error> {
        let Some((last, parents)) = path.split_last() else {
            return error(value.pos, "expected a key");
        };
        let table = self.descend(parents, true)?;
        if table.index.contains_key(&last.name) {
            return error(last.pos, format!("duplicate key {:?}", last.name));
        }
        table.push(last, value);
        Ok(())
    }

    /// Opens the table named by the header `[path]`, which is at `pos`.
    fn open(&mut self, path: &[Key], pos: Pos) -> Result<&mut Table, Error> {
        let Some((last, parents)) = path.split_last() else {
            return error(pos, "expected a key");
        };
        let table = self.descend(parents, false)?;
        let i = match table.index.get(&last.name) {
            Some(&i) => i,
            None => {
                let data = Data::Table(Table::new(Origin::Implicit));
                table.push(last, Value { pos, data })
            }
        };
        let value = &mut table.entries[i].value;
        match &mut value.data {
            Data::Table(t) if t.origin == Origin::Implicit => {
                t.origin = Origin::Header;
                value.pos = pos;
                Ok(t)
            }
            _ => error(last.pos, format!("{:?} is already defined", last.name)),
        }
    }
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.entries.iter().map(|e| (&e.key, &e.value)))
            .finish()
    }
}

/// One part of a possibly dotted key.
struct Key {
    name: String,
    pos: Pos,
}

pub fn parse(input: &str) -> Result<Table, Error> {
    let mut parser = Parser {
        src: input.strip_prefix('\u{feff}').unwrap_or(input),
        at: 0,
        pos: Pos { line: 1, column: 1 },
    };
    parser.document()
}

fn error<T>(pos: Pos, message: impl Into<String>) -> Result<T, Error> {
    Err(Error {
        pos,
        message: message.into(),
    })
}

fn check_depth(depth: usize, pos: Pos) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return error(pos, "nesting is too deep");
    }
    Ok(())
}

fn is_bare_key(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Control characters that may not appear literally in strings or comments.
fn is_forbidden(c: char) -> bool {
    c != '\t' && c.is_ascii_control()
}

struct Parser<'a> {
    src: &'a str,
    /// Byte offset of the next character; always on a character boundary.
    at: usize,
    pos: Pos,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        if c == '\n' {
            self.pos.line = self.pos.line.saturating_add(1);
            self.pos.column = 1;
        } else {
            self.pos.column = self.pos.column.saturating_add(1);
        }
        Some(c)
    }

    fn eat(&mut self, want: char) -> bool {
        let found = self.peek() == Some(want);
        if found {
            self.bump();
        }
        found
    }

    fn expect(&mut self, want: char) -> Result<(), Error> {
        if self.eat(want) {
            Ok(())
        } else {
            error(self.pos, format!("expected {want:?}"))
        }
    }

    fn take_while(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let start = self.at;
        while self.peek().is_some_and(&keep) {
            self.bump();
        }
        &self.src[start..self.at]
    }

    fn skip_space(&mut self) {
        self.take_while(|c| c == ' ' || c == '\t');
    }

    /// Consumes LF or CRLF.
    fn newline(&mut self) -> bool {
        if self.rest().starts_with("\r\n") {
            self.bump();
        }
        self.eat('\n')
    }

    fn comment(&mut self) -> Result<(), Error> {
        if !self.eat('#') {
            return Ok(());
        }
        self.take_while(|c| !is_forbidden(c));
        if self.peek().is_none_or(|c| c == '\n') || self.rest().starts_with("\r\n") {
            Ok(())
        } else {
            error(self.pos, "control character in comment")
        }
    }

    /// Skips whitespace, comments and newlines.
    fn skip_blank(&mut self) -> Result<(), Error> {
        loop {
            self.skip_space();
            self.comment()?;
            if !self.newline() {
                return Ok(());
            }
        }
    }

    fn end_of_line(&mut self) -> Result<(), Error> {
        self.skip_space();
        self.comment()?;
        if self.newline() || self.peek().is_none() {
            Ok(())
        } else {
            error(self.pos, "expected the end of the line")
        }
    }

    fn document(&mut self) -> Result<Table, Error> {
        let mut root = Table::new(Origin::Header);
        self.section(&mut root, 0)?;
        while self.peek().is_some() {
            let pos = self.pos;
            if self.rest().starts_with("[[") {
                return error(pos, "arrays of tables are not supported");
            }
            self.expect('[')?;
            let path = self.key_path()?;
            self.expect(']')?;
            self.end_of_line()?;
            self.section(root.open(&path, pos)?, path.len())?;
        }
        Ok(root)
    }

    /// Reads key/value lines into `table` up to the next header or the end.
    fn section(&mut self, table: &mut Table, depth: usize) -> Result<(), Error> {
        loop {
            self.skip_blank()?;
            if matches!(self.peek(), None | Some('[')) {
                return Ok(());
            }
            self.key_value(table, depth)?;
            self.end_of_line()?;
        }
    }

    fn key_value(&mut self, table: &mut Table, depth: usize) -> Result<(), Error> {
        let path = self.key_path()?;
        self.expect('=')?;
        self.skip_space();
        // Each dotted part is one more table around the value.
        let depth = depth + path.len().saturating_sub(1);
        check_depth(depth, self.pos)?;
        let value = self.value(depth)?;
        table.insert(&path, value)
    }

    /// Reads `a.b."c"` and the whitespace around it.
    fn key_path(&mut self) -> Result<Vec<Key>, Error> {
        let mut path = Vec::new();
        loop {
            self.skip_space();
            let pos = self.pos;
            check_depth(path.len() + 1, pos)?;
            let name = match self.peek() {
                Some(q @ ('"' | '\'')) => self.string(q)?,
                _ => match self.take_while(is_bare_key) {
                    "" => return error(pos, "expected a key"),
                    name => name.to_string(),
                },
            };
            path.push(Key { name, pos });
            self.skip_space();
            if !self.eat('.') {
                return Ok(path);
            }
        }
    }

    /// Reads a value that is inside `depth` tables and arrays below the root.
    fn value(&mut self, depth: usize) -> Result<Value, Error> {
        let pos = self.pos;
        let data = match self.peek() {
            Some(q @ ('"' | '\'')) => Data::String(self.string(q)?),
            Some('[') => self.array(depth + 1)?,
            Some('{') => self.inline_table(depth + 1)?,
            _ => self.scalar()?,
        };
        Ok(Value { pos, data })
    }

    fn array(&mut self, depth: usize) -> Result<Data, Error> {
        check_depth(depth, self.pos)?;
        self.expect('[')?;
        let mut items = Vec::new();
        loop {
            self.skip_blank()?;
            if self.eat(']') {
                break;
            }
            items.push(self.value(depth)?);
            self.skip_blank()?;
            if !self.eat(',') {
                if !self.eat(']') {
                    return error(self.pos, "expected ',' or ']'");
                }
                break;
            }
        }
        Ok(Data::Array(items))
    }

    fn inline_table(&mut self, depth: usize) -> Result<Data, Error> {
        check_depth(depth, self.pos)?;
        self.expect('{')?;
        let mut table = Table::new(Origin::Inline);
        self.skip_space();
        if !self.eat('}') {
            loop {
                self.key_value(&mut table, depth)?;
                self.skip_space();
                if self.eat('}') {
                    break;
                }
                if !self.eat(',') {
                    return error(self.pos, "expected ',' or '}'");
                }
            }
        }
        Ok(Data::Table(table))
    }

    /// Reads a basic or literal string, starting at its `quote`.
    fn string(&mut self, quote: char) -> Result<String, Error> {
        let start = self.pos;
        let triple = if quote == '"' { "\"\"\"" } else { "'''" };
        if self.rest().starts_with(triple) {
            return error(start, "multi-line strings are not supported");
        }
        self.bump();
        let mut out = String::new();
        loop {
            let pos = self.pos;
            if self.newline() {
                return error(start, "unterminated string");
            }
            match self.bump() {
                None => return error(start, "unterminated string"),
                Some(c) if c == quote => return Ok(out),
                Some('\\') if quote == '"' => out.push(self.escape(pos)?),
                Some(c) if is_forbidden(c) => return error(pos, "control character in string"),
                Some(c) => out.push(c),
            }
        }
    }

    /// Reads what follows a backslash, which is at `pos`.
    fn escape(&mut self, pos: Pos) -> Result<char, Error> {
        let digits = match self.bump() {
            Some('b') => return Ok('\u{8}'),
            Some('t') => return Ok('\t'),
            Some('n') => return Ok('\n'),
            Some('f') => return Ok('\u{c}'),
            Some('r') => return Ok('\r'),
            Some(c @ ('"' | '\\')) => return Ok(c),
            Some('u') => 4,
            Some('U') => 8,
            _ => return error(pos, "invalid escape"),
        };
        let mut code = 0;
        for _ in 0..digits {
            let Some(digit) = self.bump().and_then(|c| c.to_digit(16)) else {
                return error(pos, "invalid unicode escape");
            };
            code = code * 16 + digit;
        }
        match char::from_u32(code) {
            Some(c) => Ok(c),
            None => error(pos, "escape is not a unicode scalar value"),
        }
    }

    /// Reads a boolean or a number.
    fn scalar(&mut self) -> Result<Data, Error> {
        let pos = self.pos;
        let token = self.take_while(|c| is_bare_key(c) || matches!(c, '+' | '.' | ':'));
        match token {
            "" => error(pos, "expected a value"),
            "true" => Ok(Data::Boolean(true)),
            "false" => Ok(Data::Boolean(false)),
            _ => number(token).or_else(|message| error(pos, message)),
        }
    }
}

/// Length of the digits at the start of `s`, where single underscores may
/// separate them. `None` without a digit or with a misplaced underscore.
fn digit_run(s: &str) -> Option<usize> {
    let mut after_digit = false;
    let mut len = 0;
    for c in s.chars() {
        if c.is_ascii_digit() {
            after_digit = true;
        } else if c == '_' && after_digit {
            after_digit = false;
        } else {
            break;
        }
        len += 1;
    }
    after_digit.then_some(len)
}

fn number(token: &str) -> Result<Data, &'static str> {
    const INVALID: &str = "invalid value";
    let unsigned = token.strip_prefix(['+', '-']).unwrap_or(token);
    if matches!(unsigned, "inf" | "nan") {
        return Err("inf and nan are not supported");
    }
    if ["0x", "0o", "0b"].iter().any(|p| token.starts_with(p)) {
        return Err("hexadecimal, octal and binary integers are not supported");
    }
    // A date starts like `1979-`, a time like `07:`.
    let digits = token.bytes().take_while(u8::is_ascii_digit).count();
    if matches!(
        (digits, token.as_bytes().get(digits)),
        (4, Some(b'-')) | (2, Some(b':'))
    ) {
        return Err("dates and times are not supported");
    }

    let len = digit_run(unsigned).ok_or(INVALID)?;
    if len > 1 && unsigned.starts_with('0') {
        return Err("leading zeros are not allowed");
    }
    let mut rest = &unsigned[len..];
    let integer = rest.is_empty();
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = &fraction[digit_run(fraction).ok_or(INVALID)?..];
    }
    if let Some(exponent) = rest.strip_prefix(['e', 'E']) {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        rest = &exponent[digit_run(exponent).ok_or(INVALID)?..];
    }
    if !rest.is_empty() {
        return Err(INVALID);
    }
    let clean = token.replace('_', "");
    if integer {
        return clean
            .parse()
            .map(Data::Integer)
            .map_err(|_| "integer is out of range");
    }
    match clean.parse::<f64>() {
        Ok(x) if x.is_finite() => Ok(Data::Float(x)),
        _ => Err("float is out of range"),
    }
}
