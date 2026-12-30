//! Turns source text into tokens.

#[derive(Debug, Clone)]
pub struct Error {
    pub pos: usize,
    pub msg: String,
}

pub fn err<T>(pos: usize, msg: impl Into<String>) -> Result<T, Error> {
    Err(Error { pos, msg: msg.into() })
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Lit(String),
    /// A range of the source that holds an interpolated expression.
    Code(usize, usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Int(i64),
    /// One that only fits in a `u64`.
    Big(u64),
    Float(f64),
    Str(Vec<Part>),
    Var(String),
    Id(String),
    Sym(&'static str),
    Eof,
}

// Longest first, so that `===` is not read as `==` and `=`.
const SYMBOLS: &[&str] = &[
    "...", "?->", "===", "!==", "+%=", "-%=", "*%=", "+%", "-%", "*%", "<<", "=>", "->", "::", "==", "!=", "<=", ">=", "&&", "||", "??", "++", "--", "+=", "-=", "*=", "/=",
    "%=", ".=", "|=", "&=", "^=", "+", "-", "*", "/", "%", ".", "=", "<", ">", "!", "?", ":", ";", ",", "(", ")", "[", "]", "{", "}", "&", "|", "^", "~", "\\",
];

fn whole(v: u64) -> Tok {
    i64::try_from(v).map_or(Tok::Big(v), Tok::Int)
}

fn ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn ident_end(b: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    i
}

pub fn lex(src: &str, start: usize, end: usize) -> Result<Vec<(Tok, usize)>, Error> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = start;
    'next: while i < end {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let rest = &b[i..end];
        if c == b'#' || rest.starts_with(b"//") {
            while i < end && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if rest.starts_with(b"/*") {
            let open = i;
            i += 2;
            while !b[i..end].starts_with(b"*/") {
                if i >= end {
                    return err(open, "this comment is never closed");
                }
                i += 1;
            }
            i += 2;
            continue;
        }
        if rest.starts_with(b"<?php") {
            return err(i, "leave out `<?php`: a file holds only code");
        }
        let at = i;
        if c == b'$' {
            if i + 1 >= end || !ident_start(b[i + 1]) {
                return err(i, "expected a variable name after `$`");
            }
            i = ident_end(b, i + 1, end);
            out.push((Tok::Var(src[at + 1..i].to_string()), at));
        } else if ident_start(c) || c == b'\\' && rest.get(1).is_some_and(|c| ident_start(*c)) {
            // `Geo\area` and `\area` are one name.
            i = ident_end(b, i + 1, end);
            while i + 1 < end && b[i] == b'\\' && ident_start(b[i + 1]) {
                i = ident_end(b, i + 1, end);
            }
            out.push((Tok::Id(src[at..i].to_string()), at));
        } else if c.is_ascii_digit() {
            let digits = |mut i: usize| {
                while i < end && (b[i].is_ascii_digit() || b[i] == b'_') {
                    i += 1;
                }
                i
            };
            let base = match (c, rest.get(1).map(|c| c | 32)) {
                (b'0', Some(b'x')) => 16,
                (b'0', Some(b'b')) => 2,
                _ => 10,
            };
            if base != 10 {
                i = ident_end(b, i + 2, end);
                match u64::from_str_radix(&src[at + 2..i].replace('_', ""), base) {
                    Ok(v) => out.push((whole(v), at)),
                    Err(_) => return err(at, "this is not a number that fits in 64 bits"),
                }
                continue;
            }
            i = digits(i);
            let mut float = false;
            if i + 1 < end && b[i] == b'.' && b[i + 1].is_ascii_digit() {
                float = true;
                i = digits(i + 1);
            }
            if i < end && (b[i] | 32) == b'e' {
                let sign = (i + 1 < end && (b[i + 1] == b'-' || b[i + 1] == b'+')) as usize;
                if i + 1 + sign < end && b[i + 1 + sign].is_ascii_digit() {
                    float = true;
                    i = digits(i + 1 + sign);
                }
            }
            let text = src[at..i].replace('_', "");
            if float {
                let v: f64 = text.parse().unwrap();
                if !v.is_finite() {
                    return err(at, "this number is too large for a float");
                }
                out.push((Tok::Float(v), at));
            } else {
                match text.parse() {
                    Ok(v) => out.push((whole(v), at)),
                    Err(_) => return err(at, "this number does not fit in 64 bits"),
                }
            }
        } else if c == b'\'' || c == b'"' {
            let (parts, next) = string(src, i, end)?;
            i = next;
            out.push((Tok::Str(parts), at));
        } else {
            for s in SYMBOLS {
                if rest.starts_with(s.as_bytes()) {
                    out.push((Tok::Sym(s), at));
                    i += s.len();
                    continue 'next;
                }
            }
            return err(i, format!("unexpected character `{}`", src[i..].chars().next().unwrap()));
        }
    }
    out.push((Tok::Eof, end));
    Ok(out)
}

fn string(src: &str, open: usize, end: usize) -> Result<(Vec<Part>, usize), Error> {
    let b = src.as_bytes();
    let quote = b[open];
    let mut parts = Vec::new();
    let mut lit: Vec<u8> = Vec::new();
    let mut i = open + 1;
    let flush = |lit: &mut Vec<u8>, parts: &mut Vec<Part>| {
        if !lit.is_empty() {
            parts.push(Part::Lit(String::from_utf8(std::mem::take(lit)).unwrap()));
        }
    };
    loop {
        if i >= end {
            return err(open, "this string is never closed");
        }
        let c = b[i];
        let next = if i + 1 < end { b[i + 1] } else { 0 };
        if c == quote {
            flush(&mut lit, &mut parts);
            return Ok((parts, i + 1));
        }
        if c == b'\\' {
            let escaped = match (quote, next) {
                (b'\'', b'\'') | (b'"', b'"') | (_, b'\\') => Some(next),
                (b'"', b'n') => Some(b'\n'),
                (b'"', b't') => Some(b'\t'),
                (b'"', b'r') => Some(b'\r'),
                (b'"', b'e') => Some(27),
                (b'"', b'0') => Some(0),
                (b'"', b'$') => Some(b'$'),
                _ => None,
            };
            lit.push(escaped.unwrap_or(b'\\'));
            i += 1 + escaped.is_some() as usize;
        } else if quote == b'"' && c == b'$' && ident_start(next) {
            flush(&mut lit, &mut parts);
            let mut stop = ident_end(b, i + 1, end);
            if b[stop..end].starts_with(b"->") && stop + 2 < end && ident_start(b[stop + 2]) {
                stop = ident_end(b, stop + 2, end);
            }
            if b[stop..end].starts_with(b"?->") && stop + 3 < end && ident_start(b[stop + 3]) {
                return err(i, "write `{$name?->... ?? \"...\"}` with braces to use `?->` inside a string");
            }
            if stop < end && b[stop] == b'[' {
                return err(i, "write `{$name[...]}` with braces to use an index inside a string");
            }
            parts.push(Part::Code(i, stop));
            i = stop;
        } else if quote == b'"' && c == b'{' && next == b'$' {
            flush(&mut lit, &mut parts);
            let from = i + 1;
            let mut depth = 0;
            loop {
                if i >= end {
                    return err(from - 1, "this `{` is never closed");
                }
                match b[i] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    b'\'' | b'"' => {
                        i = string(src, i, end)?.1;
                        continue;
                    }
                    _ => {}
                }
                i += 1;
                if depth == 0 {
                    break;
                }
            }
            parts.push(Part::Code(from, i - 1));
        } else {
            lit.push(c);
            i += 1;
        }
    }
}
