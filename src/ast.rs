//! The syntax tree.

use std::collections::HashMap;
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Int,
    Float,
    /// `u8` to `u64` and `i8` to `i32`: the bits, and whether it can be negative.
    Num(u8, bool),
    F32,
    Bool,
    Str,
    Void,
    /// The type of `null` on its own.
    Null,
    /// The type of an expression that does not return, such as `panic()`.
    Never,
    Arr(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Opt(Box<Ty>),
    Pid(Box<Ty>),
    /// A struct or an enum with its type arguments, or a type parameter.
    Named(String, Vec<Ty>),
    Fn(Vec<Ty>, Box<Ty>),
    /// `T &$x`, only as the type of a parameter: the variable of the caller, which gets what is put into it.
    Ref(Box<Ty>),
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub kind: Ex,
    pub pos: usize,
}

#[derive(Debug, Clone)]
pub enum Piece {
    Lit(String),
    Expr(Expr),
}

#[derive(Debug, Clone)]
pub enum Ex {
    Int(i64),
    /// Too large for an `int`, so it is a `u64`.
    Big(u64),
    Float(f64),
    Bool(bool),
    Null,
    Str(Vec<Piece>),
    Var(String),
    /// `&$x`, only as an argument for such a parameter.
    Mut(String),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    New(String, Vec<(Option<String>, Expr)>),
    Case(String, String, Vec<Expr>),
    Call(String, Vec<Expr>),
    Method(Box<Expr>, String, Vec<Expr>),
    /// `a?->b`: if the first is not null, it gets this name in the second, which is everything that follows.
    Safe(Box<Expr>, String, Box<Expr>),
    /// `name: value`, only as an argument.
    Named(String, Box<Expr>),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    With(Box<Expr>, Vec<(String, Expr)>),
    Bin(&'static str, Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Flip(Box<Expr>),
    Neg(Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Match(Box<Expr>, Vec<Arm>),
    Receive(Vec<Arm>, Option<Box<(Expr, Body)>>),
    Spawn(String, Vec<Expr>),
    Const(String),
    Lambda(Rc<Lambda>),
    /// A call of a value.
    Apply(Box<Expr>, Vec<Expr>),
    /// `name(...)`: a function as a value.
    Ref(String),
    Try(Box<Expr>),
}

#[derive(Debug, Clone)]
pub struct Lambda {
    pub params: Vec<(Option<Ty>, String)>,
    pub ret: Option<Ty>,
    pub body: Body,
}

#[derive(Debug, Clone)]
pub enum Pat {
    Default,
    Value(Expr),
    /// `Shape::Circle($r)` or `Circle($r)`. `None` stands for `_`.
    /// The last is the constant that a name on its own can be as well.
    Case(Option<String>, String, Vec<Option<String>>, Option<String>),
    Bind(Option<Ty>, String),
}

#[derive(Debug, Clone)]
pub enum Body {
    Expr(Expr),
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone)]
pub struct Arm {
    pub pats: Vec<Pat>,
    pub body: Body,
    pub pos: usize,
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub kind: St,
    pub pos: usize,
}

/// One of the places in `[$a, "key" => $b[0], [$c]] = ...`, with its key.
#[derive(Debug, Clone)]
pub struct Target {
    pub key: Option<Expr>,
    pub to: To,
    pub pos: usize,
}
#[derive(Debug, Clone)]
pub enum To {
    Skip,
    Place(Expr),
    Parts(Vec<Target>),
}

#[derive(Debug, Clone)]
pub enum St {
    Expr(Expr),
    Echo(Vec<Expr>),
    /// `$x = e`, or `int $x = e` with a type.
    Let(Option<Ty>, String, Expr),
    /// An assignment to a place, with an operator for `+=` and the like.
    Set(Expr, Option<&'static str>, Expr),
    /// `[$a, $b] = e`
    Unpack(Vec<Target>, Expr),
    /// `$list[] = e`
    Push(Expr, Expr),
    Unset(Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    /// Condition, body and step. `for` is this inside a block.
    Loop(Expr, Vec<Stmt>, Vec<Stmt>),
    Foreach(Expr, Option<String>, String, Vec<Stmt>),
    Block(Vec<Stmt>),
    Return(Option<Expr>),
    Break,
    Continue,
}

#[derive(Debug, Clone)]
pub struct Func {
    pub name: String,
    pub private: bool,
    pub generics: Vec<String>,
    /// For each of them the interfaces that it has to have.
    pub bounds: Vec<Vec<Ty>>,
    pub params: Vec<(Ty, String)>,
    /// Of the last parameters.
    pub defaults: Vec<Expr>,
    pub ret: Ty,
    pub receives: Option<Ty>,
    /// How many messages may wait before a sender has to.
    pub max: Option<i64>,
    /// `static`: called with the name of the type, and without a value.
    pub fixed: bool,
    /// Without a body, in an interface.
    pub open: bool,
    pub body: Vec<Stmt>,
    /// Set for a function that is written in C.
    pub c: Option<Rc<InC>>,
    /// `export`: C can call it.
    pub export: bool,
    pub pos: usize,
}

/// A function in C: its name there, and what it takes and returns.
#[derive(Debug)]
pub struct InC {
    pub symbol: String,
    pub params: Vec<CTy>,
    pub ret: CTy,
    /// What the parameters that are functions take and return.
    pub calls: Vec<(Vec<CTy>, CTy)>,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CTy {
    Void,
    Bool,
    /// The number of bits, and whether it has a sign.
    Int(u32, bool),
    Float(u32),
    /// Ends with a zero.
    Str,
    /// A pointer to a string of which C has to get the length in another way.
    Bytes,
    /// A type that was declared in `extern`.
    Ptr,
    /// A function, which C can call for as long as the call takes. The number is its place in `InC::calls`.
    Fn(usize),
}
/// `extern "sqlite3", "more.c" { ... }`
#[derive(Debug)]
pub struct Extern {
    pub from: Vec<String>,
    pub pos: usize,
}
/// Where the C code comes from that a program uses.
#[derive(Debug, Default)]
pub struct Links {
    pub libs: Vec<String>,
    pub files: Vec<std::path::PathBuf>,
    /// For a library: what other programs in C include. Empty if there is nothing that they can call.
    pub header: String,
    /// Whether there is a `main()` to start with.
    pub main: bool,
}

#[derive(Debug, Clone)]
pub struct Struct {
    pub name: String,
    pub generics: Vec<String>,
    pub bounds: Vec<Vec<Ty>>,
    pub implements: Vec<Ty>,
    /// Only the standard library can make one or change its fields.
    pub sealed: bool,
    pub fields: Vec<(Ty, String)>,
    /// The fields that only the same namespace can use.
    pub hidden: Vec<String>,
    pub private: bool,
    pub methods: Vec<Func>,
    /// A pointer that came from C, and what C function frees it.
    pub handle: Option<Option<String>>,
    pub pos: usize,
}

#[derive(Debug, Clone)]
pub struct Enum {
    pub name: String,
    pub private: bool,
    pub generics: Vec<String>,
    pub bounds: Vec<Vec<Ty>>,
    pub cases: Vec<(String, Vec<(Ty, String)>)>,
    pub implements: Vec<Ty>,
    pub methods: Vec<Func>,
    pub pos: usize,
}

#[derive(Debug, Clone)]
pub struct Interface {
    pub name: String,
    pub private: bool,
    pub generics: Vec<String>,
    pub bounds: Vec<Vec<Ty>>,
    pub extends: Vec<Ty>,
    pub methods: Vec<Func>,
    pub pos: usize,
}

#[derive(Debug)]
pub struct Const {
    pub name: String,
    pub private: bool,
    pub value: Expr,
    pub pos: usize,
}

/// A file, and what it says about names.
#[derive(Debug, Default, Clone)]
pub struct Unit {
    pub start: usize,
    /// Empty if there is none.
    pub ns: String,
    pub ns_pos: usize,
    /// `use Geo\Circle as Round;`: the path, the name here, and the position.
    pub uses: Vec<(String, String, usize)>,
    /// The package that it is from, `std`, or nothing for the program itself.
    pub origin: String,
}

#[derive(Debug, Clone)]
pub struct Import {
    pub name: String,
    pub pos: usize,
    /// `with extern`: the package may use C.
    pub c: bool,
}

#[derive(Debug, Default)]
pub struct Program {
    pub funcs: Vec<Func>,
    pub structs: Vec<Struct>,
    pub enums: Vec<Enum>,
    pub interfaces: Vec<Interface>,
    pub consts: Vec<Const>,
    pub units: Vec<Unit>,
    /// The full name of the function that it starts with.
    pub main: String,
    /// Files to read as well, and where they were asked for.
    pub imports: Vec<Import>,
    pub externs: Vec<Extern>,
    /// `test "what" { ... }`: what it says, and the name of the function that it became.
    pub tests: Vec<Test>,
}
#[derive(Debug)]
pub struct Test {
    pub what: String,
    pub name: String,
    pub pos: usize,
}

pub type Subst = HashMap<String, Ty>;

impl Ty {
    pub fn subst(&self, m: &Subst) -> Ty {
        let go = |t: &Ty| Box::new(t.subst(m));
        match self {
            Ty::Named(n, a) if a.is_empty() => m.get(n).cloned().unwrap_or_else(|| self.clone()),
            // What the sum of such numbers is.
            Ty::Named(n, a) if n == "__Wide" => match a[0].subst(m) {
                Ty::Num(bits, _) if bits < 64 => Ty::Int,
                Ty::F32 => Ty::Float,
                t @ Ty::Named(..) => Ty::Named(n.clone(), vec![t]), // not known yet
                t => t,
            },
            Ty::Named(n, a) => Ty::Named(n.clone(), a.iter().map(|t| t.subst(m)).collect()),
            Ty::Arr(t) => Ty::Arr(go(t)),
            Ty::Map(k, v) => Ty::Map(go(k), go(v)),
            Ty::Opt(t) => match t.subst(m) {
                t @ Ty::Opt(_) => t,
                t => Ty::Opt(Box::new(t)),
            },
            Ty::Pid(t) => Ty::Pid(go(t)),
            Ty::Ref(t) => Ty::Ref(go(t)),
            Ty::Fn(p, t) => Ty::Fn(p.iter().map(|t| t.subst(m)).collect(), go(t)),
            t => t.clone(),
        }
    }
    /// Whether one of these names is in it.
    pub fn mentions(&self, names: &[String]) -> bool {
        match self {
            Ty::Named(n, a) => names.contains(n) || a.iter().any(|t| t.mentions(names)),
            Ty::Arr(t) | Ty::Opt(t) | Ty::Pid(t) | Ty::Ref(t) => t.mentions(names),
            Ty::Map(k, v) => k.mentions(names) || v.mentions(names),
            Ty::Fn(p, t) => p.iter().any(|t| t.mentions(names)) || t.mentions(names),
            _ => false,
        }
    }
}

impl Func {
    pub fn subst(&self, m: &Subst) -> Func {
        let mut f = self.clone();
        if m.is_empty() {
            return f;
        }
        f.generics.clear();
        f.bounds.clear();
        f.params.iter_mut().for_each(|p| p.0 = p.0.subst(m));
        f.ret = f.ret.subst(m);
        f.receives = f.receives.map(|t| t.subst(m));
        let mut on = |n: Node| {
            match n {
                Node::Ty(t, _) => *t = t.subst(m),
                // `new self(...)`
                Node::Name(Kind::Type, n, _) if n == "self" => {
                    if let Some(Ty::Named(to, _)) = m.get("self") {
                        *n = to.clone()
                    }
                }
                // `self::make()`
                Node::Name(Kind::Func, n, _) if n.starts_with("self::") => {
                    if let Some(Ty::Named(to, _)) = m.get("self") {
                        *n = format!("{to}{}", &n[4..])
                    }
                }
                _ => {}
            }
        };
        f.defaults.iter_mut().for_each(|e| visit(e, &mut on));
        visit_all(&mut f.body, &mut on);
        f
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Func,
    Type,
    Const,
}

pub enum Node<'a> {
    Ty(&'a mut Ty, usize),
    /// The name of a declaration.
    Name(Kind, &'a mut String, usize),
    /// The same in a pattern, where it can be a case. The second is for the constant that it is otherwise.
    Maybe(&'a str, &'a mut Option<String>),
    Var(&'a str),
    /// A use of a variable that was reported already, in which it only is an array that something is read from or put into.
    Base(&'a str),
    /// An array that gets another item.
    Grow(&'a str),
    /// A name that gets a new variable, and one that is used in a function inside of this code.
    Bind(&'a str),
    Inner(&'a str),
    /// `$a[$i][...]`: the names in it, which are reported as well.
    Row(&'a str, &'a str),
}

/// Calls `f` for every type that is written in the code, and for every use of a variable.
pub fn visit_all(b: &mut [Stmt], f: &mut dyn FnMut(Node)) {
    for s in b {
        match &mut s.kind {
            St::Expr(e) | St::Unset(e) => visit(e, f),
            St::Echo(v) => v.iter_mut().for_each(|e| visit(e, f)),
            St::Let(t, n, e) => {
                if let Some(t) = t {
                    f(Node::Ty(t, s.pos))
                }
                f(Node::Var(n));
                visit(e, f)
            }
            St::Set(a, _, b) => {
                visit(a, f);
                visit(b, f)
            }
            St::Unpack(t, e) => {
                visit(e, f);
                visit_targets(t, f)
            }
            St::Push(a, b) => {
                visit(a, f);
                if let Ex::Var(n) = &a.kind {
                    f(Node::Base(n));
                    f(Node::Grow(n))
                }
                visit(b, f)
            }
            St::If(c, a, b) | St::Loop(c, a, b) => {
                visit(c, f);
                visit_all(a, f);
                visit_all(b, f)
            }
            St::Foreach(e, k, v, b) => {
                visit(e, f);
                k.iter().chain([&*v]).for_each(|n| f(Node::Bind(n)));
                visit_all(b, f)
            }
            St::Block(b) => visit_all(b, f),
            St::Return(e) => e.iter_mut().for_each(|e| visit(e, f)),
            St::Break | St::Continue => {}
        }
    }
}
fn visit_targets(all: &mut [Target], f: &mut dyn FnMut(Node)) {
    for t in all {
        t.key.iter_mut().for_each(|e| visit(e, f));
        match &mut t.to {
            To::Skip => {}
            To::Place(e) => visit(e, f),
            To::Parts(v) => visit_targets(v, f),
        }
    }
}
pub fn visit_body(b: &mut Body, f: &mut dyn FnMut(Node)) {
    match b {
        Body::Expr(e) => visit(e, f),
        Body::Block(b) => visit_all(b, f),
    }
}
pub fn visit(e: &mut Expr, f: &mut dyn FnMut(Node)) {
    let arms = |arms: &mut Vec<Arm>, f: &mut dyn FnMut(Node)| {
        for a in arms {
            for p in &mut a.pats {
                match p {
                    Pat::Value(e) => visit(e, f),
                    Pat::Bind(t, n) => {
                        t.iter_mut().for_each(|t| f(Node::Ty(t, a.pos)));
                        f(Node::Bind(n))
                    }
                    Pat::Case(en, case, names, constant) => {
                        match en {
                            Some(en) => f(Node::Name(Kind::Type, en, a.pos)),
                            None => f(Node::Maybe(case, constant)),
                        }
                        names.iter().flatten().for_each(|n| f(Node::Bind(n)))
                    }
                    Pat::Default => {}
                }
            }
            visit_body(&mut a.body, f)
        }
    };
    match &mut e.kind {
        Ex::New(n, _) | Ex::Case(n, ..) => f(Node::Name(Kind::Type, n, e.pos)),
        Ex::Call(n, _) | Ex::Spawn(n, _) | Ex::Ref(n) => f(Node::Name(Kind::Func, n, e.pos)),
        Ex::Const(n) => f(Node::Name(Kind::Const, n, e.pos)),
        _ => {}
    }
    match &mut e.kind {
        Ex::Int(_) | Ex::Big(_) | Ex::Float(_) | Ex::Bool(_) | Ex::Null | Ex::Const(_) | Ex::Ref(_) => {}
        Ex::Str(p) => p.iter_mut().for_each(|p| {
            if let Piece::Expr(e) = p {
                visit(e, f)
            }
        }),
        Ex::Var(n) | Ex::Mut(n) => f(Node::Var(n)),
        Ex::Call(n, v) if n == "count" && matches!(&v[..], [Expr { kind: Ex::Var(_), .. }]) => {
            visit(&mut v[0], f);
            if let Ex::Var(n) = &v[0].kind {
                f(Node::Base(n))
            }
        }
        Ex::List(v) | Ex::Case(_, _, v) | Ex::Call(_, v) | Ex::Spawn(_, v) => v.iter_mut().for_each(|e| visit(e, f)),
        Ex::Map(v) => v.iter_mut().for_each(|(a, b)| {
            visit(a, f);
            visit(b, f)
        }),
        Ex::New(_, v) => v.iter_mut().for_each(|(_, e)| visit(e, f)),
        Ex::Method(o, _, v) | Ex::Apply(o, v) => {
            visit(o, f);
            v.iter_mut().for_each(|e| visit(e, f))
        }
        Ex::Safe(a, n, b) => {
            visit(a, f);
            f(Node::Bind(n));
            visit(b, f)
        }
        Ex::Field(a, _) | Ex::Named(_, a) | Ex::Not(a) | Ex::Neg(a) | Ex::Flip(a) | Ex::Try(a) => visit(a, f),
        Ex::Index(a, b) => {
            if let Ex::Index(x, i) = &a.kind {
                if let (Ex::Var(x), Ex::Var(i)) = (&x.kind, &i.kind) {
                    f(Node::Row(x, i))
                }
            }
            visit(a, f);
            visit(b, f);
            if let Ex::Var(n) = &a.kind {
                f(Node::Base(n))
            }
        }
        Ex::Bin(_, a, b) => {
            visit(a, f);
            visit(b, f)
        }
        Ex::With(o, v) => {
            visit(o, f);
            v.iter_mut().for_each(|(_, e)| visit(e, f))
        }
        Ex::Cond(a, b, c) => [a, b, c].into_iter().for_each(|e| visit(e, f)),
        Ex::Match(s, a) => {
            visit(s, f);
            arms(a, f)
        }
        Ex::Receive(a, after) => {
            arms(a, f);
            if let Some(a) = after {
                visit(&mut a.0, f);
                visit_body(&mut a.1, f)
            }
        }
        Ex::Lambda(l) => {
            let l = Rc::make_mut(l);
            for (t, _) in &mut l.params {
                if let Some(t) = t {
                    f(Node::Ty(t, e.pos))
                }
            }
            if let Some(t) = &mut l.ret {
                f(Node::Ty(t, e.pos))
            }
            visit_body(&mut l.body, &mut |n| {
                if let Node::Var(n) = n {
                    f(Node::Inner(n))
                }
                f(n)
            })
        }
    }
}

/// The expressions right inside of this one, in the order in which they are worked out.
pub fn kids(e: &Expr) -> Vec<&Expr> {
    fn body<'a>(b: &'a Body, out: &mut Vec<&'a Expr>) {
        match b {
            Body::Expr(e) => out.push(e),
            Body::Block(b) => b.iter().for_each(|s| exprs(s, out)),
        }
    }
    let mut out: Vec<&Expr> = Vec::new();
    match &e.kind {
        Ex::Int(_) | Ex::Big(_) | Ex::Float(_) | Ex::Bool(_) | Ex::Null | Ex::Const(_) | Ex::Ref(_) | Ex::Var(_) | Ex::Mut(_) => {}
        Ex::Str(p) => out.extend(p.iter().filter_map(|p| if let Piece::Expr(e) = p { Some(e) } else { None })),
        Ex::List(v) | Ex::Case(_, _, v) | Ex::Call(_, v) | Ex::Spawn(_, v) => out.extend(v),
        Ex::Map(v) => v.iter().for_each(|(a, b)| out.extend([a, b])),
        Ex::New(_, v) => out.extend(v.iter().map(|a| &a.1)),
        Ex::Method(o, _, v) | Ex::Apply(o, v) => {
            out.push(o);
            out.extend(v)
        }
        Ex::Safe(a, _, b) | Ex::Index(a, b) | Ex::Bin(_, a, b) => out.extend([&**a, &**b]),
        Ex::Field(a, _) | Ex::Named(_, a) | Ex::Not(a) | Ex::Neg(a) | Ex::Flip(a) | Ex::Try(a) => out.push(a),
        Ex::With(o, v) => {
            out.push(o);
            out.extend(v.iter().map(|a| &a.1))
        }
        Ex::Cond(a, b, c) => out.extend([&**a, &**b, &**c]),
        Ex::Match(s, arms) => {
            out.push(s);
            arms.iter().for_each(|a| body(&a.body, &mut out))
        }
        Ex::Receive(arms, after) => {
            arms.iter().for_each(|a| body(&a.body, &mut out));
            if let Some(a) = after {
                out.push(&a.0);
                body(&a.1, &mut out)
            }
        }
        Ex::Lambda(l) => body(&l.body, &mut out),
    }
    out
}
/// All expressions in a statement that are not inside of another.
pub fn exprs<'a>(s: &'a Stmt, out: &mut Vec<&'a Expr>) {
    fn targets<'a>(all: &'a [Target], out: &mut Vec<&'a Expr>) {
        for t in all {
            out.extend(&t.key);
            match &t.to {
                To::Skip => {}
                To::Place(e) => out.push(e),
                To::Parts(v) => targets(v, out),
            }
        }
    }
    match &s.kind {
        St::Expr(e) | St::Unset(e) | St::Let(_, _, e) => out.push(e),
        St::Echo(v) => out.extend(v),
        St::Set(a, _, b) | St::Push(a, b) => out.extend([b, a]),
        St::Unpack(t, e) => {
            out.push(e);
            targets(t, out)
        }
        St::If(c, a, b) | St::Loop(c, a, b) => {
            out.push(c);
            a.iter().chain(b).for_each(|s| exprs(s, out))
        }
        St::Foreach(e, _, _, b) => {
            out.push(e);
            b.iter().for_each(|s| exprs(s, out))
        }
        St::Block(b) => b.iter().for_each(|s| exprs(s, out)),
        St::Return(e) => out.extend(e),
        St::Break | St::Continue => {}
    }
}
thread_local! {
    /// Whether there is any `&$x` in the program, since looking for them takes time.
    pub static MUTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Adds the variables that `&$x` hands out somewhere in this.
pub fn handed(e: &Expr, out: &mut Vec<String>) {
    if !MUTS.get() {
        return;
    }
    if let Ex::Mut(n) = &e.kind {
        out.push(n.clone())
    }
    kids(e).into_iter().for_each(|e| handed(e, out));
}
pub fn hands_out(e: &Expr) -> bool {
    MUTS.get() && (matches!(e.kind, Ex::Mut(_)) || kids(e).into_iter().any(hands_out))
}
/// Whether something is worked out before a call that changes a variable, and is used after it.
pub fn crossed(e: &Expr) -> bool {
    if !hands_out(e) {
        return false;
    }
    let kids = kids(e);
    let apart = matches!(e.kind, Ex::Bin("&&" | "||" | "??", ..) | Ex::Cond(..) | Ex::Match(..) | Ex::Receive(..) | Ex::Lambda(_));
    !apart && crossing(&kids) || kids.into_iter().any(crossed)
}
pub fn crossing(all: &[&Expr]) -> bool {
    let fixed = |e: &Expr| matches!(e.kind, Ex::Int(_) | Ex::Float(_) | Ex::Bool(_) | Ex::Null | Ex::Mut(_));
    match all.iter().rposition(|e| !matches!(e.kind, Ex::Mut(_)) && hands_out(e)) {
        Some(last) => all[..last].iter().any(|e| !fixed(e)),
        None => false,
    }
}

/// Adds the names of the variables that these statements assign to.
pub fn assigned(stmts: &[Stmt], out: &mut std::collections::HashSet<String>) {
    fn root(e: &Expr) -> Option<&String> {
        match &e.kind {
            Ex::Var(n) => Some(n),
            Ex::Field(b, _) | Ex::Index(b, _) => root(b),
            _ => None,
        }
    }
    fn targets(all: &[Target], out: &mut std::collections::HashSet<String>) {
        for t in all {
            match &t.to {
                To::Skip => {}
                To::Place(e) => out.extend(root(e).cloned()),
                To::Parts(v) => targets(v, out),
            }
        }
    }
    fn body(b: &Body, out: &mut std::collections::HashSet<String>) {
        if let Body::Block(s) = b {
            assigned(s, out)
        }
    }
    for s in stmts {
        if MUTS.get() {
            let mut all = Vec::new();
            exprs(s, &mut all);
            let mut names = Vec::new();
            all.into_iter().for_each(|e| handed(e, &mut names));
            out.extend(names)
        }
        match &s.kind {
            St::Let(_, n, _) => {
                out.insert(n.clone());
            }
            St::Unpack(t, _) => targets(t, out),
            St::Set(p, ..) | St::Push(p, _) | St::Unset(p) => out.extend(root(p).cloned()),
            St::If(_, a, b) | St::Loop(_, a, b) => {
                assigned(a, out);
                assigned(b, out);
            }
            St::Foreach(_, _, _, b) | St::Block(b) => assigned(b, out),
            St::Expr(Expr { kind: Ex::Match(_, arms), .. }) => arms.iter().for_each(|a| body(&a.body, out)),
            St::Expr(Expr { kind: Ex::Receive(arms, after), .. }) => {
                arms.iter().for_each(|a| body(&a.body, out));
                if let Some(a) = after {
                    body(&a.1, out)
                }
            }
            _ => {}
        }
    }
}
