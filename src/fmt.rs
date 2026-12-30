//! `skein fmt`: sets the indentation, and takes out spaces at the end of lines and extra empty lines. It leaves the
//! rest as it was written. The result has to have the same tokens, or nothing is changed.

use crate::lexer::{lex, Error};

pub fn format(src: &str) -> Result<String, Error> {
    let before = lex(src, 0, src.len())?;
    let out = indent(src);
    let after = lex(&out, 0, out.len())?;
    let same = before.len() == after.len() && before.iter().zip(&after).all(|(a, b)| strip(&format!("{:?}", a.0)) == strip(&format!("{:?}", b.0)));
    Ok(if same { out } else { src.to_string() })
}
/// Without the positions that are kept inside of strings with values in them.
fn strip(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_digit()).collect()
}

fn indent(src: &str) -> String {
    let mut out = String::new();
    // For each open bracket, how far the line that it is on is indented.
    let mut open: Vec<usize> = Vec::new();
    let mut quote = None; // inside of a string or a comment that goes on over lines
    let mut done = true; // the last line ended a statement, or opened something
    let mut empty = true;
    for line in src.lines() {
        if quote.is_some() {
            let text: Vec<char> = line.chars().collect();
            let depth = open.last().map_or(0, |d| d + 1);
            scan(&text, depth, &mut quote, &mut open, &mut done);
            out += if quote.is_none() { line.trim_end() } else { line };
            out.push('\n');
            continue;
        }
        let text = line.trim();
        if text.is_empty() {
            if !empty {
                out.push('\n');
            }
            empty = true;
            continue;
        }
        let chars: Vec<char> = text.chars().collect();
        let closing = chars.iter().take_while(|c| "})]".contains(**c)).count();
        let depth = if closing > 0 {
            open.len().checked_sub(closing).map_or(0, |i| open[i])
        } else {
            let inside = open.last().map_or(0, |d| d + 1);
            let comment = text.starts_with("//") || text.starts_with("/*");
            inside + (!done && !comment && !text.starts_with('{')) as usize
        };
        out += &"    ".repeat(depth);
        scan(&chars, depth, &mut quote, &mut open, &mut done);
        out += if quote.is_some() { line.trim_start() } else { text };
        out.push('\n');
        empty = false;
    }
    let end = out.trim_end().len();
    out.truncate(end);
    out.push('\n');
    out
}

/// Follows the brackets of a line, and the strings and comments that hide them.
fn scan(line: &[char], depth: usize, quote: &mut Option<char>, open: &mut Vec<usize>, done: &mut bool) {
    let mut i = 0;
    while i < line.len() {
        let c = line[i];
        if let Some(q) = *quote {
            if q == '*' {
                if c == '*' && line.get(i + 1) == Some(&'/') {
                    *quote = None;
                    i += 1;
                }
            } else if c == '\\' {
                i += 1;
            } else if c == q {
                *quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '/' if line.get(i + 1) == Some(&'/') => return,
            '/' if line.get(i + 1) == Some(&'*') => {
                *quote = Some('*');
                i += 2;
                continue;
            }
            '"' | '\'' => {
                *quote = Some(c);
                *done = false;
            }
            '(' | '[' | '{' => {
                open.push(depth);
                *done = true;
            }
            ')' | ']' => {
                open.pop();
                *done = false;
            }
            '}' => {
                open.pop();
                *done = true;
            }
            ';' | ',' => *done = true,
            c if c.is_whitespace() => {}
            _ => *done = false,
        }
        i += 1;
    }
}
