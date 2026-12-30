//! Turns tokens into a syntax tree.

use crate::ast::*;
use crate::lexer::{err, lex, Error, Part, Tok};
use crate::names::last;
use std::rc::Rc;

type Res<T> = Result<T, Error>;

/// Deeper nesting than this is refused, so that a hostile file cannot overflow the compiler's stack.
const MAX_DEPTH: usize = 200;

pub struct Parser<'a> {
    src: &'a str,
    toks: Vec<(Tok, usize)>,
    i: usize,
    depth: usize,
}

/// Reads the file that is at `start..end` of the source, and adds it to the program.
pub fn parse(src: &str, start: usize, end: usize, out: &mut Program) -> Res<()> {
    let mut p = Parser { src, toks: lex(src, start, end)?, i: 0, depth: 0 };
    let mut unit = Unit { start, ..Unit::default() };
    if p.word("namespace") {
        unit.ns_pos = p.pos();
        unit.ns = p.path("the name of the namespace")?;
        if unit.ns.starts_with('\\') {
            return err(unit.ns_pos, "write the name of the namespace without `\\` in front");
        }
        if p.is("{") {
            return err(p.pos(), "a namespace has no `{ }`: write `namespace Name;`, which counts for the whole file");
        }
        p.need(";")?;
    }
    while *p.peek() != Tok::Eof {
        let pos = p.pos();
        let private = p.private()?;
        if p.word("function") {
            out.funcs.push(Func { private, ..p.func(pos)? });
        } else if p.word("export") {
            if !p.word("function") {
                return err(p.pos(), "expected `function`: only a function can be called from C");
            }
            out.funcs.push(Func { private, export: true, ..p.func(pos)? });
        } else if p.word("struct") {
            out.structs.push(Struct { private, ..p.structure(pos, false)? });
        } else if p.word("sealed") {
            p.word("struct");
            out.structs.push(Struct { private, ..p.structure(pos, true)? });
        } else if p.word("const") {
            let name = p.ident("a name")?;
            p.need("=")?;
            let mut value = p.expr()?;
            p.need(";")?;
            if !plain(&mut value) {
                return err(pos, "a constant cannot use variables");
            }
            out.consts.push(Const { name, private, value, pos });
        } else if p.word("enum") {
            out.enums.push(Enum { private, ..p.enumeration(pos)? });
        } else if p.word("interface") {
            out.interfaces.push(Interface { private, ..p.interface(pos)? });
        } else if p.word("class") {
            return err(pos, "there are no classes: use `struct`, which can have methods and is copied like an array");
        } else if private {
            return err(p.pos(), "expected `function`, `struct`, `enum`, `interface` or `const` after `private`");
        } else if p.word("import") {
            let Tok::Str(parts) = p.peek().clone() else { return err(p.pos(), "expected the name of a file in quotes") };
            let [Part::Lit(name)] = &parts[..] else { return err(p.pos(), "expected the name of a file") };
            p.i += 1;
            let c = p.word("with");
            if c && !p.word("extern") {
                return err(p.pos(), "expected `extern`, which allows a package to use C");
            }
            p.need(";")?;
            out.imports.push(Import { name: name.clone(), pos, c });
        } else if p.word("extern") {
            p.externs(pos, out)?;
        } else if p.word("use") {
            p.uses(&mut unit.uses)?;
        } else if p.is_word("test") && matches!(p.peek_at(1), Tok::Str(_)) {
            p.i += 1;
            let Tok::Str(parts) = p.peek().clone() else { unreachable!() };
            let [Part::Lit(what)] = &parts[..] else { return err(p.pos(), "write what this tests in plain text") };
            p.i += 1;
            let name = format!("test__{pos}");
            out.tests.push(Test { what: what.clone(), name: name.clone(), pos });
            out.funcs.push(Func {
                name, private: false, generics: Vec::new(), bounds: Vec::new(), params: Vec::new(), defaults: Vec::new(), ret: Ty::Void,
                receives: None, max: None, fixed: false, open: false, body: p.block()?, c: None, export: false, pos,
            });
        } else if p.is_word("namespace") {
            return err(pos, "`namespace` has to be the first thing in a file, and there can only be one");
        } else {
            return err(pos, "expected `function`, `struct`, `enum`, `interface`, `const`, `use`, `import`, `extern`, `export` or `test` (code goes inside `function main()`)");
        }
    }
    out.units.push(unit);
    Ok(())
}
fn plain(e: &mut Expr) -> bool {
    let mut plain = true;
    visit(e, &mut |n| plain &= !matches!(n, Node::Var(_)));
    plain
}
/// Whether the last part of a name starts with a capital letter, as those of types, cases and constants do.
fn capital(name: &str) -> bool {
    last(name).as_bytes()[0].is_ascii_uppercase()
}

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.toks[self.i].0
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.i + n).min(self.toks.len() - 1)].0
    }
    fn pos(&self) -> usize {
        self.toks[self.i].1
    }
    fn is(&self, s: &str) -> bool {
        matches!(self.peek(), Tok::Sym(t) if *t == s)
    }
    fn is_word(&self, s: &str) -> bool {
        matches!(self.peek(), Tok::Id(t) if t == s)
    }
    fn sym(&mut self, s: &str) -> bool {
        let yes = self.is(s);
        self.i += yes as usize;
        yes
    }
    fn word(&mut self, s: &str) -> bool {
        let yes = self.is_word(s);
        self.i += yes as usize;
        yes
    }
    fn found(&self) -> String {
        match self.peek() {
            Tok::Eof => "the end of the file".into(),
            Tok::Sym(s) => format!("`{s}`"),
            Tok::Id(s) => format!("`{s}`"),
            Tok::Var(s) => format!("`${s}`"),
            Tok::Str(_) => "a string".into(),
            Tok::Int(_) | Tok::Big(_) | Tok::Float(_) => "a number".into(),
        }
    }
    fn need(&mut self, s: &str) -> Res<()> {
        if self.sym(s) {
            return Ok(());
        }
        // A missing `;` is best reported where it belongs, at the end of the line before.
        let pos = if s == ";" && self.i > 0 { self.toks[self.i - 1].1 } else { self.pos() };
        err(pos, if s == ";" { "expected `;` after this".into() } else { format!("expected `{s}`, found {}", self.found()) })
    }
    /// A name that is given to something, or that belongs to a value.
    fn ident(&mut self, what: &str) -> Res<String> {
        let pos = self.pos();
        let name = self.path(what)?;
        if name.contains('\\') {
            return err(pos, format!("expected {what}, without a namespace"));
        }
        Ok(name)
    }
    /// The name of a declaration, which can have its namespace in front.
    fn path(&mut self, what: &str) -> Res<String> {
        if let Tok::Id(s) = self.peek().clone() {
            self.i += 1;
            return Ok(s);
        }
        err(self.pos(), format!("expected {what}, found {}", self.found()))
    }
    fn private(&mut self) -> Res<bool> {
        if self.is_word("public") {
            return err(self.pos(), "leave out `public`: everything is, unless it is `private`");
        }
        if self.is_word("protected") {
            return err(self.pos(), "there is no `protected`: use `private`, which the whole namespace can use");
        }
        Ok(self.word("private"))
    }
    /// `private` and `static`, in any order.
    fn modifiers(&mut self) -> Res<(bool, bool)> {
        let private = self.private()?;
        let fixed = self.word("static");
        if fixed && matches!(self.peek_at(1), Tok::Id(n) if capital(n)) && self.is_word("function") {
            return err(self.pos(), "the name of a static method starts with a small letter: `Type::Name` is a case of an enum");
        }
        Ok((private || fixed && self.private()?, fixed))
    }
    /// What comes after `use`: `Geo\Circle;`, `Geo\Circle as Round;` or `Geo\{Circle, area as size};`.
    fn uses(&mut self, out: &mut Vec<(String, String, usize)>) -> Res<()> {
        let _ = self.word("function") || self.word("const"); // as in PHP, but there is no need for it
        let pos = self.pos();
        let path = self.path("the name of something in a namespace")?;
        if self.sym("\\") {
            self.need("{")?;
            for (p, name, pos) in self.list("}", Self::used)? {
                out.push((format!("{path}\\{p}"), name, pos));
            }
        } else {
            self.i -= 1;
            let one = self.used()?;
            if !path.trim_start_matches('\\').contains('\\') && one.1 == last(&path) {
                return err(pos, "this has no namespace in front, so `use` would change nothing");
            }
            out.push(one);
        }
        self.need(";")
    }
    fn used(&mut self) -> Res<(String, String, usize)> {
        let pos = self.pos();
        let path = self.path("a name")?;
        let name = if self.word("as") { self.ident("another name for it")? } else { last(&path).to_string() };
        Ok((path, name, pos))
    }
    fn var(&mut self) -> Res<String> {
        if let Tok::Var(s) = self.peek().clone() {
            self.i += 1;
            return Ok(s);
        }
        err(self.pos(), format!("expected a variable, found {}", self.found()))
    }
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Res<T>) -> Res<T> {
        if self.depth >= MAX_DEPTH {
            return err(self.pos(), "this code is nested too deeply");
        }
        self.depth += 1;
        let r = f(self);
        self.depth -= 1;
        r
    }
    /// Items up to `close`, separated by commas. A comma after the last one is allowed.
    fn list<T>(&mut self, close: &str, mut f: impl FnMut(&mut Self) -> Res<T>) -> Res<Vec<T>> {
        let mut out = Vec::new();
        while !self.sym(close) {
            out.push(f(self)?);
            if !self.sym(",") {
                self.need(close)?;
                break;
            }
        }
        Ok(out)
    }

    fn ty(&mut self) -> Res<Ty> {
        self.nested(|p| {
            let pos = p.pos();
            if p.sym("?") {
                return Ok(match p.ty()? {
                    Ty::Void | Ty::Never => return err(pos, "this type cannot be nullable"),
                    Ty::Opt(t) => Ty::Opt(t),
                    t => Ty::Opt(Box::new(t)),
                });
            }
            let name = p.path("a type")?;
            Ok(match name.as_str() {
                "int" => Ty::Int,
                "float" => Ty::Float,
                "u8" => Ty::Num(8, false),
                "u16" => Ty::Num(16, false),
                "u32" => Ty::Num(32, false),
                "u64" => Ty::Num(64, false),
                "i8" => Ty::Num(8, true),
                "i16" => Ty::Num(16, true),
                "i32" => Ty::Num(32, true),
                "i64" => Ty::Int,
                "f32" => Ty::F32,
                "f64" => Ty::Float,
                "bool" => Ty::Bool,
                "string" => Ty::Str,
                "void" => Ty::Void,
                "never" => Ty::Never,
                "array" => {
                    if !p.sym("<") {
                        return err(pos, "say what the array holds: `array<int>`, or `array<string, int>` with keys");
                    }
                    let a = p.value_ty()?;
                    let t = if p.sym(",") {
                        // A name can be a type parameter, which is checked once it is known.
                        if !matches!(a, Ty::Int | Ty::Str | Ty::Named(..)) {
                            return err(pos, "array keys are `int` or `string`");
                        }
                        Ty::Map(Box::new(a), Box::new(p.value_ty()?))
                    } else {
                        Ty::Arr(Box::new(a))
                    };
                    p.need(">")?;
                    t
                }
                "Pid" => {
                    p.need("<")?;
                    let t = if p.word("void") { Ty::Void } else { p.value_ty()? };
                    p.need(">")?;
                    Ty::Pid(Box::new(t))
                }
                "mixed" | "object" | "callable" | "iterable" => return err(pos, format!("there is no type `{name}`")),
                "fn" => {
                    p.need("(")?;
                    let params = p.list(")", Self::value_ty)?;
                    Ty::Fn(params, Box::new(if p.sym(":") { p.ty()? } else { Ty::Void }))
                }
                _ => {
                    let args = if p.sym("<") { p.list(">", Self::value_ty)? } else { Vec::new() };
                    Ty::Named(name, args)
                }
            })
        })
    }
    fn value_ty(&mut self) -> Res<Ty> {
        let pos = self.pos();
        match self.ty()? {
            Ty::Void | Ty::Never => err(pos, "this type can only be what a function returns"),
            t => Ok(t),
        }
    }
    fn params(&mut self) -> Res<Vec<(Ty, String)>> {
        self.need("(")?;
        self.list(")", |p| Ok((p.value_ty()?, p.var()?)))
    }
    /// `<T, U: Shape & Named>` after a name: the names, and what each has to implement.
    #[allow(clippy::type_complexity)]
    fn generics(&mut self) -> Res<(Vec<String>, Vec<Vec<Ty>>)> {
        if !self.sym("<") {
            return Ok(Default::default());
        }
        let all = self.list(">", |p| {
            let name = p.type_name()?;
            let mut bounds = Vec::new();
            if p.sym(":") {
                bounds.push(p.value_ty()?);
                while p.sym("&") {
                    bounds.push(p.value_ty()?);
                }
            }
            Ok((name, bounds))
        })?;
        Ok(all.into_iter().unzip())
    }
    /// The interfaces after `implements` or `extends`.
    fn interfaces(&mut self) -> Res<Vec<Ty>> {
        let mut v = vec![self.value_ty()?];
        while self.sym(",") {
            v.push(self.value_ty()?);
        }
        Ok(v)
    }
    fn interface(&mut self, pos: usize) -> Res<Interface> {
        let name = self.type_name()?;
        let (generics, bounds) = self.generics()?;
        let extends = if self.word("extends") { self.interfaces()? } else { Vec::new() };
        self.need("{")?;
        let mut methods = Vec::new();
        while !self.sym("}") {
            let pos = self.pos();
            let (private, fixed) = self.modifiers()?;
            if fixed {
                return err(pos, "an interface is about values, so its methods cannot be static");
            }
            if private {
                return err(pos, "what is in an interface is there for others, so it cannot be private");
            }
            if !self.word("function") {
                return err(self.pos(), format!("an interface only has methods: expected `function`, found {}", self.found()));
            }
            methods.push(self.func_or(pos, true)?);
        }
        Ok(Interface { name, private: false, generics, bounds, extends, methods, pos })
    }
    fn func(&mut self, pos: usize) -> Res<Func> {
        self.func_or(pos, false)
    }
    /// With `open`, there can be a `;` in place of the body.
    fn func_or(&mut self, pos: usize, open: bool) -> Res<Func> {
        let name = self.ident("a function name")?;
        let (generics, bounds) = self.generics()?;
        self.need("(")?;
        let mut defaults = Vec::new();
        let params = self.list(")", |p| {
            let t = p.value_ty()?;
            let by = p.sym("&");
            let param = (if by { Ty::Ref(Box::new(t)) } else { t }, p.var()?);
            if by && p.is("=") {
                return err(p.pos(), "a parameter with `&` needs a variable, so it cannot have a default");
            }
            if p.sym("=") {
                let at = p.pos();
                let mut e = p.expr()?;
                if !plain(&mut e) {
                    return err(at, "a default cannot use variables");
                }
                defaults.push(e);
            } else if !defaults.is_empty() {
                return err(p.pos(), "after a parameter with a default, the others need one too");
            }
            Ok(param)
        })?;
        let ret = if self.sym(":") { self.ty()? } else { Ty::Void };
        let receives = if self.word("receives") { Some(self.value_ty()?) } else { None };
        let mut max = None;
        if receives.is_some() && self.word("max") {
            max = match self.peek() {
                Tok::Int(n) if *n > 0 => Some(*n),
                _ => return err(self.pos(), "expected how many messages may wait"),
            };
            self.i += 1;
        }
        let open = open && self.sym(";");
        let body = if open { Vec::new() } else { self.block()? };
        Ok(Func { name, private: false, generics, bounds, params, defaults, ret, receives, max, fixed: false, open, body, c: None, export: false, pos })
    }
    /// `extern "sqlite3" { ... }`: what a library or a file in C has.
    fn externs(&mut self, pos: usize, out: &mut Program) -> Res<()> {
        let mut from = Vec::new();
        loop {
            let at = self.pos();
            let name = match self.peek() {
                Tok::Str(parts) => match &parts[..] {
                    [Part::Lit(name)] => name.clone(),
                    _ => return err(at, "expected the name of a library"),
                },
                _ => return err(at, "expected the name of a library in quotes, such as `extern \"sqlite3\"`, or of a file such as \"more.c\""),
            };
            let library = name.chars().all(|c| c.is_ascii_alphanumeric() || "_-+.".contains(c)) && !name.starts_with(['-', '.']);
            if !library && !name.ends_with(".c") {
                return err(at, "this is not the name of a library or of a `.c` file");
            }
            self.i += 1;
            from.push(name);
            if !self.sym(",") {
                break;
            }
        }
        out.externs.push(Extern { from, pos });
        self.need("{")?;
        while !self.sym("}") {
            let pos = self.pos();
            let private = self.private()?;
            if self.word("type") {
                let name = self.type_name()?;
                let free = if self.word("free") { Some(self.symbol()?) } else { None };
                self.need(";")?;
                out.structs.push(Struct {
                    name, private, generics: Vec::new(), bounds: Vec::new(), implements: Vec::new(), sealed: true,
                    fields: Vec::new(), hidden: Vec::new(), methods: Vec::new(), handle: Some(free), pos,
                });
                continue;
            }
            if !self.word("function") {
                return err(self.pos(), format!("expected `function` or `type` in `extern`, found {}", self.found()));
            }
            let name = self.ident("a function name")?;
            self.need("(")?;
            let (mut params, mut kinds, mut calls) = (Vec::new(), Vec::new(), Vec::new());
            let list = self.list(")", |p| {
                let (k, t) = if p.is_word("fn") { p.c_fn(&mut calls)? } else { p.c_ty(false)? };
                Ok((k, t, p.var()?))
            })?;
            for (kind, ty, name) in list {
                params.push((ty, name));
                kinds.push(kind);
            }
            let (ret_kind, ret) = if self.sym(":") { self.c_ty(true)? } else { (CTy::Void, Ty::Void) };
            let symbol = if self.sym("=") {
                let at = self.pos();
                let Tok::Str(parts) = self.peek().clone() else { return err(at, "expected the name in C in quotes") };
                let [Part::Lit(name)] = &parts[..] else { return err(at, "expected the name in C") };
                self.i += 1;
                if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || name.starts_with(|c: char| c.is_ascii_digit()) || name.is_empty() {
                    return err(at, "a C function cannot have this name");
                }
                name.clone()
            } else {
                name.clone()
            };
            if self.is("{") {
                return err(self.pos(), "the code of this function is in C, so it ends with `;` here");
            }
            self.need(";")?;
            if !symbol.is_ascii() {
                return err(pos, "a C function cannot have this name");
            }
            out.funcs.push(Func {
                name, private, generics: Vec::new(), bounds: Vec::new(), params, defaults: Vec::new(), ret, receives: None, max: None, fixed: false, open: false,
                body: Vec::new(), c: Some(Rc::new(InC { symbol, params: kinds, ret: ret_kind, calls })), export: false, pos,
            });
        }
        Ok(())
    }
    fn symbol(&mut self) -> Res<String> {
        let pos = self.pos();
        let name = self.ident("the name of a C function")?;
        if name.is_ascii() { Ok(name) } else { err(pos, "a C function cannot have this name") }
    }
    /// `fn(i32, i32): i32`: a function that C calls.
    fn c_fn(&mut self, calls: &mut Vec<(Vec<CTy>, CTy)>) -> Res<(CTy, Ty)> {
        self.i += 1;
        self.need("(")?;
        let params = self.list(")", |p| {
            let pos = p.pos();
            let r = p.c_ty(false)?;
            if matches!(r.0, CTy::Ptr | CTy::Bytes) { err(pos, "C can only give numbers, bool and string to a function") } else { Ok(r) }
        })?;
        let (kind, ret) = if self.sym(":") {
            let pos = self.pos();
            let r = self.c_ty(true)?;
            if matches!(r.0, CTy::Ptr | CTy::Str) {
                return err(pos, "a function can only give numbers and bool to C, since nobody would know when to free the rest");
            }
            r
        } else {
            (CTy::Void, Ty::Void)
        };
        let (kinds, types) = params.into_iter().unzip();
        calls.push((kinds, kind));
        Ok((CTy::Fn(calls.len() - 1), Ty::Fn(types, Box::new(ret))))
    }
    /// A type of C, and the one that stands for it here.
    fn c_ty(&mut self, returned: bool) -> Res<(CTy, Ty)> {
        let pos = self.pos();
        let opt = self.sym("?");
        let name = self.path("a type of C, such as `i32`, `f64` or `string`")?;
        let int = |bits, sign| (CTy::Int(bits, sign), Ty::Int);
        let (kind, ty) = match name.as_str() {
            "i8" => int(8, true),
            "i16" => int(16, true),
            "i32" => int(32, true),
            "i64" => int(64, true),
            "u8" => int(8, false),
            "u16" => int(16, false),
            "u32" => int(32, false),
            "u64" => int(64, false),
            "f32" => (CTy::Float(32), Ty::Float),
            "f64" => (CTy::Float(64), Ty::Float),
            "bool" => (CTy::Bool, Ty::Bool),
            "string" => (CTy::Str, Ty::Str),
            "bytes" if !returned => (CTy::Bytes, Ty::Str),
            "bytes" => return err(pos, "C does not tell how long this is: return a `string`, or write a function in C that does"),
            "void" if returned => (CTy::Void, Ty::Void),
            "int" => return err(pos, "write the size that it has in C: `i32` for `int`, `i64` for `long`, `u64` for `size_t`"),
            "float" => return err(pos, "write the size that it has in C: `f64` for `double`, `f32` for `float`"),
            _ if capital(&name) && name != "Pid" => (CTy::Ptr, Ty::Named(name, Vec::new())),
            _ => return err(pos, format!("`{name}` cannot be given to C: use i8 to i64, u8 to u64, f32, f64, bool, string, bytes, or a `type` in `extern`")),
        };
        if opt && !matches!(kind, CTy::Str | CTy::Bytes | CTy::Ptr) {
            return err(pos, "only a pointer can be null in C: a string or a `type` in `extern`");
        }
        Ok((kind, if opt { Ty::Opt(Box::new(ty)) } else { ty }))
    }
    fn structure(&mut self, pos: usize, sealed: bool) -> Res<Struct> {
        let name = self.type_name()?;
        let (generics, bounds) = self.generics()?;
        if self.is_word("extends") {
            return err(self.pos(), "a struct cannot extend another: put one in a field, or use `implements` with an interface");
        }
        let implements = if self.word("implements") { self.interfaces()? } else { Vec::new() };
        self.need("{")?;
        let (mut fields, mut hidden, mut methods) = (Vec::new(), Vec::new(), Vec::new());
        while !self.sym("}") {
            let pos = self.pos();
            let (private, fixed) = self.modifiers()?;
            if self.word("function") {
                methods.push(Func { private, fixed, ..self.func(pos)? });
            } else if fixed {
                return err(self.pos(), format!("expected `function` after `static`, found {}", self.found()));
            } else {
                let field = (self.value_ty()?, self.var()?);
                if private {
                    hidden.push(field.1.clone());
                }
                fields.push(field);
                self.need(";")?;
            }
        }
        Ok(Struct { name, private: false, generics, bounds, implements, sealed, fields, hidden, methods, handle: None, pos })
    }
    fn type_name(&mut self) -> Res<String> {
        let pos = self.pos();
        let name = self.ident("a name")?;
        if !name.as_bytes()[0].is_ascii_uppercase() || name == "Pid" {
            return err(pos, "the name of a struct or enum starts with a capital letter, and is not `Pid`");
        }
        Ok(name)
    }
    fn enumeration(&mut self, pos: usize) -> Res<Enum> {
        let name = self.type_name()?;
        let (generics, bounds) = self.generics()?;
        let implements = if self.word("implements") { self.interfaces()? } else { Vec::new() };
        self.need("{")?;
        let (mut cases, mut methods) = (Vec::new(), Vec::new());
        while !self.sym("}") {
            let pos = self.pos();
            let (private, fixed) = self.modifiers()?;
            if self.word("function") {
                methods.push(Func { private, fixed, ..self.func(pos)? });
                continue;
            }
            if private || fixed || !self.word("case") {
                return err(self.pos(), format!("expected `{}`, found {}", if private || fixed { "function" } else { "case` or `function" }, self.found()));
            }
            let pos = self.pos();
            let case = self.ident("a case name")?;
            if !case.as_bytes()[0].is_ascii_uppercase() {
                return err(pos, "the name of a case starts with a capital letter");
            }
            let fields = if self.is("(") { self.params()? } else { Vec::new() };
            self.need(";")?;
            cases.push((case, fields));
        }
        Ok(Enum { name, private: false, generics, bounds, cases, implements, methods, pos })
    }

    fn block(&mut self) -> Res<Vec<Stmt>> {
        self.need("{")?;
        let mut out = Vec::new();
        while !self.sym("}") {
            out.push(self.stmt()?);
        }
        Ok(out)
    }
    fn stmt(&mut self) -> Res<Stmt> {
        self.nested(Self::stmt_inner)
    }
    fn stmt_inner(&mut self) -> Res<Stmt> {
        let pos = self.pos();
        let kind = if self.is("{") {
            St::Block(self.block()?)
        } else if self.word("if") {
            return self.if_rest(pos);
        } else if self.word("while") {
            self.need("(")?;
            let c = self.expr()?;
            self.need(")")?;
            St::Loop(c, self.block()?, Vec::new())
        } else if self.word("for") {
            self.need("(")?;
            let mut all = if self.is(";") { Vec::new() } else { vec![self.simple()?] };
            self.need(";")?;
            let c = if self.is(";") { Expr { kind: Ex::Bool(true), pos } } else { self.expr()? };
            self.need(";")?;
            let step = if self.is(")") { Vec::new() } else { vec![self.simple()?] };
            self.need(")")?;
            all.push(Stmt { kind: St::Loop(c, self.block()?, step), pos });
            St::Block(all)
        } else if self.word("foreach") {
            self.need("(")?;
            let e = self.expr()?;
            if !self.word("as") {
                return err(self.pos(), format!("expected `as`, found {}", self.found()));
            }
            let k = if matches!(self.peek(), Tok::Var(_)) && *self.peek_at(1) == Tok::Sym("=>") {
                let k = self.var()?;
                self.i += 1;
                Some(k)
            } else {
                None
            };
            // `as [$a, $b]` is a variable that is taken apart first. Nobody can write a name with a `$` in it.
            let at = self.pos();
            let (v, parts) = if self.is("[") { (format!("u${at}"), Some(self.targets()?)) } else { (self.var()?, None) };
            self.need(")")?;
            let mut body = self.block()?;
            if let Some(parts) = parts {
                body.insert(0, Stmt { kind: St::Unpack(parts, Expr { kind: Ex::Var(v.clone()), pos: at }), pos: at });
            }
            St::Foreach(e, k, v, body)
        } else if self.is_word("match") || self.is_word("receive") {
            // As a statement of its own these need no `;`.
            let e = self.expr()?;
            let whole = matches!(e.kind, Ex::Match(..) | Ex::Receive(..));
            if !self.sym(";") && !whole {
                self.need(";")?;
            }
            St::Expr(e)
        } else {
            let s = self.simple()?;
            self.need(";")?;
            return Ok(s);
        };
        Ok(Stmt { kind, pos })
    }
    fn if_rest(&mut self, pos: usize) -> Res<Stmt> {
        self.nested(|p| {
            p.need("(")?;
            let c = p.expr()?;
            p.need(")")?;
            let then = p.block()?;
            let at = p.pos();
            let other = if p.word("elseif") {
                vec![p.if_rest(at)?]
            } else if p.word("else") {
                let at = p.pos();
                if p.word("if") { vec![p.if_rest(at)?] } else { p.block()? }
            } else {
                Vec::new()
            };
            Ok(Stmt { kind: St::If(c, then, other), pos })
        })
    }
    /// A statement that ends in `;` or can stand in the head of a `for`.
    fn simple(&mut self) -> Res<Stmt> {
        let pos = self.pos();
        let done = |kind| Ok(Stmt { kind, pos });
        if self.word("echo") {
            let mut v = vec![self.expr()?];
            while self.sym(",") {
                v.push(self.expr()?);
            }
            return done(St::Echo(v));
        }
        if self.word("return") {
            let e = if self.is(";") || self.is(",") || self.is("}") { None } else { Some(self.expr()?) };
            return done(St::Return(e));
        }
        if self.word("break") {
            return done(St::Break);
        }
        if self.word("continue") {
            return done(St::Continue);
        }
        if self.word("unset") {
            self.need("(")?;
            let e = self.expr()?;
            self.need(")")?;
            return done(St::Unset(e));
        }
        // `int $x = ...`: a type followed by a variable. Anything else is read again as an expression.
        if (matches!(self.peek(), Tok::Id(_)) || self.is("?")) && !self.is_word("try") && !self.is_word("await") && !self.is_word("async") {
            let back = (self.i, self.depth);
            if let Ok(t) = self.ty() {
                if let Tok::Var(n) = self.peek().clone() {
                    self.i += 1;
                    self.need("=")?;
                    return done(St::Let(Some(t), n, self.expr()?));
                }
            }
            (self.i, self.depth) = back;
        }
        if self.is("[") && self.unpacks() {
            let t = self.targets()?;
            self.need("=")?;
            return done(St::Unpack(t, self.expr()?));
        }
        let e = self.expr()?;
        if self.is("[") && *self.peek_at(1) == Tok::Sym("]") {
            self.i += 2;
            self.need("=")?;
            return done(St::Push(e, self.expr()?));
        }
        let one = Expr { kind: Ex::Int(1), pos };
        if self.sym("++") {
            return done(St::Set(e, Some("+"), one));
        }
        if self.sym("--") {
            return done(St::Set(e, Some("-"), one));
        }
        if self.sym("=") {
            let v = self.expr()?;
            return done(match e.kind {
                Ex::Var(n) => St::Let(None, n, v),
                _ => St::Set(e, None, v),
            });
        }
        for (s, op) in [("+%=", "+%"), ("-%=", "-%"), ("*%=", "*%"), ("+=", "+"), ("-=", "-"), ("*=", "*"), ("/=", "/"), ("%=", "%"), (".=", "."), ("|=", "|"), ("&=", "&"), ("^=", "^")] {
            if self.sym(s) {
                return done(St::Set(e, Some(op), self.expr()?));
            }
        }
        done(St::Expr(e))
    }

    /// The arguments of a call, after `(`. They can have names: `f(1, size: 2)`.
    fn args(&mut self) -> Res<Vec<Expr>> {
        self.list(")", |p| {
            let pos = p.pos();
            if matches!(p.peek(), Tok::Id(_)) && *p.peek_at(1) == Tok::Sym(":") {
                let name = p.ident("the name of a parameter")?;
                p.i += 1;
                let at = p.pos();
                let value = if p.sym("&") {
                    MUTS.set(true);
                    Expr { kind: Ex::Mut(p.var()?), pos: at }
                } else {
                    p.expr()?
                };
                return Ok(Expr { kind: Ex::Named(name, Box::new(value)), pos });
            }
            if p.sym("&") {
                MUTS.set(true);
                return Ok(Expr { kind: Ex::Mut(p.var()?), pos });
            }
            p.expr()
        })
    }
    /// Whether `[` starts `[$a, $b] = ...` here.
    fn unpacks(&self) -> bool {
        let mut depth = 0;
        for (i, (t, _)) in self.toks[self.i..].iter().enumerate() {
            match t {
                Tok::Sym("[" | "(" | "{") => depth += 1,
                Tok::Sym("]" | ")" | "}") => depth -= 1,
                Tok::Sym(";") | Tok::Eof => return false,
                _ => {}
            }
            if depth == 0 {
                return *self.peek_at(i + 1) == Tok::Sym("=");
            }
        }
        false
    }
    /// The places in `[$a, "key" => $b, , [$c]]`.
    fn targets(&mut self) -> Res<Vec<Target>> {
        self.nested(|p| {
            let start = p.pos();
            p.need("[")?;
            let all = p.list("]", |p| {
                let pos = p.pos();
                if p.is(",") || p.word("_") {
                    return Ok(Target { key: None, to: To::Skip, pos });
                }
                let to = |p: &mut Self| Ok(if p.is("[") { To::Parts(p.targets()?) } else { To::Place(p.expr()?) });
                let first = to(p)?;
                if !p.sym("=>") {
                    return Ok(Target { key: None, to: first, pos });
                }
                let To::Place(key) = first else { return err(pos, "this cannot be a key") };
                Ok(Target { key: Some(key), to: to(p)?, pos })
            })?;
            if all.iter().all(|t| matches!(t.to, To::Skip)) {
                return err(start, "there is no variable in here to put something in");
            }
            if all.iter().any(|t| t.key.is_some()) && all.iter().any(|t| t.key.is_none()) {
                return err(start, "either everything in here has a key, or nothing has");
            }
            Ok(all)
        })
    }

    fn expr(&mut self) -> Res<Expr> {
        self.nested(|p| {
            let pos = p.pos();
            let c = p.binary(0)?;
            if !p.sym("?") {
                return Ok(c);
            }
            let a = p.expr()?;
            p.need(":")?;
            let b = p.expr()?;
            Ok(Expr { kind: Ex::Cond(Box::new(c), Box::new(a), Box::new(b)), pos })
        })
    }
    fn binary(&mut self, min: u8) -> Res<Expr> {
        let mut l = self.unary()?;
        loop {
            let Tok::Sym(mut op) = *self.peek() else { return Ok(l) };
            // `>>` is two tokens, since it also ends a type such as `array<array<int>>`.
            let shift = op == ">" && *self.peek_at(1) == Tok::Sym(">") && self.toks[self.i + 1].1 == self.pos() + 1;
            if shift {
                op = ">>";
            }
            let (prec, op) = match op {
                "??" => (1, op),
                "||" => (2, op),
                "&&" => (3, op),
                "==" | "===" => (4, "=="),
                "!=" | "!==" => (4, "!="),
                "<" | ">" | "<=" | ">=" => (5, op),
                "|" => (6, op),
                "^" => (7, op),
                "&" => (8, op),
                "." => (9, op),
                "<<" | ">>" => (10, op),
                "+" | "-" | "+%" | "-%" => (11, op),
                "*" | "/" | "%" | "*%" => (12, op),
                _ => return Ok(l),
            };
            if prec < min {
                return Ok(l);
            }
            let pos = self.pos();
            self.i += 1 + shift as usize;
            // `??` groups to the right, the others to the left.
            let r = self.nested(|p| p.binary(if prec == 1 { 1 } else { prec + 1 }))?;
            l = Expr { kind: Ex::Bin(op, Box::new(l), Box::new(r)), pos };
        }
    }
    fn unary(&mut self) -> Res<Expr> {
        self.nested(|p| {
            let pos = p.pos();
            if p.sym("!") {
                return Ok(Expr { kind: Ex::Not(Box::new(p.unary()?)), pos });
            }
            if p.sym("-") {
                return Ok(Expr { kind: Ex::Neg(Box::new(p.unary()?)), pos });
            }
            if p.sym("~") {
                return Ok(Expr { kind: Ex::Flip(Box::new(p.unary()?)), pos });
            }
            if p.word("try") {
                return Ok(Expr { kind: Ex::Try(Box::new(p.unary()?)), pos });
            }
            // Without `(` behind them these cannot be functions, so programs can still have their own with these names.
            let next = !matches!(p.peek_at(1), Tok::Sym("("));
            if next && p.word("await") {
                return Ok(Expr { kind: Ex::Call("await".into(), vec![p.unary()?]), pos });
            }
            if next && p.word("async") {
                let e = p.unary()?;
                if !matches!(e.kind, Ex::Call(..) | Ex::Method(..) | Ex::Apply(..)) {
                    return err(e.pos, "after `async` comes a call, as in `async load($url)`");
                }
                let call = Lambda { params: Vec::new(), ret: None, body: Body::Expr(e) };
                return Ok(Expr { kind: Ex::Call("async".into(), vec![Expr { kind: Ex::Lambda(std::rc::Rc::new(call)), pos }]), pos });
            }
            let e = p.primary()?;
            p.postfix(e)
        })
    }
    fn postfix(&mut self, mut e: Expr) -> Res<Expr> {
        loop {
            let pos = self.pos();
            if self.is("?->") {
                // All that follows is only done if this is not null.
                let name = format!("n${pos}");
                self.toks[self.i].0 = Tok::Sym("->");
                let rest = self.nested(|p| p.postfix(Expr { kind: Ex::Var(name.clone()), pos }))?;
                return Ok(Expr { kind: Ex::Safe(Box::new(e), name, Box::new(rest)), pos });
            }
            let kind = if self.sym("->") {
                let name = self.ident("a field or method name")?;
                if self.sym("(") {
                    Ex::Method(Box::new(e), name, self.args()?)
                } else {
                    Ex::Field(Box::new(e), name)
                }
            } else if self.is("[") && *self.peek_at(1) != Tok::Sym("]") {
                self.i += 1;
                let i = self.expr()?;
                self.need("]")?;
                Ex::Index(Box::new(e), Box::new(i))
            } else if self.is("(") && !matches!(e.kind, Ex::Match(..) | Ex::Receive(..) | Ex::Lambda(_)) {
                self.i += 1;
                Ex::Apply(Box::new(e), self.args()?)
            } else if self.word("with") {
                self.need("{")?;
                Ex::With(Box::new(e), self.list("}", |p| {
                    let n = p.ident("a field name")?;
                    p.need(":")?;
                    Ok((n, p.expr()?))
                })?)
            } else {
                return Ok(e);
            };
            e = Expr { kind, pos };
        }
    }
    fn primary(&mut self) -> Res<Expr> {
        let pos = self.pos();
        let tok = self.peek().clone();
        self.i += 1;
        let kind = match tok {
            Tok::Int(v) => Ex::Int(v),
            Tok::Big(v) => Ex::Big(v),
            Tok::Float(v) => Ex::Float(v),
            Tok::Var(n) => Ex::Var(n),
            Tok::Str(parts) => {
                let mut out = Vec::new();
                for part in parts {
                    out.push(match part {
                        Part::Lit(s) => Piece::Lit(s),
                        Part::Code(a, b) => {
                            let mut p = Parser { src: self.src, toks: lex(self.src, a, b)?, i: 0, depth: self.depth };
                            let e = p.expr()?;
                            if *p.peek() != Tok::Eof {
                                return err(p.pos(), format!("unexpected {} inside a string", p.found()));
                            }
                            Piece::Expr(e)
                        }
                    });
                }
                Ex::Str(out)
            }
            Tok::Sym("(") => {
                let e = self.expr()?;
                self.need(")")?;
                return Ok(e);
            }
            Tok::Sym("[") => {
                let items = self.list("]", |p| {
                    let a = p.expr()?;
                    Ok(if p.sym("=>") { (Some(a), p.expr()?) } else { (None, a) })
                })?;
                let keyed = items.iter().filter(|(k, _)| k.is_some()).count();
                if keyed == 0 {
                    Ex::List(items.into_iter().map(|(_, v)| v).collect())
                } else if keyed == items.len() {
                    Ex::Map(items.into_iter().map(|(k, v)| (k.unwrap(), v)).collect())
                } else {
                    return err(pos, "either every item of an array has a key, or none has");
                }
            }
            Tok::Id(name) => match name.as_str() {
                "true" => Ex::Bool(true),
                "false" => Ex::Bool(false),
                "null" => Ex::Null,
                "new" => {
                    let name = self.path("a struct name")?;
                    self.need("(")?;
                    Ex::New(name, self.list(")", |p| {
                        if matches!(p.peek(), Tok::Id(_)) && *p.peek_at(1) == Tok::Sym(":") {
                            let n = p.ident("a field name")?;
                            p.i += 1;
                            return Ok((Some(n), p.expr()?));
                        }
                        Ok((None, p.expr()?))
                    })?)
                }
                "spawn" => {
                    let mut name = self.path("a function to spawn")?;
                    if self.sym("::") {
                        name = format!("{name}::{}", self.ident("the name of a static method")?);
                    }
                    self.need("(")?;
                    Ex::Spawn(name, self.args()?)
                }
                "match" => {
                    self.need("(")?;
                    let e = self.expr()?;
                    self.need(")")?;
                    Ex::Match(Box::new(e), self.arms(false)?.0)
                }
                "receive" => {
                    let (arms, after) = self.arms(true)?;
                    Ex::Receive(arms, after.map(Box::new))
                }
                "fn" => {
                    self.need("(")?;
                    let params = self.list(")", |p| {
                        let t = if matches!(p.peek(), Tok::Var(_)) { None } else { Some(p.value_ty()?) };
                        Ok((t, p.var()?))
                    })?;
                    let ret = if self.sym(":") { Some(self.ty()?) } else { None };
                    let body = if self.sym("=>") { Body::Expr(self.expr()?) } else { Body::Block(self.block()?) };
                    Ex::Lambda(std::rc::Rc::new(Lambda { params, ret, body }))
                }
                "function" => return err(pos, "write a function as a value like this: `fn(int $x) => $x + 1`, or with `{ ... }`"),
                "throw" => return err(pos, "there are no exceptions: return a `Result<T, E>` or `?T`, or use `panic()`"),
                _ if self.sym("::") => {
                    let case = self.ident("a case name")?;
                    if !capital(&case) {
                        let name = format!("{name}::{case}");
                        if self.is("(") && *self.peek_at(1) == Tok::Sym("...") {
                            self.i += 2;
                            self.need(")")?;
                            return Ok(Expr { kind: Ex::Ref(name), pos });
                        }
                        self.need("(")?;
                        return Ok(Expr { kind: Ex::Call(name, self.args()?), pos });
                    }
                    let args = if self.sym("(") { self.args()? } else { Vec::new() };
                    Ex::Case(name, case, args)
                }
                _ if self.is("(") && *self.peek_at(1) == Tok::Sym("...") => {
                    self.i += 2;
                    self.need(")")?;
                    Ex::Ref(name)
                }
                _ if self.sym("(") => Ex::Call(name, self.args()?),
                _ if capital(&name) => Ex::Const(name),
                _ => return err(pos, format!("unexpected `{name}` (a variable starts with `$`)")),
            },
            _ => {
                self.i -= 1;
                return err(pos, format!("expected a value, found {}", self.found()));
            }
        };
        Ok(Expr { kind, pos })
    }

    #[allow(clippy::type_complexity)]
    fn arms(&mut self, receive: bool) -> Res<(Vec<Arm>, Option<(Expr, Body)>)> {
        self.need("{")?;
        let (mut arms, mut after) = (Vec::new(), None);
        while !self.sym("}") {
            let pos = self.pos();
            if receive && self.word("after") {
                if after.is_some() {
                    return err(pos, "there can only be one `after`");
                }
                let ms = self.expr()?;
                self.need("=>")?;
                after = Some((ms, self.body()?));
                continue;
            }
            let mut pats = vec![self.pattern(receive)?];
            while self.sym(",") && !self.is("=>") {
                pats.push(self.pattern(receive)?);
            }
            self.need("=>")?;
            arms.push(Arm { pats, body: self.body()?, pos });
        }
        Ok((arms, after))
    }
    /// What follows `=>`. A comma is needed after an expression that is not the last, but not after a block.
    fn body(&mut self) -> Res<Body> {
        if self.is("{") {
            let b = self.block()?;
            self.sym(",");
            return Ok(Body::Block(b));
        }
        if self.is_word("echo") {
            // One value only: the comma belongs to the arms.
            let pos = self.pos();
            self.i += 1;
            let e = self.expr()?;
            if !self.sym(",") && !self.is("}") {
                self.need(",")?;
            }
            return Ok(Body::Block(vec![Stmt { kind: St::Echo(vec![e]), pos }]));
        }
        if self.is_word("return") || self.is_word("break") || self.is_word("continue") {
            let s = self.simple()?;
            if !self.sym(",") && !self.is("}") {
                self.need(",")?;
            }
            return Ok(Body::Block(vec![s]));
        }
        let e = self.expr()?;
        if !self.sym(",") && !self.is("}") {
            self.need(",")?;
        }
        Ok(Body::Expr(e))
    }
    fn pattern(&mut self, receive: bool) -> Res<Pat> {
        if self.word("default") {
            return Ok(Pat::Default);
        }
        if let Tok::Id(name) = self.peek().clone() {
            if capital(&name) && name != "Pid" || name == "self" && *self.peek_at(1) == Tok::Sym("::") {
                self.i += 1;
                let (en, case) = if self.sym("::") { (Some(name), self.ident("a case name")?) } else { (None, name) };
                let binds = if self.sym("(") {
                    self.list(")", |p| if p.word("_") { Ok(None) } else { p.var().map(Some) })?
                } else {
                    Vec::new()
                };
                return Ok(Pat::Case(en, case, binds, None));
            }
        }
        if receive {
            let t = if matches!(self.peek(), Tok::Var(_)) { None } else { Some(self.value_ty()?) };
            return Ok(Pat::Bind(t, self.var()?));
        }
        Ok(Pat::Value(self.expr()?))
    }
}
