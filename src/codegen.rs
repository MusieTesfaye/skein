//! Checks the types and writes C in one pass. The C compiler then turns that into machine code.
//!
//! How values are owned: an expression gives a `Val`. When `own` is set, whoever uses it has to pass the
//! reference on or drop it. Otherwise it borrows from a variable, which is safe because no expression
//! can assign to a variable of the function it is in: assignments are statements.

use crate::ast::*;
use crate::lexer::{err, Error};
use crate::names::{last, owner, visible};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

type Res<T> = Result<T, Error>;

#[derive(Debug, Clone)]
struct Val {
    c: String,
    ty: Ty,
    own: bool,
}

#[derive(Clone)]
struct Local {
    name: String,
    c: String,
    ty: Ty,
    /// A parameter with `&`: it belongs to the caller.
    lent: bool,
}

#[derive(Clone)]
struct Loop {
    /// How many scopes there were outside the loop's body.
    depth: usize,
    id: usize,
    breaks: bool,
}

/// The text of all files after one another. The standard library is the first.
pub struct Source {
    pub text: String,
    /// Where each file starts, and its name.
    pub files: Vec<(usize, String)>,
}
impl Source {
    /// Where `std.skein` ends.
    pub fn std_end(&self) -> usize {
        self.files.get(1).map_or(self.text.len(), |f| f.0)
    }
}

/// A function that has to be written, with its name in C.
#[derive(Clone)]
struct Job {
    name: String,
    this: Option<Ty>,
    func: Rc<Func>,
    /// Which parameters are always the same function: their number, and that of the function.
    direct: Vec<(usize, usize)>,
    /// How many functions like that call each other to get here. There is a limit, since each call can write a new one.
    depth: usize,
}

/// An array in a variable that keeps its length in a loop. What C would otherwise read again in every round is in
/// variables of its own: the items, their number, and whether nothing else uses the array (0 if that is not known).
#[derive(Clone)]
struct Steady {
    c: String,
    d: String,
    len: String,
    only: String,
    /// How many items there is room for, if some are added in the loop. Then the length changes, but nowhere else.
    cap: Option<String>,
}
/// `$a[$i]` in a loop that changes neither, where the parts of that array are kept in variables from the first use on.
#[derive(Clone)]
struct Row {
    array: String,
    index: String,
    d: String,
    len: String,
    had: usize,
}
/// A struct that was looked up in a steady array and is still in that place.
#[derive(Clone)]
struct Item {
    array: String,
    index: String,
    ptr: String,
    /// Nothing else uses it.
    only: bool,
}

/// A loop that counts, for which there are two versions of its body: a careful one, and one that runs FAST_ROUNDS at a time
/// after it was looked at whether anything can go wrong in them. In that one no index is outside of its array, no sum gets too
/// large, and no other process waits for its turn, so nothing of this is looked at in it.
///
/// The body is only written once. What is different is between marks: see `alt`.
#[derive(Clone, Default)]
struct Fast {
    /// The variable that counts, in C.
    var: String,
    /// What the body assigns to.
    changed: HashSet<String>,
    /// Variables that only are there inside of it.
    inside: Vec<String>,
    /// Lengths in C that the variable has to stay below, after this is added to it.
    limits: Vec<(String, i64)>,
    /// What has to be true before.
    needs: Vec<String>,
    /// What to do before that.
    before: String,
    /// The largest numbers that some variables can have, as a number of bits.
    bits: HashMap<String, u32>,
    /// The ints from outside of the loop that it only ever adds something to.
    totals: HashSet<String>,
    /// Sums whose size was looked at, and those where that is not enough.
    sums: HashSet<String>,
    bad: HashSet<String>,
}
const FAST_ROUNDS: i64 = 1024;
fn alt(slow: impl std::fmt::Display, fast: impl std::fmt::Display) -> String {
    format!("\u{1}{slow}\u{2}{fast}\u{3}")
}
/// One of the two versions.
fn version(code: &str, fast: bool) -> String {
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some((plain, more)) = rest.split_once('\u{1}') {
        let (slow, more) = more.split_once('\u{2}').unwrap();
        let (quick, more) = more.split_once('\u{3}').unwrap();
        out += plain;
        out += if fast { quick } else { slow };
        rest = more;
    }
    out + rest
}
/// What a body like those of `brief` assigns to in another way than with `+=` and the like.
fn replaced(b: &[Stmt], names: &mut HashSet<String>) {
    for s in b {
        match &s.kind {
            St::Let(_, n, _) => drop(names.insert(n.clone())),
            St::If(_, a, b) => {
                replaced(a, names);
                replaced(b, names);
            }
            St::Block(b) => replaced(b, names),
            _ => {}
        }
    }
}
/// Whether working this out takes a moment, does nothing else, and calls no function of the program.
fn simple(e: &Expr) -> bool {
    let all = |e: &[Expr]| e.iter().all(simple);
    match &e.kind {
        Ex::Int(_) | Ex::Big(_) | Ex::Float(_) | Ex::Bool(_) | Ex::Null | Ex::Var(_) | Ex::Const(_) => true,
        Ex::Str(p) => p.iter().all(|p| matches!(p, Piece::Lit(_))),
        Ex::Call(n, a) => matches!(n.as_str(), "count" | "strlen" | "ord" | "abs" | "min" | "max" | "sqrt" | "floor" | "intdiv" | "intval" | "floatval" | "chr") && all(a),
        Ex::New(_, a) => a.iter().all(|a| simple(&a.1)),
        Ex::Field(a, _) | Ex::Not(a) | Ex::Flip(a) | Ex::Neg(a) => simple(a),
        Ex::With(a, b) => simple(a) && b.iter().all(|b| simple(&b.1)),
        Ex::Index(a, b) => simple(a) && simple(b),
        Ex::Bin(op, a, b) => *op != "." && simple(a) && simple(b),
        Ex::Cond(a, b, c) => simple(a) && simple(b) && simple(c),
        _ => false,
    }
}
/// Gives a variable in a `simple` expression another name.
fn rename(e: &mut Expr, from: &str, to: &str) {
    let on = |e: &mut Expr| rename(e, from, to);
    match &mut e.kind {
        Ex::Var(n) if n == from => *n = to.into(),
        Ex::Call(_, a) => a.iter_mut().for_each(on),
        Ex::New(_, a) => a.iter_mut().for_each(|a| on(&mut a.1)),
        Ex::Field(a, _) | Ex::Not(a) | Ex::Flip(a) | Ex::Neg(a) => on(a),
        Ex::With(a, b) => {
            on(a);
            b.iter_mut().for_each(|b| on(&mut b.1))
        }
        Ex::Index(a, b) | Ex::Bin(_, a, b) => {
            on(a);
            on(b)
        }
        Ex::Cond(a, b, c) => [a, b, c].into_iter().for_each(|e| on(e)),
        _ => {}
    }
}
/// Whether a loop body only does what takes a moment, so that a thousand rounds are nothing to wait for.
fn brief(b: &[Stmt]) -> bool {
    b.iter().all(|s| match &s.kind {
        St::Let(_, _, e) => simple(e),
        St::Set(p, op, e) => *op != Some(".") && simple(p) && simple(e),
        St::Push(p, e) => simple(p) && simple(e),
        St::If(c, a, b) => simple(c) && brief(a) && brief(b),
        St::Block(b) => brief(b),
        St::Return(e) => e.iter().all(simple),
        St::Break | St::Continue => true,
        _ => false,
    })
}
/// Whether something in a `brief` body goes elsewhere than to its end.
fn leaves(b: &[Stmt]) -> bool {
    b.iter().any(|s| match &s.kind {
        St::Return(_) | St::Break | St::Continue => true,
        St::If(_, a, b) => leaves(a) || leaves(b),
        St::Block(b) => leaves(b),
        _ => false,
    })
}
/// `fn($x) => ...` without a type and with a `simple` body: the name, and the body.
fn small_lambda(e: &Expr) -> Option<(&str, &Expr)> {
    let Ex::Lambda(l) = &e.kind else { return None };
    match (&l.params[..], &l.ret, &l.body) {
        ([(None, n)], None, Body::Expr(b)) if simple(b) => Some((n, b)),
        _ => None,
    }
}

/// How many columns `Gen::columns` works out at once.
const LANES: i64 = 8;
/// An index in there: with the inner or the outer variable, or the same all the time.
enum At {
    Inner(i64),
    Outer(i64),
    Same(String),
}
struct Lanes {
    outer: String,
    inner: String,
    changed: HashSet<String>,
    /// Values by name, and whether they are different for each column.
    values: HashMap<String, (String, bool)>,
    /// What is done before the inner loop, and in it.
    setup: String,
    rounds: String,
    /// The inner variable stays below these after something is added.
    limits: Vec<(String, i64)>,
}

#[derive(Clone)]
pub struct Gen {
    fast: Option<Fast>,
    /// Where the lines start, and in which files.
    lines: Vec<usize>,
    files: Vec<usize>,
    std_end: usize,
    units: Vec<Unit>,
    funcs: HashMap<String, Rc<Func>>,
    structs: HashMap<String, Rc<Struct>>,
    enums: HashMap<String, Rc<Enum>>,
    interfaces: HashMap<String, Rc<Interface>>,
    /// The types that are used as an interface, for each by its name in C, and the methods that are called that way.
    impls: HashMap<String, Vec<Ty>>,
    called: std::collections::BTreeMap<String, (Ty, Vec<Func>)>,
    consts: HashMap<String, Expr>,
    /// The type parameters that may be used in the declaration that is being checked.
    generics: Vec<String>,
    /// What they have to implement.
    bounds: HashMap<String, Vec<Ty>>,
    jobs: Vec<Job>,
    asked: HashSet<String>,
    /// Closures that were written on the way.
    protos: String,
    code: String,
    /// Every type that is used, by its name in C.
    types: Vec<(String, Ty)>,
    seen: HashSet<String>,
    literals: HashMap<String, usize>,
    spawned: std::collections::BTreeMap<String, Rc<Func>>,
    data: String,
    out: String,
    n: usize,
    // Of the function that is being written:
    ret: Ty,
    receives: Option<Ty>,
    scopes: Vec<Vec<Local>>,
    loops: Vec<Loop>,
    /// Nullable variables, by name in C, that are known not to be null here.
    known: HashSet<String>,
    steady: Vec<Steady>,
    rows: Vec<Row>,
    items: Vec<Item>,
    /// Texts of one byte, by name in C, and where that byte is as a number.
    chars: HashMap<String, String>,
    /// Variables, by name in C, that hold a function which is known, so that calling it needs no pointer.
    direct: HashMap<String, usize>,
    depth: usize,
    /// The functions as values that were made, by the variable in C that they are in.
    made: HashMap<String, usize>,
    /// In a statement where a call changes a variable while values that were read before it still wait to be used. All
    /// of them are kept apart then.
    guard: bool,
}

/// Structs up to this many bytes that hold nothing but numbers and the like are values in C, as an int is: they need no
/// memory of their own, and an array has them one after another. Nobody can tell, since values are never shared.
const FLAT: usize = 64;

thread_local! {
    static STRUCTS: std::cell::RefCell<HashMap<String, Rc<Struct>>> = Default::default();
    /// The size and the alignment of those that were asked for, by name in C, or none if they are not such a struct.
    static SIZES: std::cell::RefCell<HashMap<String, Option<(usize, usize)>>> = Default::default();
}
fn flat_size(t: &Ty) -> Option<(usize, usize)> {
    match t {
        Ty::Bool => Some((1, 1)),
        Ty::Num(bits, _) => Some((*bits as usize / 8, *bits as usize / 8)),
        Ty::F32 => Some((4, 4)),
        Ty::Int | Ty::Float | Ty::Pid(_) => Some((8, 8)),
        Ty::Opt(t) => flat_size(t).map(|(size, align)| (size + align, align)),
        Ty::Named(n, a) => {
            let m = mangle(t);
            if let Some(known) = SIZES.with_borrow(|s| s.get(&m).copied()) {
                return known;
            }
            // One that holds itself finds this, and is a block of memory.
            SIZES.with_borrow_mut(|s| s.insert(m.clone(), None));
            let s = STRUCTS.with_borrow(|s| s.get(n).cloned()).filter(|s| s.handle.is_none() && !s.sealed && !s.fields.is_empty())?;
            let types: Subst = s.generics.iter().cloned().zip(a.iter().cloned()).collect();
            let (mut size, mut align) = (0usize, 1);
            for (t, _) in &s.fields {
                let (n, a) = flat_size(&t.subst(&types))?;
                size = size.next_multiple_of(a) + n;
                align = align.max(a);
            }
            let r = Some((size.next_multiple_of(align), align)).filter(|r| r.0 <= FLAT);
            SIZES.with_borrow_mut(|s| s.insert(m, r));
            r
        }
        _ => None,
    }
}
/// How C gets to the fields of a struct.
fn dot(t: &Ty) -> &'static str {
    if heap(t) { "->" } else { "." }
}

fn heap(t: &Ty) -> bool {
    match t {
        Ty::Named(..) => flat_size(t).is_none(),
        Ty::Str | Ty::Arr(_) | Ty::Map(..) | Ty::Fn(..) => true,
        Ty::Opt(t) => heap(t),
        _ => false,
    }
}

/// A full name as a part of one in C.
fn in_c(name: &str) -> String {
    name.replace('\\', "$N").replace("::", "$S")
}

const U64: Ty = Ty::Num(64, false);

/// Any type of whole numbers.
fn whole(t: &Ty) -> bool {
    matches!(t, Ty::Int | Ty::Num(..))
}
fn number(t: &Ty) -> bool {
    whole(t) || matches!(t, Ty::Float | Ty::F32)
}
/// The type that a value of this one is calculated with.
fn wide(t: &Ty) -> Ty {
    match t {
        Ty::Num(bits, _) if *bits < 64 => Ty::Int,
        Ty::F32 => Ty::Float,
        t => t.clone(),
    }
}
/// The number, if this is one that was written in the program.
fn literal_of(v: &Val) -> Option<i128> {
    match v.c.strip_suffix(')')?.split_once("INT64_C(")? {
        ("" | "U", n) => n.parse().ok(),
        _ => None,
    }
}
fn holds(t: &Ty, n: i128) -> bool {
    match t {
        Ty::Int => i64::try_from(n).is_ok(),
        Ty::Num(bits, true) => (-(1i128 << (bits - 1))..1i128 << (bits - 1)).contains(&n),
        Ty::Num(bits, false) => (0..1i128 << bits).contains(&n),
        _ => false,
    }
}
/// The one of two types of whole numbers that has all numbers of the other, with a number that is written out counting as
/// any that has it.
fn larger(a: &Val, b: &Val) -> Option<Ty> {
    let covers = |t: &Ty, v: &Val| match (t, &v.ty) {
        (t, s) if t == s => true,
        (t, _) if literal_of(v).is_some() => holds(t, literal_of(v).unwrap()),
        (Ty::Num(n, x), Ty::Num(m, y)) => n > m && (*x || !*y),
        (Ty::Int, Ty::Num(m, _)) => *m < 64,
        _ => false,
    };
    // `$small + 1` stays with the type of the variable.
    if literal_of(a).is_none() && covers(&a.ty, b) {
        return Some(a.ty.clone());
    }
    if covers(&b.ty, a) { Some(b.ty.clone()) } else { covers(&a.ty, b).then(|| a.ty.clone()) }
}

fn mangle(t: &Ty) -> String {
    match t {
        Ty::Num(bits, sign) => format!("{}{bits}", if *sign { "i" } else { "u" }),
        Ty::F32 => "f32".into(),
        Ty::Int => "int".into(),
        Ty::Float => "float".into(),
        Ty::Bool => "bool".into(),
        Ty::Str => "string".into(),
        Ty::Pid(_) => "pid".into(),
        Ty::Ref(t) => format!("ref_{}", mangle(t)),
        Ty::Arr(t) => format!("arr_{}", mangle(t)),
        Ty::Map(k, v) => format!("map_{}_{}", mangle(k), mangle(v)),
        Ty::Opt(t) => format!("opt_{}", mangle(t)),
        // `$` cannot be in a name, so what is built from this never clashes with another type.
        Ty::Named(n, a) if a.is_empty() => format!("N_{}$", in_c(n)),
        Ty::Named(n, a) => format!("N_{}$L{}$R", in_c(n), a.iter().map(mangle).collect::<Vec<_>>().join("$C")),
        Ty::Fn(..) => "clo".into(),
        Ty::Void | Ty::Never | Ty::Null => "void".into(),
    }
}

pub fn show(t: &Ty) -> String {
    match t {
        Ty::Num(..) | Ty::F32 => mangle(t),
        Ty::Named(n, a) if n == "__Wide" => show(&a[0]),
        Ty::Int => "int".into(),
        Ty::Float => "float".into(),
        Ty::Bool => "bool".into(),
        Ty::Str => "string".into(),
        Ty::Void => "void".into(),
        Ty::Null => "null".into(),
        Ty::Never => "never".into(),
        Ty::Arr(t) => format!("array<{}>", show(t)),
        Ty::Map(k, v) => format!("array<{}, {}>", show(k), show(v)),
        Ty::Opt(t) => format!("?{}", show(t)),
        Ty::Pid(t) => format!("Pid<{}>", show(t)),
        Ty::Ref(t) => format!("&{}", show(t)),
        Ty::Named(n, a) if a.is_empty() => n.split('\'').next().unwrap().into(),
        Ty::Named(n, a) => format!("{n}<{}>", a.iter().map(show).collect::<Vec<_>>().join(", ")),
        Ty::Fn(a, t) => format!("fn({}): {}", a.iter().map(show).collect::<Vec<_>>().join(", "), show(t)),
    }
}

pub const BUILTINS: &[&str] = &[
    "count", "strlen", "intdiv", "sqrt", "floor", "abs", "min", "max", "intval", "floatval", "parse_int", "substr",
    "str_contains", "str_repeat", "strtoupper", "strtolower", "explode", "implode", "isset", "time_ms", "sleep_ms",
    "send", "self", "monitor", "panic", "exit", "assert", "kill", "link", "own", "ord", "chr", "parse_float", "pow", "exp", "log",
    "sin", "cos", "tan", "atan2", "random_int", "unix_time",
];

/// A type parameter of the standard library. No program can have a type with this name.
fn std_generic(g: &str) -> String {
    format!("{g}'")
}

pub fn compile(src: &Source, prog: Program, links: &mut Links) -> Result<String, Vec<Error>> {
    let mut g = Gen {
        fast: None,
        lines: std::iter::once(0).chain(src.text.match_indices('\n').map(|(i, _)| i + 1)).collect(),
        files: src.files.iter().map(|f| f.0).collect(),
        std_end: src.std_end(),
        units: Vec::new(),
        funcs: HashMap::new(),
        structs: HashMap::new(),
        enums: HashMap::new(),
        interfaces: HashMap::new(),
        impls: HashMap::new(),
        called: Default::default(),
        bounds: HashMap::new(),
        consts: HashMap::new(),
        generics: Vec::new(),
        jobs: Vec::new(),
        asked: HashSet::new(),
        protos: String::new(),
        code: String::new(),
        types: Vec::new(),
        seen: HashSet::new(),
        literals: HashMap::new(),
        spawned: Default::default(),
        data: String::new(),
        out: String::new(),
        n: 0,
        ret: Ty::Void,
        receives: None,
        scopes: Vec::new(),
        loops: Vec::new(),
        known: HashSet::new(),
        steady: Vec::new(),
        rows: Vec::new(),
        chars: HashMap::new(),
        items: Vec::new(),
        direct: HashMap::new(),
        depth: 0,
        made: HashMap::new(),
        guard: false,
    };
    let start = format!("f_{}", in_c(&prog.main));
    let declared = g.declare(prog, &start);
    STRUCTS.set(g.structs.clone());
    SIZES.take();
    if let Err(e) = declared {
        return Err(vec![e]);
    }
    links.main = g.funcs.contains_key(&start);
    let mut errors = g.check_open();
    let mut protos = String::new();
    let mut code = String::new();
    while let Some(job) = g.jobs.pop() {
        if g.asked.len() > 20_000 {
            errors.push(Error { pos: job.func.pos, msg: "this generic function calls itself with ever new types".into() });
            break;
        }
        match g.func(&job) {
            Ok((proto, body)) => {
                let _ = writeln!(protos, "{proto};");
                code += &body;
            }
            Err(e) => errors.push(e),
        }
    }
    if !errors.is_empty() {
        errors.sort_by_key(|e| e.pos);
        errors.dedup_by(|a, b| a.pos == b.pos); // a generic function has the same one in each version
        return Err(errors);
    }
    code += &g.dispatchers(&mut protos);
    for (name, f) in std::mem::take(&mut g.spawned) {
        let _ = writeln!(protos, "static void s_{name}(Proc *p);");
        let _ = writeln!(code, "static void s_{name}(Proc *p) {{");
        for (i, (t, _)) in f.params.iter().enumerate() {
            let c = g.cty(t);
            let _ = writeln!(code, "{c} a{i} = dec_{}(p);", mangle(t));
        }
        let args = (0..f.params.len()).map(|i| format!("a{i}")).collect::<Vec<_>>().join(", ");
        let _ = writeln!(code, "rt_done_in(p);\n{name}({args});");
        for (i, (t, _)) in f.params.iter().enumerate() {
            let _ = writeln!(code, "rel_{}(p, a{i});", mangle(t));
        }
        code += "}\n";
    }
    let exports = g.exports(&mut links.header);
    let main = if !links.main { String::new() } else if g.funcs[&start].params.is_empty() { format!("{start}();") } else { format!("N_System$ *sys = l_system(); {start}(sys); rel_N_System$(p, sys);") };
    let types = g.type_code();
    // A library has no start of its own: see rt_enter.
    let end = if links.main {
        format!(
            "static void s_main(Proc *p) {{ {main}\n\
             #ifdef RT_CHECK\nif (p->live) {{ fprintf(stderr, \"LEAK: main kept %ld bytes\\n\", (long)p->live); _exit(3); }}\n#endif\n\
             fflush(stdout); _exit(0); }}\nint main(int argc, char **argv) {{ rt_main(argc, argv, s_main); }}\n"
        )
    } else {
        String::new()
    };
    let files: String = src.files.iter().map(|f| format!("{:?}, ", f.1)).collect();
    Ok(format!(
        "register Proc *p __asm__(\"r15\");\nconst char *const rt_files[] = {{ {files} }};\n{types}\n{}\n{protos}\n{}\n{}\n{code}\n{exports}\n{end}",
        g.data, g.protos, g.code
    ))
}

impl Gen {
    // ---- Functions that C can call ----

    /// The functions that are marked with `export`, and what a header says about them.
    fn exports(&mut self, header: &mut String) -> String {
        let mut all: Vec<_> = self.funcs.iter().filter(|f| f.1.export).map(|(c, f)| (c.clone(), f.clone())).collect();
        all.sort_by_key(|f| f.1.pos);
        let mut code = String::new();
        if !all.is_empty() {
            code += "static bool rt_hosted = true;\n";
        }
        for (c, f) in all {
            let name = f.name.rsplit('\\').next().unwrap();
            let c_ty = |t: &Ty, ret: bool| match t {
                Ty::Str => if ret { "char *".into() } else { "const char *".to_string() },
                Ty::Opt(_) => if ret { "char *".into() } else { "const char *".into() },
                t => cty(t) + " ",
            };
            let system = f.params.first().is_some_and(|p| matches!(&p.0, Ty::Named(n, _) if n == "System"));
            let params = &f.params[system as usize..];
            let list = |names: bool| match params {
                [] => "void".into(),
                _ => params.iter().enumerate().map(|(i, (t, n))| c_ty(t, false) + &if names { n.clone() } else { format!("a{i}") }).collect::<Vec<_>>().join(", "),
            };
            let _ = writeln!(header, "{}{name}({});{}", c_ty(&f.ret, true), list(true), if heap(&f.ret) { "  // free() what it gives" } else { "" });
            let fields: String = params.iter().enumerate().map(|(i, p)| format!("{}a{i}; ", c_ty(&p.0, false))).collect();
            let ret = c_ty(&f.ret, true);
            let none = f.ret == Ty::Void;
            let _ = writeln!(code, "struct x_{name} {{ char none; {fields}{} }};", if none { String::new() } else { format!("{ret}r;") });
            let _ = writeln!(code, "static void x_{name}$run(void *a) {{ struct x_{name} *x = a;");
            let mut args = Vec::new();
            if system {
                code += "N_System$ *sys = l_system();\n";
                args.push("sys".to_string());
            }
            for (i, (t, _)) in params.iter().enumerate() {
                let get = match t {
                    Ty::Str => format!("rt_from_c(p, x->a{i})"),
                    Ty::Opt(_) => format!("x->a{i} ? rt_from_c(p, x->a{i}) : NULL"),
                    _ => format!("x->a{i}"),
                };
                let _ = writeln!(code, "{} b{i} = {get};", cty(t));
                args.push(format!("b{i}"));
            }
            let _ = writeln!(code, "{}{c}({});", if none { String::new() } else { format!("{} r = ", cty(&f.ret)) }, args.join(", "));
            match &f.ret {
                Ty::Void => {}
                Ty::Str => code += "x->r = rt_to_c(p, r); rel_string(p, r);\n",
                Ty::Opt(_) => code += "x->r = r ? rt_to_c(p, r) : NULL; if (r) rel_string(p, r);\n",
                _ => code += "x->r = r;\n",
            }
            if system {
                code += "rel_N_System$(p, sys);\n";
            }
            for (i, (t, _)) in params.iter().enumerate().filter(|(_, p)| heap(&p.0)) {
                let _ = writeln!(code, "rel_{}(p, b{i});", mangle(t));
            }
            let set: String = (0..params.len()).map(|i| format!(".a{i} = a{i}, ")).collect();
            // Under a name of its own here, since a header of C may have the same.
            let _ = writeln!(
                code,
                "}}\n__attribute__((visibility(\"default\"))) {ret}x_{name}$c({0}) __asm__(\"{name}\");\n{ret}x_{name}$c({0}) {{ struct x_{name} x = {{ {set}}}; rt_enter(x_{name}$run, &x, \"{name}\"); {1}}}",
                list(false),
                if none { "" } else { "return x.r; " }
            );
        }
        code
    }
    fn exported(&self, f: &Func) -> Res<()> {
        let plain = |t: &Ty| matches!(t, Ty::Int | Ty::Float | Ty::Bool | Ty::Num(..) | Ty::F32 | Ty::Str) || matches!(t, Ty::Opt(t) if **t == Ty::Str);
        if !f.generics.is_empty() || f.receives.is_some() {
            return err(f.pos, "a function for C cannot have type parameters or receive messages");
        }
        for (i, (t, n)) in f.params.iter().enumerate() {
            if !plain(t) && !(i == 0 && matches!(t, Ty::Named(n, _) if n == "System")) {
                return err(f.pos, format!("C cannot give `${n}` to this function: numbers, bool, string and ?string are possible, not {}", show(t)));
            }
        }
        if f.ret != Ty::Void && !plain(&f.ret) {
            return err(f.pos, format!("this function cannot give {} to C: numbers, bool, string and ?string are possible", show(&f.ret)));
        }
        let name = f.name.rsplit('\\').next().unwrap();
        // What the runtime calls would be this function instead of the one in the C library.
        let call = format!("{name}(");
        let taken = name == "main" || include_str!("runtime.c").match_indices(&call).any(|(i, _)| {
            !include_str!("runtime.c")[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        });
        if taken || !name.is_ascii() || self.funcs.values().any(|g| g.export && g.pos != f.pos && g.name.rsplit('\\').next() == Some(name)) {
            return err(f.pos, format!("`{name}` cannot be the name of a function for C: it is in use there"));
        }
        Ok(())
    }

    // ---- Declarations ----

    fn declare(&mut self, prog: Program, start: &str) -> Res<()> {
        self.units = prog.units;
        for Const { name: n, value, pos, .. } in prog.consts {
            if self.consts.insert(n.clone(), value).is_some() {
                return err(pos, format!("`{n}` is declared twice"));
            }
        }
        let std_end = self.std_end;
        let rename = |generics: &mut Vec<String>, pos: usize| -> Subst {
            if pos >= std_end {
                return Subst::new();
            }
            let new: Vec<String> = generics.iter().map(|g| std_generic(g)).collect();
            let m = generics.iter().cloned().zip(new.iter().map(|g| Ty::Named(g.clone(), Vec::new()))).collect();
            *generics = new;
            m
        };
        let whole = |name: &str, generics: &[String]| Ty::Named(name.into(), generics.iter().map(|g| Ty::Named(g.clone(), Vec::new())).collect());
        let method = |f: &Func, m: &Subst| Func { generics: f.generics.clone(), ..f.subst(m) };
        let mut interfaces = prog.interfaces;
        for i in &mut interfaces {
            let m = rename(&mut i.generics, i.pos);
            i.bounds.iter_mut().flatten().chain(&mut i.extends).for_each(|t| *t = t.subst(&m));
            i.methods.iter_mut().for_each(|f| *f = method(f, &m));
        }
        self.declare_interfaces(&interfaces)?;
        // Static methods are functions, with a name such as `Point::origin`.
        let mut fixed: Vec<Func> = Vec::new();
        let mut lift = |name: &str, generics: &[String], bounds: &[Vec<Ty>], methods: &mut Vec<Func>| -> Res<()> {
            for f in std::mem::take(methods) {
                if !f.fixed {
                    methods.push(f);
                    continue;
                }
                if !f.generics.is_empty() {
                    return err(f.pos, "a method cannot have type parameters of its own: write a function");
                }
                fixed.push(Func { name: format!("{name}::{}", f.name), generics: generics.to_vec(), bounds: bounds.to_vec(), ..f });
            }
            if let Some(m) = methods.iter().find(|m| fixed.iter().any(|f| f.name == format!("{name}::{}", m.name))) {
                return err(m.pos, format!("`{name}` has two methods named `{}`", m.name));
            }
            Ok(())
        };
        let mut structs = prog.structs;
        for s in &mut structs {
            let mut m = rename(&mut s.generics, s.pos);
            m.insert("self".into(), whole(&s.name, &s.generics));
            s.fields.iter_mut().for_each(|f| f.0 = f.0.subst(&m));
            s.bounds.iter_mut().flatten().chain(&mut s.implements).for_each(|t| *t = t.subst(&m));
            s.methods.iter_mut().for_each(|f| *f = method(f, &m));
            lift(&s.name, &s.generics, &s.bounds, &mut s.methods)?;
            self.inherit(&s.name, s.pos, &mut s.implements, &mut s.methods, &m["self"])?;
        }
        let mut enums = prog.enums;
        for e in &mut enums {
            let mut m = rename(&mut e.generics, e.pos);
            m.insert("self".into(), whole(&e.name, &e.generics));
            e.bounds.iter_mut().flatten().chain(&mut e.implements).for_each(|t| *t = t.subst(&m));
            e.methods.iter_mut().for_each(|f| *f = method(f, &m));
            lift(&e.name, &e.generics, &e.bounds, &mut e.methods)?;
            self.inherit(&e.name, e.pos, &mut e.implements, &mut e.methods, &m["self"])?;
            e.cases.iter_mut().flat_map(|c| &mut c.1).for_each(|f| f.0 = f.0.subst(&m));
        }
        let mut funcs = prog.funcs;
        for f in &mut funcs {
            let mut generics = f.generics.clone();
            let m = rename(&mut generics, f.pos);
            let bounds = f.bounds.iter().map(|b| b.iter().map(|t| t.subst(&m)).collect()).collect();
            *f = Func { generics, bounds, ..f.subst(&m) };
        }
        funcs.append(&mut fixed);
        let structs: Vec<_> = structs.into_iter().map(Rc::new).collect();
        let enums: Vec<_> = enums.into_iter().map(Rc::new).collect();
        let funcs: Vec<_> = funcs.into_iter().map(Rc::new).collect();
        for s in &structs {
            if self.interfaces.contains_key(&s.name) || self.structs.insert(s.name.clone(), s.clone()).is_some() {
                return err(s.pos, format!("`{}` is declared twice, or is in the standard library", s.name));
            }
        }
        for e in &enums {
            if self.interfaces.contains_key(&e.name) || self.structs.contains_key(&e.name) || self.enums.insert(e.name.clone(), e.clone()).is_some() {
                return err(e.pos, format!("`{}` is declared twice, or is in the standard library", e.name));
            }
        }
        for f in &funcs {
            if BUILTINS.contains(&f.name.as_str()) || last(&f.name).starts_with("__") {
                return err(f.pos, format!("`{}()` is built in, so choose another name", f.name));
            }
            if self.funcs.insert(self.function_name(f), f.clone()).is_some() {
                return err(f.pos, format!("`{}()` is declared twice", f.name));
            }
            self.within(&f.generics, &f.bounds, f.pos)?;
            self.signature(f)?;
        }
        for (g, pos) in structs.iter().flat_map(|s| s.generics.iter().map(move |g| (g, s.pos))).chain(enums.iter().flat_map(|e| e.generics.iter().map(move |g| (g, e.pos)))) {
            if self.is_type(g) {
                return err(pos, format!("`{g}` is a type already, so choose another name for the type parameter"));
            }
        }
        for s in &structs {
            self.within(&s.generics, &s.bounds, s.pos)?;
            let mut names = HashSet::new();
            for (t, n) in &s.fields {
                self.valid(t, s.pos)?;
                if !names.insert(n) {
                    return err(s.pos, format!("`{}` has two fields named `{n}`", s.name));
                }
            }
            self.methods(&s.name, &s.generics, s.pos, &s.implements, &s.methods)?;
        }
        for e in &enums {
            self.within(&e.generics, &e.bounds, e.pos)?;
            self.methods(&e.name, &e.generics, e.pos, &e.implements, &e.methods)?;
            let mut names = HashSet::new();
            for (n, fields) in &e.cases {
                if !names.insert(n) {
                    return err(e.pos, format!("`{}` has two cases named `{n}`", e.name));
                }
                for (t, _) in fields {
                    self.valid(t, e.pos)?;
                }
            }
            if e.cases.is_empty() {
                return err(e.pos, "an enum needs at least one case");
            }
        }
        for i in &interfaces {
            self.within(&i.generics, &i.bounds, i.pos)?;
            // In here `self` is some type.
            self.generics.push("self".into());
            for t in &i.extends {
                self.valid_bound(t, i.pos)?;
            }
            for m in &i.methods {
                self.signature(m)?;
            }
        }
        self.within(&[], &[], 0)?;
        match self.funcs.get(start) {
            None if self.funcs.values().any(|f| f.export) => {}
            None => return err(self.std_end, "there is no `function main()` to start with"),
            Some(m) if m.ret != Ty::Void || m.params.len() > 1 || m.params.iter().any(|p| p.0 != Ty::Named("System".into(), Vec::new())) => {
                return err(m.pos, "`main()` takes nothing or a `System`, and returns nothing")
            }
            Some(m) if !m.params.is_empty() => {
                let system = self.find("system", 0)?;
                self.need_func("l_system".into(), system, None);
            }
            _ => {}
        }
        for f in funcs.iter().filter(|f| f.export) {
            self.exported(f)?;
            if f.params.iter().any(|p| p.0 == Ty::Named("System".into(), Vec::new())) {
                let system = self.find("system", 0)?;
                self.need_func("l_system".into(), system, None);
            }
        }
        // All of the program is checked. From the standard library only what is used gets compiled.
        for f in funcs.iter().filter(|f| f.pos >= std_end && f.generics.is_empty()) {
            self.need_func(self.function_name(f), f.clone(), None);
        }
        for s in structs.iter().filter(|s| s.pos >= std_end && s.generics.is_empty()) {
            let t = Ty::Named(s.name.clone(), Vec::new());
            self.reg(&t);
            for m in &s.methods {
                self.need_func(format!("m_{}${}", mangle(&t), m.name), Rc::new(m.clone()), Some(t.clone()));
            }
        }
        for e in enums.iter().filter(|e| e.pos >= std_end && e.generics.is_empty()) {
            let t = Ty::Named(e.name.clone(), Vec::new());
            for m in &e.methods {
                self.need_func(format!("m_{}${}", mangle(&t), m.name), Rc::new(m.clone()), Some(t.clone()));
            }
        }
        Ok(())
    }
    // ---- Interfaces ----

    fn is_type(&self, name: &str) -> bool {
        self.structs.contains_key(name) || self.enums.contains_key(name) || self.interfaces.contains_key(name)
    }
    /// Goes into a declaration that has these type parameters.
    fn within(&mut self, generics: &[String], bounds: &[Vec<Ty>], pos: usize) -> Res<()> {
        self.generics = generics.to_vec();
        self.bounds = generics.iter().cloned().zip(bounds.iter().cloned()).collect();
        bounds.iter().flatten().try_for_each(|t| self.valid_bound(t, pos))
    }
    /// Puts what an interface gets from others into it, so that nothing else has to look for that.
    fn declare_interfaces(&mut self, all: &[Interface]) -> Res<()> {
        let raw: HashMap<&str, &Interface> = all.iter().map(|i| (i.name.as_str(), i)).collect();
        for i in all {
            let mut whole = i.clone();
            // The interfaces to take from, and the ones that led there.
            let mut todo: Vec<(Ty, Vec<&str>)> = i.extends.iter().rev().map(|t| (t.clone(), vec![i.name.as_str()])).collect();
            whole.extends.clear();
            let mut names = HashSet::new();
            for m in &i.methods {
                if !m.generics.is_empty() {
                    return err(m.pos, "a method cannot have type parameters of its own: write a function");
                }
                if m.receives.is_some() {
                    return err(m.pos, "a method cannot receive messages");
                }
                if !names.insert(&m.name) {
                    return err(m.pos, format!("`{}` has two methods named `{}`", i.name, m.name));
                }
            }
            while let Some((t, path)) = todo.pop() {
                let Ty::Named(n, args) = &t else { return err(i.pos, format!("{} is not an interface", show(&t))) };
                let Some(from) = raw.get(n.as_str()) else { continue }; // reported by `valid_bound()`
                if path.contains(&n.as_str()) {
                    return err(i.pos, format!("the interface `{n}` extends itself"));
                }
                if from.generics.len() != args.len() || whole.extends.contains(&t) {
                    whole.extends.push(t);
                    continue;
                }
                let m: Subst = from.generics.iter().cloned().zip(args.iter().cloned()).collect();
                for f in &from.methods {
                    let f = f.subst(&m);
                    match whole.methods.iter().find(|w| w.name == f.name) {
                        Some(w) if signature_of(w) != signature_of(&f) => {
                            return err(i.pos, format!("in `{}` this is `{}`, and in `{n}` it is `{}`", i.name, signature_of(w), signature_of(&f)));
                        }
                        Some(_) => {}
                        None => whole.methods.push(f),
                    }
                }
                let path: Vec<&str> = path.into_iter().chain([from.name.as_str()]).collect();
                todo.extend(from.extends.iter().rev().map(|t| (t.subst(&m), path.clone())));
                whole.extends.push(t);
            }
            if self.interfaces.insert(i.name.clone(), Rc::new(whole)).is_some() {
                return err(i.pos, format!("`{}` is declared twice, or is in the standard library", i.name));
            }
        }
        Ok(())
    }
    /// The interface behind a type, with its type parameters filled in.
    fn interface_of(&self, t: &Ty) -> Option<Rc<Interface>> {
        let Ty::Named(n, a) = t else { return None };
        let i = self.interfaces.get(n)?;
        if a.is_empty() || a.len() != i.generics.len() {
            return Some(i.clone());
        }
        let m: Subst = i.generics.iter().cloned().zip(a.iter().cloned()).collect();
        let mut i = (**i).clone();
        i.extends.iter_mut().for_each(|t| *t = t.subst(&m));
        i.methods.iter_mut().for_each(|f| *f = f.subst(&m));
        Some(Rc::new(i))
    }
    /// Gives a type the methods with a body of the interfaces that it implements, unless it has its own.
    fn inherit(&self, name: &str, pos: usize, implements: &mut Vec<Ty>, methods: &mut Vec<Func>, this: &Ty) -> Res<()> {
        let me: Subst = [("self".to_string(), this.clone())].into();
        let own = methods.len();
        let named = std::mem::take(implements);
        for t in &named {
            let Some(i) = self.interface_of(t) else {
                implements.push(t.clone()); // reported by `valid_bound()`
                continue;
            };
            for f in i.methods.iter().filter(|f| !f.open) {
                match methods.iter().position(|m| m.name == f.name) {
                    None => methods.push(f.subst(&me)),
                    Some(at) if at >= own && methods[at].pos != f.pos && !implements.contains(t) => {
                        return err(pos, format!("`{name}` gets a method `{}()` from more than one interface, so it needs its own", f.name));
                    }
                    _ => {}
                }
            }
            for t in std::iter::once(t).chain(&i.extends) {
                if !implements.contains(t) {
                    implements.push(t.clone());
                }
            }
        }
        Ok(())
    }
    /// Checks the methods of a struct or an enum, and that it has what its interfaces ask for.
    fn methods(&mut self, name: &str, generics: &[String], pos: usize, implements: &[Ty], methods: &[Func]) -> Res<()> {
        for t in implements {
            self.valid_bound(t, pos)?;
        }
        let mut names = HashSet::new();
        for m in methods {
            if !m.generics.is_empty() {
                return err(m.pos, "a method cannot have type parameters of its own: write a function");
            }
            self.signature(m)?;
            if m.receives.is_some() {
                return err(m.pos, "a method cannot receive messages");
            }
            if !names.insert(&m.name) {
                return err(m.pos, format!("`{name}` has two methods named `{}`", m.name));
            }
        }
        let me: Subst = [("self".to_string(), self.whole(name, generics))].into();
        for t in implements {
            for f in &self.interface_of(t).unwrap().methods {
                let want = signature_of(&f.subst(&me));
                let Some(m) = methods.iter().find(|m| m.name == f.name) else {
                    return err(pos, format!("`{name}` implements `{}`, so it needs `{want}`", show(t)));
                };
                if signature_of(m) != want {
                    return err(m.pos, format!("`{}` asks for `{want}`, but this is `{}`", show(t), signature_of(m)));
                }
                if m.private {
                    return err(m.pos, format!("`{}()` is asked for by `{}`, so it cannot be private", m.name, show(t)));
                }
            }
        }
        Ok(())
    }
    /// The methods of a struct or an enum.
    fn methods_of(&self, t: &Ty) -> Vec<Func> {
        match (self.struct_of(t), self.enum_of(t)) {
            (Some(s), _) => s.methods.clone(),
            (_, Some(e)) => e.methods.clone(),
            _ => Vec::new(),
        }
    }
    /// Whether a type has this interface.
    fn has(&self, t: &Ty, interface: &Ty) -> bool {
        if t == interface {
            return true;
        }
        if let Ty::Named(n, _) = t {
            if let Some(b) = self.bounds.get(n) {
                return b.iter().any(|b| b == interface || self.interface_of(b).is_some_and(|i| i.extends.contains(interface)));
            }
        }
        self.implements(t).contains(interface)
    }
    fn implements(&self, t: &Ty) -> Vec<Ty> {
        match (self.struct_of(t), self.interface_of(t)) {
            (Some(s), _) => s.implements.clone(),
            (_, Some(i)) => i.extends.clone(),
            _ => self.enum_of(t).map_or(Vec::new(), |e| e.implements.clone()),
        }
    }
    fn valid_bound(&self, t: &Ty, pos: usize) -> Res<()> {
        let Ty::Named(n, a) = t else { return err(pos, format!("{} is not an interface", show(t))) };
        let Some(i) = self.interfaces.get(n) else {
            let known = self.is_type(n) || self.generics.contains(n);
            return err(pos, if known { format!("`{}` is not an interface", show(t)) } else { format!("there is no interface `{n}`") });
        };
        if a.len() != i.generics.len() {
            return err(pos, format!("`{n}` takes {} types, not {}", i.generics.len(), a.len()));
        }
        a.iter().try_for_each(|t| self.valid(t, pos))?;
        self.bounded(&i.generics, &i.bounds, a, n, pos)
    }
    /// Checks that types have the interfaces that `what` needs them to have.
    fn bounded(&self, generics: &[String], bounds: &[Vec<Ty>], types: &[Ty], what: &str, pos: usize) -> Res<()> {
        let m: Subst = generics.iter().cloned().zip(types.iter().cloned()).collect();
        for ((g, b), t) in generics.iter().zip(bounds).zip(types) {
            for b in b {
                let b = b.subst(&m);
                if !self.has(t, &b) {
                    let g = g.trim_end_matches('\'');
                    return err(pos, format!("{} does not implement `{}`, which `{what}` needs for `{g}`", show(t), show(&b)));
                }
                self.valid_bound(&b, pos)?;
            }
        }
        Ok(())
    }
    /// Checks generic code on its own, where the bounds tell all that is known about its types, so that mistakes show
    /// before anyone uses it. This runs in a copy, and what it writes is thrown away. Code with a type parameter that
    /// has no bounds is only checked for the types that it is used with.
    fn check_open(&self) -> Vec<Error> {
        let mut jobs: Vec<Job> = Vec::new();
        let mut g = self.clone();
        let own = |pos: usize| pos >= self.std_end;
        let whole = |b: &[Vec<Ty>]| b.iter().all(|b| !b.is_empty());
        for f in self.funcs.values().filter(|f| own(f.pos) && !f.generics.is_empty() && whole(&f.bounds)) {
            let m = g.open_types(&f.generics, &f.bounds, f.pos);
            jobs.push(Job { name: "check".into(), this: None, func: Rc::new(f.subst(&m)), direct: Vec::new(), depth: 0 });
        }
        for s in self.structs.values().filter(|s| own(s.pos) && !s.generics.is_empty() && whole(&s.bounds)) {
            let m = g.open_types(&s.generics, &s.bounds, s.pos);
            let this = self.whole(&s.name, &s.generics).subst(&m);
            jobs.extend(s.methods.iter().map(|f| Job { name: "check".into(), this: Some(this.clone()), func: Rc::new(f.subst(&m)), direct: Vec::new(), depth: 0 }));
        }
        for e in self.enums.values().filter(|e| own(e.pos) && !e.generics.is_empty() && whole(&e.bounds)) {
            let m = g.open_types(&e.generics, &e.bounds, e.pos);
            let this = self.whole(&e.name, &e.generics).subst(&m);
            jobs.extend(e.methods.iter().map(|f| Job { name: "check".into(), this: Some(this.clone()), func: Rc::new(f.subst(&m)), direct: Vec::new(), depth: 0 }));
        }
        for i in self.interfaces.values().filter(|i| own(i.pos) && whole(&i.bounds)) {
            let mut m = g.open_types(&i.generics, &i.bounds, i.pos);
            let this = Ty::Named(format!("{}\'\'", i.name), Vec::new());
            g.open_type(&this, &[self.whole(&i.name, &i.generics).subst(&m)], i.pos);
            m.insert("self".into(), this.clone());
            jobs.extend(i.methods.iter().filter(|f| !f.open).map(|f| Job { name: "check".into(), this: Some(this.clone()), func: Rc::new(f.subst(&m)), direct: Vec::new(), depth: 0 }));
        }
        jobs.iter().filter_map(|j| g.func(j).err()).collect()
    }
    fn open_types(&mut self, generics: &[String], bounds: &[Vec<Ty>], pos: usize) -> Subst {
        let m: Subst = generics.iter().map(|g| (g.clone(), Ty::Named(format!("{g}\'\'{pos}\'"), Vec::new()))).collect();
        for (g, b) in generics.iter().zip(bounds) {
            let b: Vec<Ty> = b.iter().map(|t| t.subst(&m)).collect();
            self.open_type(&m[g], &b, pos);
        }
        m
    }
    /// A struct of which only is known what it implements.
    fn open_type(&mut self, t: &Ty, bounds: &[Ty], pos: usize) {
        let Ty::Named(name, _) = t else { return };
        let me: Subst = [("self".to_string(), t.clone())].into();
        let mut s = Struct {
            name: name.clone(), private: false, generics: Vec::new(), bounds: Vec::new(), implements: Vec::new(), sealed: false,
            fields: Vec::new(), hidden: Vec::new(), methods: Vec::new(), handle: None, pos,
        };
        for b in bounds {
            let Some(i) = self.interface_of(b) else { continue };
            s.implements.push(b.clone());
            s.implements.extend(i.extends.iter().cloned());
            s.methods.extend(i.methods.iter().map(|f| f.subst(&me)));
        }
        self.structs.insert(name.clone(), Rc::new(s));
    }
    /// The number that stands for `t` in a value of the type `interface`.
    fn case(&mut self, interface: &Ty, t: &Ty) -> usize {
        self.reg(interface);
        self.reg(t);
        let m = mangle(interface);
        let all = self.impls.entry(m.clone()).or_default();
        if let Some(i) = all.iter().position(|a| a == t) {
            return i;
        }
        all.push(t.clone());
        let i = all.len() - 1;
        for f in self.called.get(&m).map(|c| c.1.clone()).unwrap_or_default() {
            self.need_method(t, &f.name);
        }
        i
    }
    /// Asks for a method of a type to be compiled, and gives its name in C.
    fn need_method(&mut self, t: &Ty, name: &str) -> String {
        if let Some(i) = self.interface_of(t) {
            let c = format!("d_{}${name}", mangle(t));
            let called = &mut self.called.entry(mangle(t)).or_insert_with(|| (t.clone(), Vec::new())).1;
            if !called.iter().any(|f| f.name == name) {
                called.push(i.methods.iter().find(|f| f.name == name).unwrap().clone());
                for t in self.impls.get(&mangle(t)).cloned().unwrap_or_default() {
                    self.need_method(&t, name);
                }
            }
            return c;
        }
        let c = format!("m_{}${name}", mangle(t));
        let m = self.methods_of(t).into_iter().find(|m| m.name == name).unwrap();
        self.need_func(c.clone(), Rc::new(m), Some(t.clone()));
        c
    }
    /// The functions that find the method that belongs to a value.
    fn dispatchers(&mut self, protos: &mut String) -> String {
        let mut code = String::new();
        for (m, (_, methods)) in self.called.clone() {
            for f in methods {
                let ret = if f.ret == Ty::Never { "void".into() } else { self.cty(&f.ret) };
                let mut params = format!("{m} *v");
                let mut args = String::new();
                for (i, (t, _)) in f.params.iter().enumerate() {
                    let _ = write!(params, ", {} a{i}", self.cty(t));
                    let _ = write!(args, ", a{i}");
                }
                let head = format!("static {ret} d_{m}${}({params})", f.name);
                let _ = writeln!(protos, "{head};");
                let _ = writeln!(code, "{head} {{\nswitch (v->tag) {{");
                for (i, t) in self.impls.get(&m).cloned().unwrap_or_default().iter().enumerate() {
                    let c = self.need_method(t, &f.name);
                    let _ = writeln!(code, "case {i}: {}{c}(v->u.c_{i}.a0{args}); break;", if ret == "void" { "" } else { "return " });
                }
                code += if ret == "void" { "}\n}\n" } else { "}\n__builtin_unreachable();\n}\n" };
            }
        }
        code
    }

    /// The name in C. A program can have a function of its own with the name of one in the standard library, which
    /// keeps using the one it had.
    fn function_name(&self, f: &Func) -> String {
        format!("{}{}", if f.pos < self.std_end { "l_" } else { "f_" }, in_c(&f.name))
    }
    fn find(&self, name: &str, pos: usize) -> Res<Rc<Func>> {
        // With `\` in front it is the one in the standard library, although the program has one too.
        let std = name.strip_prefix('\\');
        let own = self.funcs.get(&format!("f_{}", in_c(name))).filter(|_| pos >= self.std_end && std.is_none());
        match own.or_else(|| self.funcs.get(&format!("l_{}", std.unwrap_or(name)))) {
            Some(f) if f.private && f.name.contains("::") && !visible(&self.units, f.pos, pos) => {
                err(pos, format!("`{name}()` is private to {}", owner(&self.units, f.pos)))
            }
            Some(f) => Ok(f.clone()),
            None => {
                if let Some((of, method)) = name.split_once("::") {
                    if self.methods_of(&Ty::Named(of.into(), Vec::new())).iter().any(|m| m.name == method) {
                        return err(pos, format!("`{method}()` is not static: it needs a value of the type `{of}`, as in `$x->{method}()`"));
                    }
                }
                err(pos, format!("there is no function `{name}()`"))
            }
        }
    }
    fn need_direct(&mut self, name: String, func: Rc<Func>, direct: Vec<(usize, usize)>) {
        if self.asked.insert(name.clone()) {
            self.jobs.push(Job { name, this: None, func, direct, depth: self.depth + 1 });
        }
    }
    fn need_func(&mut self, name: String, func: Rc<Func>, this: Option<Ty>) {
        if self.asked.insert(name.clone()) {
            self.jobs.push(Job { name, this, func, direct: Vec::new(), depth: 0 });
        }
    }
    fn signature(&mut self, f: &Func) -> Res<()> {
        for g in &f.generics {
            if self.is_type(g) {
                return err(f.pos, format!("`{g}` is a type already, so choose another name for the type parameter"));
            }
        }
        let mut names = HashSet::new();
        for (t, n) in &f.params {
            self.valid(t, f.pos)?;
            if n == "this" || !names.insert(n) {
                return err(f.pos, format!("a parameter cannot be named `${n}` here"));
            }
        }
        if let Some(t) = &f.receives {
            self.valid(t, f.pos)?;
            self.sendable(t, f.pos)?;
        }
        self.valid(&f.ret, f.pos)?;
        if let Some(c) = &f.c {
            for (t, k) in f.params.iter().map(|p| &p.0).zip(&c.params).chain([(&f.ret, &c.ret)]) {
                let t = if let Ty::Opt(t) = t { t } else { t };
                if *k == CTy::Ptr && self.struct_of(t).is_none_or(|s| s.handle.is_none()) {
                    return err(f.pos, format!("`{}` means nothing in C: only a `type` that is declared in `extern` does", show(t)));
                }
            }
        }
        Ok(())
    }
    /// Refuses what holds a pointer from C, which belongs to one process.
    fn sendable(&self, t: &Ty, pos: usize) -> Res<()> {
        fn find(g: &Gen, t: &Ty, seen: &mut Vec<Ty>) -> Option<Ty> {
            if seen.contains(t) {
                return None;
            }
            seen.push(t.clone());
            match t {
                Ty::Arr(t) | Ty::Opt(t) | Ty::Map(_, t) => find(g, t, seen),
                Ty::Named(n, _) if g.generics.contains(n) => None,
                Ty::Named(..) => match g.struct_of(t) {
                    Some(s) if s.handle.is_some() => Some(t.clone()),
                    Some(s) => s.fields.iter().find_map(|f| find(g, &f.0, seen)),
                    None => g.enum_of(t)?.cases.iter().flat_map(|c| &c.1).find_map(|f| find(g, &f.0, seen)),
                },
                _ => None,
            }
        }
        if let Ty::Ref(_) = t {
            return err(pos, "a parameter with `&` changes a variable of the caller, which another process cannot do");
        }
        match find(self, t, &mut Vec::new()) {
            Some(h) => err(pos, format!("a `{}` is a pointer from C and belongs to one process, so it cannot be sent to another", show(&h))),
            None => Ok(()),
        }
    }
    fn valid(&self, t: &Ty, pos: usize) -> Res<()> {
        match t {
            Ty::Named(n, a) if n == "__Wide" => self.valid(&a[0], pos),
            Ty::Named(n, a) => {
                let takes = if self.generics.contains(n) {
                    0
                } else if let Some(s) = self.structs.get(n) {
                    s.generics.len()
                } else if let Some(e) = self.enums.get(n) {
                    e.generics.len()
                } else if let Some(i) = self.interfaces.get(n) {
                    let me = ["self".to_string()];
                    if let Some(f) = i.methods.iter().find(|f| f.params.iter().any(|p| p.0.mentions(&me)) || f.ret.mentions(&me)) {
                        return err(pos, format!("`{n}` uses `self` in `{}()`, so the types have to be known here: write `<T: {n}>` and `T`", f.name));
                    }
                    i.generics.len()
                } else if n == "self" {
                    return err(pos, "`self` only has a meaning in a struct or an interface");
                } else {
                    return err(pos, format!("there is no type `{n}`"));
                };
                if a.len() != takes {
                    return err(pos, format!("`{n}` takes {takes} types, not {}", a.len()));
                }
                a.iter().try_for_each(|t| self.valid(t, pos))?;
                if let Some(s) = self.structs.get(n) {
                    self.bounded(&s.generics, &s.bounds, a, n, pos)?;
                } else if let Some(e) = self.enums.get(n) {
                    self.bounded(&e.generics, &e.bounds, a, n, pos)?;
                } else if let Some(i) = self.interfaces.get(n) {
                    self.bounded(&i.generics, &i.bounds, a, n, pos)?;
                }
                Ok(())
            }
            Ty::Arr(t) | Ty::Opt(t) | Ty::Pid(t) | Ty::Ref(t) => self.valid(t, pos),
            Ty::Map(k, v) => {
                if !matches!(**k, Ty::Int | Ty::Str) && !matches!(&**k, Ty::Named(n, _) if self.generics.contains(n)) {
                    return err(pos, format!("array keys are `int` or `string`, not {}", show(k)));
                }
                self.valid(v, pos)
            }
            Ty::Fn(a, t) => {
                a.iter().try_for_each(|t| self.valid(t, pos))?;
                self.valid(t, pos)
            }
            _ => Ok(()),
        }
    }
    /// The struct behind a type, with its type parameters filled in.
    fn struct_of(&self, t: &Ty) -> Option<Rc<Struct>> {
        let Ty::Named(n, a) = t else { return None };
        let s = self.structs.get(n)?;
        if a.is_empty() {
            return Some(s.clone());
        }
        let m = s.generics.iter().cloned().zip(a.iter().cloned()).collect();
        let mut s = (**s).clone();
        s.fields.iter_mut().for_each(|f| f.0 = f.0.subst(&m));
        s.implements.iter_mut().for_each(|t| *t = t.subst(&m));
        s.methods.iter_mut().for_each(|f| *f = f.subst(&m));
        Some(Rc::new(s))
    }
    fn enum_of(&self, t: &Ty) -> Option<Rc<Enum>> {
        let Ty::Named(n, a) = t else { return None };
        let e = self.enums.get(n)?;
        if a.is_empty() {
            return Some(e.clone());
        }
        let m = e.generics.iter().cloned().zip(a.iter().cloned()).collect();
        let mut e = (**e).clone();
        e.cases.iter_mut().flat_map(|c| &mut c.1).for_each(|f| f.0 = f.0.subst(&m));
        e.implements.iter_mut().for_each(|t| *t = t.subst(&m));
        e.methods.iter_mut().for_each(|f| *f = f.subst(&m));
        Some(Rc::new(e))
    }

    /// The cases of an enum, or the types that are behind an interface, which look the same in C.
    #[allow(clippy::type_complexity)]
    fn cases_of(&self, t: &Ty) -> Vec<(String, Vec<(Ty, String)>)> {
        if let Some(e) = self.enum_of(t) {
            return e.cases.clone();
        }
        let all = self.impls.get(&mangle(t)).into_iter().flatten().enumerate();
        all.map(|(i, t)| (i.to_string(), vec![(t.clone(), String::new())])).collect()
    }

    // ---- Types in C ----

    fn reg(&mut self, t: &Ty) {
        if let Ty::Ref(t) = t {
            return self.reg(t);
        }
        if !self.seen.insert(mangle(t)) {
            return;
        }
        match t {
            Ty::Arr(e) | Ty::Opt(e) => self.reg(e),
            Ty::Map(k, v) => {
                self.reg(k);
                self.reg(v)
            }
            Ty::Named(..) => {
                let fields: Vec<Ty> = match self.struct_of(t) {
                    Some(s) => s.fields.iter().map(|f| f.0.clone()).collect(),
                    None => self.cases_of(t).iter().flat_map(|c| c.1.iter().map(|f| f.0.clone())).collect(),
                };
                fields.iter().for_each(|t| self.reg(t));
            }
            _ => return,
        }
        self.types.push((mangle(t), t.clone()));
    }
    fn cty(&mut self, t: &Ty) -> String {
        self.reg(t);
        cty(t)
    }
    fn type_code(&mut self) -> String {
        let (mut decl, mut defs, mut protos, mut code) = (String::new(), String::new(), String::new(), String::new());
        for (m, t) in &self.types {
            let c = cty(t);
            if let Ty::Opt(e) = t {
                let em = mangle(e);
                if heap(e) {
                    let _ = write!(code, "
static inline void ret_{m}({c} v) {{ if (v) ret_{em}(v); }}
static inline void rel_{m}(Proc *p, {c} v) {{ if (v) rel_{em}(p, v); }}
static void enc_{m}(Proc *p, {c} v) {{ bool h = v; enc_bool(p, h); if (h) enc_{em}(p, v); }}
static {c} dec_{m}(Proc *p) {{ return dec_bool(p) ? dec_{em}(p) : NULL; }}
static bool eq_{m}(Proc *p, {c} a, {c} b) {{ return a && b ? eq_{em}(p, a, b) : a == b; }}
");
                } else {
                    let _ = writeln!(decl, "typedef struct {{ bool has; {} v; }} {m};", cty(e));
                    let _ = write!(code, "
static inline void ret_{m}({c} v) {{}}
static inline void rel_{m}(Proc *p, {c} v) {{}}
static void enc_{m}(Proc *p, {c} v) {{ enc_bool(p, v.has); if (v.has) enc_{em}(p, v.v); }}
static {c} dec_{m}(Proc *p) {{ {c} v = {{0}}; v.has = dec_bool(p); if (v.has) v.v = dec_{em}(p); return v; }}
static bool eq_{m}(Proc *p, {c} a, {c} b) {{ return a.has && b.has ? eq_{em}(p, a.v, b.v) : a.has == b.has; }}
");
                }
            } else if heap(t) {
                let _ = writeln!(decl, "typedef struct {m} {m};");
            }
            let _ = write!(protos, "
static inline void ret_{m}({c} v);
static void rel_{m}(Proc *p, {c} v);
static void enc_{m}(Proc *p, {c} v);
static {c} dec_{m}(Proc *p);
static bool eq_{m}(Proc *p, {c} a, {c} b);
");
            match t {
                Ty::Arr(e) => code += &ARRAY.replace("@PLAIN", if heap(e) { "false" } else { "true" }).replace("@M", m).replace("@T", &cty(e)).replace("@E", &mangle(e)),
                Ty::Map(k, v) => {
                    // Working out the hash of a number again is as quick as reading it.
                    let (ent, same, set, old) = if **k == Ty::Int {
                        ("typedef struct { @KT k; @VT v; } @M_ent;", "", "", "hash_@K(m->e[i].k)")
                    } else {
                        ("typedef struct { @KT k; @VT v; uint32_t h; } @M_ent;", "e->h == h &&", ", .h = h", "m->e[i].h")
                    };
                    code += &MAP
                        .replace("@ENT", ent)
                        .replace("@SAME", same)
                        .replace("@SET", set)
                        .replace("@OLD", old)
                        .replace("@M", m)
                        .replace("@KT", &cty(k))
                        .replace("@VT", &cty(v))
                        .replace("@K", &mangle(k))
                        .replace("@V", &mangle(v))
                }
                Ty::Named(..) if self.struct_of(t).is_some_and(|s| s.handle.is_some()) => {
                    let _ = writeln!(defs, "struct {m} {{ Handle h; }};");
                    if let Some(Some(free)) = &self.struct_of(t).unwrap().handle {
                        let _ = writeln!(defs, "extern void {m}$drop(void *) __asm__(\"{free}\");");
                    }
                    let _ = write!(code, "
static inline void ret_{m}({m} *v) {{ v->h.rc++; }}
static void rel_{m}(Proc *p, {m} *v) {{ if (!--v->h.rc) rt_handle_free(p, &v->h); }}
static void enc_{m}(Proc *p, {m} *v) {{ PANIC(p, 1, \"a `{}` is a pointer from C and belongs to one process, so it cannot be sent to another\"); }}
static {m} *dec_{m}(Proc *p) {{ __builtin_unreachable(); }}
static bool eq_{m}(Proc *p, {m} *a, {m} *b) {{ return a->h.c == b->h.c; }}
", show(t).replace('\\', "\\\\"));
                }
                Ty::Named(..) if !heap(t) => {
                    let f = &self.struct_of(t).unwrap().fields;
                    let all = |s: &dyn Fn(&str, &str) -> String| -> String { f.iter().map(|(t, n)| s(&mangle(t), n)).collect() };
                    let fields: String = f.iter().map(|(t, n)| format!("{} f_{n}; ", cty(t))).collect();
                    // What it holds is declared before it, since such a struct cannot hold itself.
                    let _ = writeln!(decl, "typedef struct {{ {fields}}} {m};");
                    let _ = write!(code, "
static inline void ret_{m}({m} v) {{}}
static void rel_{m}(Proc *p, {m} v) {{}}
static void enc_{m}(Proc *p, {m} v) {{ {enc}}}
static {m} dec_{m}(Proc *p) {{ {m} v; {dec}return v; }}
static bool eq_{m}(Proc *p, {m} a, {m} b) {{ return {eq}true; }}
",
                        enc = all(&|t, n| format!("enc_{t}(p, v.f_{n}); ")),
                        dec = all(&|t, n| format!("v.f_{n} = dec_{t}(p); ")),
                        eq = all(&|t, n| format!("eq_{t}(p, a.f_{n}, b.f_{n}) && ")),
                    );
                }
                Ty::Named(..) if self.struct_of(t).is_some() => {
                    let f = &self.struct_of(t).unwrap().fields;
                    let all = |s: &dyn Fn(&str, &str) -> String| -> String { f.iter().map(|(t, n)| s(&mangle(t), n)).collect() };
                    let fields: String = f.iter().map(|(t, n)| format!("{} f_{n}; ", cty(t))).collect();
                    let _ = writeln!(defs, "struct {m} {{ int64_t rc; {fields}}};");
                    let _ = write!(code, "
static inline void ret_{m}({m} *v) {{ v->rc++; }}
static void rel_{m}(Proc *p, {m} *v) {{ if (--v->rc) return; FAR_REL({m}, v) {rel}rt_free(p, v, sizeof *v); }}
static void enc_{m}(Proc *p, {m} *v) {{ FAR_ENC({m}, v) {enc}}}
static {m} *dec_{m}(Proc *p) {{ FAR_DEC({m}) {m} *v = rt_alloc(p, sizeof *v); v->rc = 1; {dec}return v; }}
static bool eq_{m}(Proc *p, {m} *a, {m} *b) {{ if (a == b) return true; FAR_EQ({m}, a, b) return {eq}true; }}
static NOINLINE {m} *{m}_copy(Proc *p, {m} *v) {{
  {m} *n = rt_alloc(p, sizeof *n);
  *n = *v;
  n->rc = 1;
  {ret}v->rc--;
  return n;
}}
",
                        rel = all(&|t, n| format!("rel_{t}(p, v->f_{n}); ")),
                        enc = all(&|t, n| format!("enc_{t}(p, v->f_{n}); ")),
                        dec = all(&|t, n| format!("v->f_{n} = dec_{t}(p); ")),
                        ret = all(&|t, n| format!("ret_{t}(n->f_{n}); ")),
                        eq = all(&|t, n| format!("eq_{t}(p, a->f_{n}, b->f_{n}) && ")),
                    );
                }
                Ty::Named(..) => {
                    let cases = &self.cases_of(t);
                    let mut same = String::new();
                    let mut union = String::new();
                    let (mut rel, mut enc, mut dec, mut bare) = (String::new(), String::new(), String::new(), String::new());
                    for (i, (case, fields)) in cases.iter().enumerate() {
                        if fields.is_empty() {
                            let _ = writeln!(defs, "static {m} {m}_{case};");
                            let _ = write!(bare, "if (tag == {i}) return &{m}_{case}; ");
                            continue;
                        }
                        let each = |s: &dyn Fn(&str, usize) -> String| -> String {
                            fields.iter().enumerate().map(|(k, (t, _))| s(&mangle(t), k)).collect()
                        };
                        let types: String = fields.iter().enumerate().map(|(k, (t, _))| format!("{} a{k}; ", cty(t))).collect();
                        let _ = write!(union, "struct {{ {types}}} c_{case}; ");
                        let _ = write!(rel, "if (v->tag == {i}) {{ {}}} ", each(&|t, k| format!("rel_{t}(p, v->u.c_{case}.a{k}); ")));
                        let _ = write!(enc, "if (v->tag == {i}) {{ {}}} ", each(&|t, k| format!("enc_{t}(p, v->u.c_{case}.a{k}); ")));
                        let _ = write!(same, "if (a->tag == {i}) return {}true; ", each(&|t, k| format!("eq_{t}(p, a->u.c_{case}.a{k}, b->u.c_{case}.a{k}) && ")));
                        let _ = write!(dec, "if (tag == {i}) {{ {}}} ", each(&|t, k| format!("v->u.c_{case}.a{k} = dec_{t}(p); ")));
                    }
                    for (i, (case, fields)) in cases.iter().enumerate() {
                        if fields.is_empty() {
                            let _ = writeln!(code, "static {m} {m}_{case} = {{ -1, {i} }};");
                        }
                    }
                    let _ = writeln!(decl, "struct {m} {{ int64_t rc; int64_t tag; union {{ char none; {union}}} u; }};");
                    let _ = write!(code, "
static inline void ret_{m}({m} *v) {{ if (v->rc > 0) v->rc++; }}
static void rel_{m}(Proc *p, {m} *v) {{ if (v->rc < 0 || --v->rc) return; FAR_REL({m}, v) {rel}rt_free(p, v, sizeof *v); }}
static void enc_{m}(Proc *p, {m} *v) {{ FAR_ENC({m}, v) enc_int(p, v->tag); {enc}}}
static bool eq_{m}(Proc *p, {m} *a, {m} *b) {{ if (a == b) return true; if (a->tag != b->tag) return false; FAR_EQ({m}, a, b) {same}return true; }}
static {m} *dec_{m}(Proc *p) {{
  FAR_DEC({m})
  int64_t tag = dec_int(p);
  {bare}
  {m} *v = rt_alloc(p, sizeof *v);
  v->rc = 1;
  v->tag = tag;
  {dec}return v;
}}
"
                    );
                }
                _ => {}
            }
        }
        let mut release = "case type_clo: rel_clo(p, v); break;\n".to_string();
        for (i, (m, _)) in self.types.iter().filter(|(_, t)| matches!(t, Ty::Arr(_) | Ty::Map(..) | Ty::Named(..)) && heap(t)).enumerate() {
            let _ = writeln!(defs, "enum {{ type_{m} = {} }};\n_Static_assert(type_{m} < 65536, \"too many types\");", i + 1);
            let _ = writeln!(release, "case type_{m}: rel_{m}(p, v); break;");
        }
        let _ = writeln!(code, "static void rt_rel_any(Proc *p, int type, void *v) {{\nswitch (type) {{\n{release}}}\n}}");
        // All names of types come first, then the bodies, which only hold pointers and scalars.
        let (names, bodies): (Vec<&str>, Vec<&str>) = decl.lines().partition(|l| l.starts_with("typedef"));
        format!("{}\n{}\n{defs}\n{protos}\n{code}", names.join("\n"), bodies.join("\n"))
    }

    // ---- Writing ----

    fn put(&mut self, s: impl AsRef<str>) {
        self.out += s.as_ref();
        self.out.push('\n');
    }
    fn id(&mut self) -> usize {
        self.n += 1;
        self.n
    }
    fn tmp(&mut self, ty: &Ty, code: impl AsRef<str>) -> String {
        let (t, c) = (format!("t{}", self.id()), self.cty(ty));
        self.put(format!("{c} {t} = {};", code.as_ref()));
        t
    }
    fn val(&mut self, ty: Ty, code: impl AsRef<str>) -> Val {
        let own = heap(&ty);
        Val { c: self.tmp(&ty, code), ty, own }
    }
    /// The line, with the number of the file in the upper bits. The runtime takes them apart.
    fn line(&self, pos: usize) -> usize {
        let file = self.files.partition_point(|&f| f <= pos).max(1) - 1;
        let line = |pos: usize| self.lines.partition_point(|&l| l <= pos);
        file << 20 | (line(pos) - line(self.files.get(file).copied().unwrap_or(0)) + 1).min(0xfffff)
    }
    fn own(&mut self, v: Val) -> String {
        if !v.own && heap(&v.ty) {
            self.put(format!("ret_{}({});", mangle(&v.ty), v.c));
        }
        v.c
    }
    fn drop(&mut self, v: &Val) {
        if v.own && heap(&v.ty) {
            self.put(format!("rel_{}(p, {});", mangle(&v.ty), v.c));
        }
    }
    /// Runs `f` and gives what it wrote apart, to be placed later.
    fn aside<T>(&mut self, f: impl FnOnce(&mut Self) -> Res<T>) -> Res<(T, String)> {
        let before = std::mem::take(&mut self.out);
        let r = self.apart(f);
        let code = std::mem::replace(&mut self.out, before);
        Ok((r?, code))
    }
    /// For code that may not run: what it finds out about items does not count after it, only what it undoes.
    fn apart<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let mut before = self.items.clone();
        let r = f(self);
        before.retain_mut(|i| match self.items.iter().find(|n| n.ptr == i.ptr) {
            Some(n) => {
                i.only &= n.only;
                true
            }
            None => false,
        });
        self.items = before;
        r
    }
    /// Finds the arrays that stay as long as they are in a loop, and reads their parts before it.
    fn hold(&mut self, cond: Option<&Expr>, parts: &[&[Stmt]]) -> usize {
        self.items.clear();
        // For each name: how often it is used, and how often in a way that changes neither its length nor who else has it.
        let mut uses: std::collections::BTreeMap<String, (i32, i32)> = Default::default();
        let mut grow = HashSet::new();
        let (mut rows, mut changed) = (std::collections::BTreeSet::new(), HashSet::new());
        parts.iter().for_each(|b| assigned(b, &mut changed));
        let mut on = |n: Node| match n {
            Node::Row(a, i) => drop(rows.insert((a.to_string(), i.to_string()))),
            Node::Grow(n) => drop(grow.insert(n.to_string())),
            Node::Var(n) => uses.entry(n.into()).or_default().0 += 1,
            Node::Base(n) => uses.entry(n.into()).or_default().1 += 1,
            Node::Bind(n) => {
                changed.insert(n.into());
                uses.entry(n.into()).or_default().0 += 1 << 20
            }
            Node::Inner(n) => uses.entry(n.into()).or_default().0 += 1 << 20,
            Node::Ty(..) | Node::Name(..) | Node::Maybe(..) => {}
        };
        cond.iter().for_each(|e| visit(&mut (*e).clone(), &mut on));
        let mut names = Vec::new();
        cond.iter().for_each(|e| handed(e, &mut names));
        parts.iter().for_each(|b| visit_all(&mut b.to_vec(), &mut on));
        changed.extend(names);
        let had = self.steady.len();
        for (n, (all, good)) in uses {
            let Some((c, Ty::Arr(t))) = self.local(&n) else { continue };
            if all != good || self.steady.iter().any(|s| s.c == c) {
                continue;
            }
            let id = self.id();
            let s = Steady { d: format!("d{id}"), len: format!("n{id}"), only: format!("o{id}"), cap: grow.contains(&n).then(|| format!("m{id}")), c };
            let t = self.cty(&t);
            self.put(format!("{t} *{} = {c}->d;\nint64_t {} = {c}->len;\nbool {} = {c}->rc == 1;", s.d, s.len, s.only, c = s.c));
            if let Some(cap) = &s.cap {
                self.put(format!("int64_t {cap} = {}->cap;", s.c));
            }
            self.steady.push(s);
        }
        for (a, i) in rows.into_iter().filter(|(a, i)| !changed.contains(a) && !changed.contains(i)) {
            let (Some((c, Ty::Arr(t))), Some((index, Ty::Int))) = (self.local(&a), self.local(&i)) else { continue };
            let (Ty::Arr(item), true) = (&*t, self.steady.iter().any(|s| s.c == c)) else { continue };
            if self.rows.iter().any(|r| r.array == c && r.index == index) {
                continue;
            }
            let id = self.id();
            let r = Row { array: c, index, d: format!("d{id}"), len: format!("n{id}"), had };
            let t = self.cty(item);
            self.put(format!("{t} *{} = NULL;\nint64_t {} = 0;", r.d, r.len));
            self.rows.push(r);
        }
        had
    }
    /// After a loop, with what `hold` gave before it.
    fn release(&mut self, had: usize) {
        self.steady.truncate(had);
        self.rows.retain(|r| r.had < had);
    }
    /// The parts of `$a[$i]`, if they are kept.
    fn row(&mut self, e: &Expr) -> Option<(Row, Ty)> {
        let Ex::Index(a, i) = &e.kind else { return None };
        let (Ex::Var(a), Ex::Var(i)) = (&a.kind, &i.kind) else { return None };
        let ((c, Ty::Arr(t)), (index, _)) = (self.local(a)?, self.local(i)?) else { return None };
        let (r, Ty::Arr(item)) = (self.rows.iter().find(|r| r.array == c && r.index == index)?.clone(), &*t) else { return None };
        let s = self.steady.iter().find(|s| s.c == c)?.clone();
        let line = self.line(e.pos);
        let get = format!("{1} = {2}[{index}]->len; {0} = {2}[{index}]->d;", r.d, r.len, s.d);
        let mut code = format!("if (unlikely(!{0})) {{ if (unlikely((uint64_t){index} >= (uint64_t){1})) rt_panic_index(p, {line}, {index}, {1}); {get} }}", r.d, s.len);
        if let Some(f) = self.fast.as_mut().filter(|f| f.var != index) {
            if !f.needs.contains(&r.d) {
                f.needs.push(r.d.clone());
                f.before += &format!("if (!{} && (uint64_t){index} < (uint64_t){}) {{ {get} }}\n", r.d, s.len);
            }
            code = alt(code, "");
        }
        self.put(code);
        Some((r, (**item).clone()))
    }
    fn steady(&self, e: &Expr) -> Option<Steady> {
        let Ex::Var(n) = &e.kind else { return None };
        let c = self.local(n)?.0;
        self.steady.iter().find(|s| s.c == c).cloned()
    }
    /// Copies a steady array first if something else uses it too.
    fn unshare_steady(&mut self, m: &str, s: &Steady) {
        let Steady { c, d, only, .. } = s;
        let room = s.cap.iter().map(|m| format!("{m} = {c}->cap; ")).collect::<String>();
        // The copy has the same items, and none of them was found to be used by nothing else before this.
        let mut code = format!("if (unlikely(!{only})) {{ {only} = true; if ({c}->rc != 1) {{ {c} = {m}_copy(p, {c}); {d} = {c}->d; {room}}} }}");
        if let Some(f) = &mut self.fast {
            f.needs.push(only.clone());
            code = alt(code, "");
        }
        self.put(code);
    }
    /// Before the body of a loop.
    fn start_fast(&mut self, var: &str, body: &[Stmt]) {
        let mut f = Fast { var: var.into(), ..Fast::default() };
        assigned(body, &mut f.changed);
        let mut names = HashSet::new();
        replaced(body, &mut names);
        f.totals = f.changed.iter().filter(|n| !names.contains(*n)).filter_map(|n| self.local(n)).filter(|l| l.1 == Ty::Int).map(|l| l.0).collect();
        self.fast = Some(f);
    }
    /// How far an index is from the variable that the loop counts with.
    fn offset(&self, e: &Expr) -> Option<i64> {
        let f = self.fast.as_ref()?;
        let var = |e: &Expr| matches!(&e.kind, Ex::Var(n) if self.local(n).is_some_and(|l| l.0 == f.var));
        match &e.kind {
            Ex::Var(_) if var(e) => Some(0),
            Ex::Bin(op @ ("+" | "-"), a, b) if var(a) => match b.kind {
                Ex::Int(n) if n.unsigned_abs() < 1 << 30 => Some(if *op == "+" { n } else { -n }),
                _ => None,
            },
            _ => None,
        }
    }
    /// Crashes if the index, which `e` gave, is not below `len`. With `steady` that stays the same in the loop around this.
    fn check(&mut self, e: &Expr, i: &str, len: &str, steady: bool, line: usize) {
        let mut code = format!("if (unlikely((uint64_t){i} >= (uint64_t){len})) rt_panic_index(p, {line}, {i}, {len});");
        if let Some(by) = self.offset(e).filter(|_| steady) {
            self.fast.as_mut().unwrap().limits.push((len.into(), by));
            code = alt(code, "");
        } else if let (true, Some(f)) = (steady, &self.fast) {
            // One that stays the same is looked at once.
            let same = match &e.kind {
                Ex::Int(n) => Some(format!("INT64_C({n})")),
                Ex::Var(n) if !f.changed.contains(n) && !f.inside.contains(n) => self.local(n).filter(|l| l.1 == Ty::Int).map(|l| l.0),
                _ => None,
            };
            if let Some(same) = same {
                self.fast.as_mut().unwrap().needs.push(format!("(uint64_t){same} < (uint64_t){len}"));
                code = alt(code, "");
            }
        }
        self.put(code);
    }
    /// How many bits any value of this has at most, without its sign, if that is known and few.
    fn bits(&self, e: &Expr) -> Option<u32> {
        let ty = |e: &Expr| -> Option<Ty> {
            // Only what needs no code to find out.
            fn of(g: &Gen, e: &Expr) -> Option<Ty> {
                match &e.kind {
                    Ex::Var(n) => g.local(n).map(|l| l.1),
                    Ex::Index(b, _) => match of(g, b)? {
                        Ty::Arr(t) | Ty::Map(_, t) => Some(*t),
                        _ => None,
                    },
                    Ex::Field(b, n) => {
                        let t = of(g, b)?;
                        g.struct_of(&t)?.fields.iter().find(|f| f.1 == *n).map(|f| f.0.clone())
                    }
                    _ => None,
                }
            }
            of(self, e)
        };
        let r = match &e.kind {
            Ex::Int(n) => 64 - n.unsigned_abs().leading_zeros(),
            Ex::Var(n) if self.fast.as_ref().is_some_and(|f| self.local(n).is_some_and(|l| f.bits.contains_key(&l.0))) => self.fast.as_ref()?.bits[&self.local(n)?.0],
            Ex::Var(_) | Ex::Index(..) | Ex::Field(..) => match ty(e)? {
                Ty::Num(n, _) if n < 64 => n as u32,
                _ => return None,
            },
            Ex::Bin("+" | "-", a, b) => self.bits(a)?.max(self.bits(b)?) + 1,
            Ex::Bin("*", a, b) => self.bits(a)? + self.bits(b)?,
            Ex::Bin("&", a, b) => match (&a.kind, &b.kind) {
                (Ex::Int(n), _) | (_, Ex::Int(n)) if *n >= 0 => 64 - n.leading_zeros(),
                _ => self.bits(a)?.max(self.bits(b)?),
            },
            Ex::Bin("%", _, b) if matches!(b.kind, Ex::Int(n) if n > 0) => self.bits(b)?,
            Ex::Cond(_, a, b) => self.bits(a)?.max(self.bits(b)?),
            _ => return None,
        };
        (r <= 44).then_some(r)
    }
    /// Writes the body of a loop that counts from `from` up to and without `end`, by `step`. `rounds` puts the code of a body
    /// into the loop that runs it while the variable is below `lim`.
    fn two_versions(&mut self, from: &str, end: &str, step: &str, slow: impl FnOnce(&mut Self) -> Res<()>, rounds: impl FnOnce(&str) -> String, front: impl FnOnce(&str) -> String) -> Res<()> {
        let start = self.out.len();
        slow(self)?;
        let body = self.out.split_off(start);
        let f = self.fast.take().unwrap();
        // The tick is there in any case, and so are the checks where a loop does something that this does not see through.
        // Looking things up in a map takes far longer than the checks, and C puts that into a loop only if it is there once.
        let quick = version(&body, true);
        if f.sums.is_disjoint(&f.bad) && !quick.contains("map_") {
            let mut needs = vec![format!("{from} >= 0"), format!("{end} < INT64_C(1) << 62")];
            if step.parse::<i64>().is_err() {
                needs.push(format!("{step} > 0 && {step} < INT64_C(1) << 40"));
            }
            let mut limits = f.limits;
            limits.sort();
            limits.dedup();
            needs.extend(f.needs);
            needs.extend(limits.iter().filter(|l| l.1 < 0).map(|l| format!("{from} >= {}", -l.1)));
            needs.extend(f.sums.iter().map(|s| format!("{s} < INT64_C(1) << 61 && {s} > -(INT64_C(1) << 61)")));
            needs.sort();
            needs.dedup();
            self.put(format!("{{\n{}if (likely({})) {{\nint64_t lim = {from} + {FAST_ROUNDS} * {step};\nif (lim > {end}) lim = {end};", f.before, needs.join(" && ")));
            for (len, by) in limits {
                self.put(format!("if (lim > (int64_t){len} - ({by})) lim = (int64_t){len} - ({by});"));
            }
            self.put(format!("if ({from} < lim) {{\n{}continue;\n}}\n}}\n}}", rounds(&quick)));
        }
        let code = front(&version(&body, false));
        self.put(code);
        Ok(())
    }
    /// The variable that a loop counts with, what it stays below, and what is added in each round, all in C.
    fn counting(&self, c: &Expr, body: &[Stmt], step: &[Stmt]) -> Option<(String, String, String)> {
        let mut changed = HashSet::new();
        assigned(body, &mut changed);
        let int = |n: &String| self.local(n).filter(|l| l.1 == Ty::Int && !changed.contains(n)).map(|l| l.0);
        let (op, i, end) = match &c.kind {
            Ex::Bin(op @ ("<" | "<="), a, b) => (*op, a, b),
            Ex::Bin(op @ (">" | ">="), a, b) => (if *op == ">" { "<" } else { "<=" }, b, a),
            _ => return None,
        };
        let Ex::Var(name) = &i.kind else { return None };
        let var = int(name)?;
        let [Stmt { kind: St::Set(Expr { kind: Ex::Var(n), .. }, Some("+"), by), .. }] = step else { return None };
        let by = match &by.kind {
            Ex::Int(k) if n == name && (1..1 << 30).contains(k) => k.to_string(),
            Ex::Var(k) if n == name && k != name => int(k)?,
            _ => return None,
        };
        let simple = |e: &Expr| match &e.kind {
            Ex::Int(k) if k.unsigned_abs() < 1 << 60 => Some(format!("INT64_C({k})")),
            Ex::Var(n) if n != name => int(n),
            Ex::Call(f, a) if f == "count" && a.len() == 1 => self.steady(&a[0]).filter(|s| s.cap.is_none()).map(|s| s.len),
            Ex::Call(f, a) if f == "strlen" && a.len() == 1 => match &a[0].kind {
                Ex::Var(s) if !changed.contains(s) => self.local(s).filter(|l| l.1 == Ty::Str).map(|l| format!("{}->len", l.0)),
                _ => None,
            },
            _ => None,
        };
        let end = match &end.kind {
            Ex::Bin(op @ ("+" | "-"), a, b) if matches!(b.kind, Ex::Int(_)) => format!("({} {op} {})", simple(a)?, simple(b)?),
            _ => simple(end)?,
        };
        Some((var, if op == "<=" { format!("({end} + 1)") } else { end }, by))
    }
    /// A whole number that stays the same, in C.
    fn same(&self, e: &Expr, changed: &HashSet<String>) -> Option<String> {
        match &e.kind {
            Ex::Int(k) if k.unsigned_abs() < 1 << 60 => Some(format!("INT64_C({k})")),
            Ex::Var(n) if !changed.contains(n) => self.local(n).filter(|l| l.1 == Ty::Int).map(|l| l.0),
            Ex::Call(f, a) if f == "count" && a.len() == 1 => self.steady(&a[0]).filter(|s| s.cap.is_none()).map(|s| s.len),
            _ => None,
        }
    }
    /// `for` with a `<` and `++`: the variable, and what it stays below, in C.
    fn upward<'a>(&self, c: &'a Expr, step: &[Stmt], changed: &HashSet<String>) -> Option<(&'a str, String)> {
        let Ex::Bin(op @ ("<" | "<="), i, end) = &c.kind else { return None };
        let Ex::Var(name) = &i.kind else { return None };
        let [Stmt { kind: St::Set(Expr { kind: Ex::Var(n), .. }, Some("+"), Expr { kind: Ex::Int(1), .. }), .. }] = step else { return None };
        if n != name || matches!(&end.kind, Ex::Var(n) if n == name) {
            return None;
        }
        let end = self.same(end, changed)?;
        Some((name, if *op == "<=" { format!("({end} + 1)") } else { end }))
    }
    /// Loops that work out a sum for each column, as when matrices are multiplied:
    ///
    ///     for ($j = 0; $j < $n; $j++) { $s = 0.0; for ($k = 0; $k < $n; $k++) { $s += $a[$i][$k] * $b[$k][$j]; } $r[] = $s; }
    ///
    /// This does LANES rounds of the outer loop at once, so that each row is read from left to right, which is what memory
    /// and processors are made for. Each sum is added up in the same order as before, so the results are the same to the last bit.
    /// Whatever could crash leaves this without having changed anything, and the loop goes on as it is written.
    fn columns(&mut self, c: &Expr, body: &[Stmt], step: &[Stmt]) -> Res<()> {
        let mut changed = HashSet::new();
        assigned(body, &mut changed);
        let Some((outer, end)) = self.upward(c, step, &changed) else { return Ok(()) };
        let Some((outer_c, Ty::Int)) = self.local(outer).filter(|_| !changed.contains(outer)) else { return Ok(()) };
        let n = body.iter().take_while(|s| matches!(&s.kind, St::Let(None | Some(Ty::Float), n, Expr { kind: Ex::Float(_), .. }) if self.local(n).is_none())).count();
        let (sums, [Stmt { kind: St::Block(nest), .. }, rest @ ..]) = body.split_at(n) else { return Ok(()) };
        let [Stmt { kind: St::Let(_, inner, from), .. }, Stmt { kind: St::Loop(c, rounds, inner_step), .. }] = &nest[..] else { return Ok(()) };
        if n == 0 || rest.is_empty() || !brief(rest) || leaves(rest) || self.local(inner).is_some() {
            return Ok(());
        }
        let mut inside = HashSet::new();
        assigned(rounds, &mut inside);
        let mut fixed = changed.clone();
        fixed.insert(outer.into());
        let (Some((name, until)), Some(from)) = (self.upward(c, inner_step, &fixed), self.same(from, &fixed)) else { return Ok(()) };
        if name != inner || inside.contains(inner) {
            return Ok(());
        }
        let id = self.id();
        let mut l = Lanes { outer: outer.into(), inner: inner.clone(), changed: fixed, values: HashMap::new(), setup: String::new(), rounds: String::new(), limits: Vec::new() };
        let mut totals = Vec::new();
        for s in sums {
            let St::Let(_, n, Expr { kind: Ex::Float(v), .. }) = &s.kind else { unreachable!() };
            let w = format!("w{}", self.id());
            let _ = writeln!(l.setup, "rt_v8 {w} = {{ {} }};", vec![format!("{v:e}"); LANES as usize].join(", "));
            totals.push((n.clone(), w));
        }
        for s in rounds {
            let done = match &s.kind {
                St::Set(Expr { kind: Ex::Var(n), .. }, Some(op @ ("+" | "-")), e) => {
                    totals.iter().find(|t| t.0 == *n).cloned().and_then(|t| self.lane(&mut l, e, id).map(|v| writeln!(l.rounds, "{} {op}= {};", t.1, v.0)))
                }
                St::Let(None, n, e) if self.local(n).is_none() && !totals.iter().any(|t| t.0 == *n) && !l.values.contains_key(n) => self.lane(&mut l, e, id).map(|v| {
                    let c = format!("w{}", self.id());
                    let r = writeln!(l.rounds, "{} {c} = {};", if v.1 { "rt_v8" } else { "double" }, v.0);
                    l.values.insert(n.clone(), (c, v.1));
                    r
                }),
                _ => None,
            };
            if done.is_none() {
                return Ok(());
            }
        }
        l.limits.sort();
        l.limits.dedup();
        let limits: String = l.limits.iter().map(|(len, by)| format!(" || k{id} + ({by}) < 0 || e{id} + ({by}) > {len}")).collect();
        self.put(format!(
            "{{\nbool done{id} = false;\ndo {{\nif ({outer_c} < 0 || {end} >= INT64_C(1) << 62 || {outer_c} + {LANES} > {end}) break;\nint64_t k{id} = {from}, e{id} = {until}, r{id} = 0;\nbool ok{id} = true;\n\
             if (k{id} < e{id} && (e{id} >= INT64_C(1) << 62{limits})) break;\n{}for (; k{id} < e{id}; k{id}++) {{\nif (unlikely(!(++r{id} & {}))) RT_TICK(p);\n{}}}\nif (!ok{id}) break;\nfor (int u{id} = 0; u{id} < {LANES}; u{id}++)",
            l.setup,
            FAST_ROUNDS - 1,
            l.rounds
        ));
        self.scope(|g| {
            for (n, w) in &totals {
                g.declare_var(n, Ty::Float, &format!("{w}[u{id}]"));
            }
            g.block(rest)?;
            g.scope(|g| g.block(step))
        })?;
        self.items.clear();
        self.put(format!("done{id} = true;\n}} while (0);\nif (done{id}) continue;\n}}"));
        Ok(())
    }
    fn at(&self, l: &Lanes, e: &Expr) -> Option<At> {
        let (e, by) = match &e.kind {
            Ex::Bin(op @ ("+" | "-"), a, b) => match b.kind {
                Ex::Int(n) if n.unsigned_abs() < 1 << 30 => (&**a, if *op == "+" { n } else { -n }),
                _ => return None,
            },
            _ => (e, 0),
        };
        match &e.kind {
            Ex::Var(n) if *n == l.inner => Some(At::Inner(by)),
            Ex::Var(n) if *n == l.outer => Some(At::Outer(by)),
            _ if by == 0 => self.same(e, &l.changed).map(At::Same),
            _ => None,
        }
    }
    /// A float for all columns at once, and whether it is another one in each. None if this is not made for it.
    fn lane(&mut self, l: &mut Lanes, e: &Expr, id: usize) -> Option<(String, bool)> {
        let outer = self.local(&l.outer)?.0;
        match &e.kind {
            Ex::Float(v) => Some((format!("{v:e}"), false)),
            Ex::Var(n) if l.values.contains_key(n) => l.values.get(n).cloned(),
            Ex::Var(n) if !l.changed.contains(n) => self.local(n).filter(|v| v.1 == Ty::Float).map(|v| (v.0, false)),
            Ex::Neg(a) => self.lane(l, a, id).map(|v| (format!("(-{})", v.0), v.1)),
            Ex::Bin(op @ ("+" | "-" | "*"), a, b) => {
                let (a, b) = (self.lane(l, a, id)?, self.lane(l, b, id)?);
                Some((format!("({} {op} {})", a.0, b.0), a.1 || b.1))
            }
            Ex::Index(a, i) => {
                let float = Ty::Arr(Box::new(Ty::Float));
                // The array of numbers: where it starts, its length, and whether it is another one in each round.
                let (d, len, moves) = match &a.kind {
                    Ex::Var(n) if !l.changed.contains(n) && self.local(n)?.1 == float => {
                        let s = self.steady(a).filter(|s| s.cap.is_none())?;
                        (s.d, s.len, false)
                    }
                    Ex::Index(a, row) => {
                        let Ex::Var(n) = &a.kind else { return None };
                        if l.changed.contains(n) || self.local(n)?.1 != Ty::Arr(Box::new(float.clone())) {
                            return None;
                        }
                        let s = self.steady(a).filter(|s| s.cap.is_none())?;
                        let r = format!("w{}", self.id());
                        let t = self.cty(&float);
                        let moves = match self.at(l, row)? {
                            At::Inner(by) => {
                                l.limits.push((s.len, by));
                                let _ = writeln!(l.rounds, "{t}{r} = {}[k{id} + ({by})];", s.d);
                                true
                            }
                            At::Same(i) => {
                                let _ = writeln!(l.setup, "if ((uint64_t){i} >= (uint64_t){}) break;\n{t}{r} = {}[{i}];", s.len, s.d);
                                false
                            }
                            At::Outer(_) => return None,
                        };
                        (format!("{r}->d"), format!("{r}->len"), moves)
                    }
                    _ => return None,
                };
                let at = self.at(l, i)?;
                let mut need = |ok: String| {
                    let _ = if moves { writeln!(l.rounds, "if (unlikely(!({ok}))) {{ ok{id} = false; break; }}") } else { writeln!(l.setup, "if (!({ok})) break;") };
                };
                match at {
                    At::Inner(by) if moves => {
                        need(format!("(uint64_t)(k{id} + ({by})) < (uint64_t){len}"));
                        Some((format!("{d}[k{id} + ({by})]"), false))
                    }
                    At::Inner(by) => {
                        // Its length is only known after the limits were looked at.
                        need(format!("k{id} >= e{id} || (k{id} + ({by}) >= 0 && e{id} + ({by}) <= {len})"));
                        Some((format!("{d}[k{id} + ({by})]"), false))
                    }
                    At::Outer(by) => {
                        need(format!("{outer} + ({by}) >= 0 && {outer} + ({by}) + {LANES} <= {len}"));
                        Some((format!("(*(const rt_v8 *)({d} + {outer} + ({by})))"), true))
                    }
                    At::Same(i) => {
                        need(format!("(uint64_t){i} < (uint64_t){len}"));
                        Some((format!("{d}[{i}]"), false))
                    }
                }
            }
            _ => None,
        }
    }
    /// The struct at `$array[index]`, as a position in `self.items`.
    fn item(&mut self, s: &Steady, elem: &Ty, index: &Expr) -> Res<usize> {
        let line = self.line(index.pos);
        let i = self.expr_as(index, &Ty::Int)?;
        let lasting = matches!(index.kind, Ex::Int(_)) || matches!(&index.kind, Ex::Var(n) if self.local(n).is_some_and(|l| l.1 == Ty::Int));
        let i = if lasting { i.c } else { self.tmp(&Ty::Int, i.c) };
        if let Some(at) = self.items.iter().position(|x| x.array == s.c && x.index == i) {
            return Ok(at);
        }
        self.check(index, &i, &s.len, s.cap.is_none(), line);
        let ptr = self.tmp(elem, format!("{}[{i}]", s.d));
        self.items.push(Item { array: s.c.clone(), index: i, ptr, only: false });
        Ok(self.items.len() - 1)
    }
    /// The same, for `$array[index]->field` as a whole, if the array is steady and holds structs.
    fn item_of(&mut self, e: &Expr) -> Res<Option<(Steady, Ty, usize)>> {
        let Ex::Index(b, i) = &e.kind else { return Ok(None) };
        let (Some(s), Ex::Var(n)) = (self.steady(b), &b.kind) else { return Ok(None) };
        let Some((_, Ty::Arr(t))) = self.local(n) else { return Ok(None) };
        if self.struct_of(&t).is_none() || !heap(&t) {
            return Ok(None);
        }
        let at = self.item(&s, &t, i)?;
        Ok(Some((s, *t, at)))
    }
    /// Something else may use the items of this array from now on.
    fn spread(&mut self, array: &Expr) {
        if let Some(s) = self.steady(array) {
            self.items.iter_mut().filter(|i| i.array == s.c).for_each(|i| i.only = false);
        }
    }
    fn literal(&mut self, s: &str) -> Val {
        let next = self.literals.len();
        let i = *self.literals.entry(s.to_string()).or_insert(next);
        if i == next {
            let bytes: String = s.bytes().map(|b| format!("{b},")).collect();
            let n = s.len();
            let _ = writeln!(self.data, "static const struct {{ int64_t rc, len, cap; char d[{}]; }} l{i} = {{ -1, {n}, {n}, {{ {bytes}0 }} }};", n + 1);
        }
        Val { c: format!("((Str *)&l{i})"), ty: Ty::Str, own: false }
    }

    /// Makes a value fit the type that is needed.
    fn fit(&mut self, v: Val, want: &Ty, pos: usize) -> Res<Val> {
        if v.ty == *want {
            return Ok(v);
        }
        let none = |ty: &Ty| if heap(ty) { "NULL".to_string() } else { format!("({}){{0}}", mangle(ty)) };
        match (&v.ty, want) {
            (Ty::Never, _) => {
                let c = if *want == Ty::Void {
                    String::new()
                } else if heap(want) {
                    "NULL".into()
                } else {
                    format!("({}){{0}}", self.cty(want))
                };
                Ok(Val { c, ty: want.clone(), own: true })
            }
            // A process of which only is known that it is one, so nothing can be sent to it.
            (Ty::Pid(_), Ty::Pid(t)) if **t == Ty::Void => Ok(Val { ty: want.clone(), ..v }),
            (a, Ty::Float | Ty::F32) if number(a) => Ok(Val { c: format!("(({}){})", cty(want), v.c), ty: want.clone(), own: false }),
            (a, b) if whole(a) && whole(b) => {
                let c = format!("(({}){})", cty(want), v.c);
                if let Some(n) = literal_of(&v) {
                    if !holds(want, n) {
                        return err(pos, format!("{n} does not fit in {}", show(want)));
                    }
                } else if larger(&v, &Val { c: String::new(), ty: want.clone(), own: false }).as_ref() != Some(want) {
                    // The cast can turn a number into another one, which then differs from it or has another sign.
                    let t = self.tmp(&v.ty, &v.c);
                    let c = self.tmp(want, format!("({}){t}", cty(want)));
                    let size = if v.ty == U64 || *want == U64 { "__int128" } else { "int64_t" };
                    let line = self.line(pos);
                    self.put(format!("if (unlikely(({size}){c} != ({size}){t})) rt_panic_fit(p, {line}, {t}, \"{}\");", show(want)));
                    return Ok(Val { c, ty: want.clone(), own: false });
                }
                Ok(Val { c, ty: want.clone(), own: false })
            }
            (Ty::Null, Ty::Opt(_)) => {
                self.reg(want);
                Ok(Val { c: none(want), ty: want.clone(), own: true })
            }
            (_, Ty::Opt(inner)) if !matches!(v.ty, Ty::Opt(_)) => {
                let v = self.fit(v, inner, pos)?;
                self.reg(want);
                let c = if heap(inner) { v.c } else { format!("(({}){{ true, {} }})", mangle(want), v.c) };
                Ok(Val { c, ty: want.clone(), own: v.own })
            }
            (Ty::Opt(a), b) if **a == *b => {
                err(pos, format!("this can be null: check it with `!= null` or give a default with `??` to get {}", show(b)))
            }
            // A struct where an interface is expected is put into a block that also tells which struct it is.
            (a, b) if self.interface_of(b).is_some() && self.has(a, b) => {
                let i = self.case(want, &v.ty);
                let c = self.own(v);
                let r = self.val(want.clone(), format!("rt_alloc(p, sizeof({}))", mangle(want)));
                self.put(format!("{0}->rc = 1;\n{0}->tag = {i};\n{0}->u.c_{i}.a0 = {c};", r.c));
                Ok(r)
            }
            (_, Ty::Ref(_)) => err(pos, "this parameter changes a variable of the caller: write it as `&$name`"),
            (Ty::Ref(_), _) => err(pos, "nothing is changed here, so leave out the `&`"),
            (a, b) if self.interface_of(b).is_some() => err(pos, format!("{} does not implement `{}`", show(a), show(b))),
            (a, b) => err(pos, format!("expected {}, found {}", show(b), show(a))),
        }
    }
    /// For a variable whose type is not written: one that is calculated with, so that it does not end at 255.
    fn loose(&mut self, v: Val, pos: usize) -> Res<Val> {
        let ty = wide(&v.ty);
        self.fit(v, &ty, pos)
    }
    fn expr_as(&mut self, e: &Expr, want: &Ty) -> Res<Val> {
        let v = self.expr(e, Some(want))?;
        self.fit(v, want, e.pos)
    }

    // ---- Functions, scopes and statements ----

    fn func(&mut self, job: &Job) -> Res<(String, String)> {
        let f = &*job.func;
        self.out.clear();
        self.scopes = vec![Vec::new()];
        self.loops.clear();
        self.known.clear();
        self.steady.clear();
        self.rows.clear();
        self.items.clear();
        self.chars.clear();
        self.ret = f.ret.clone();
        self.receives = f.receives.clone();
        self.direct.clear();
        self.depth = job.depth;
        let mut changed = HashSet::new();
        assigned(&f.body, &mut changed);
        for (i, id) in &job.direct {
            if !changed.contains(&f.params[*i].1) {
                self.direct.insert(format!("v_{}", f.params[*i].1), *id);
            }
        }
        let mut params: Vec<(String, String)> = Vec::new();
        if let Some(ty) = job.this.clone() {
            params.push((self.cty(&ty), "v_this".into()));
            self.put(format!("ret_{}(v_this);", mangle(&ty)));
            self.scopes[0].push(Local { name: "this".into(), c: "v_this".into(), ty, lent: false });
        }
        for (t, n) in &f.params {
            let c = format!("v_{n}");
            params.push((self.cty(t), c.clone()));
            if heap(t) {
                self.put(format!("ret_{}({c});", mangle(t)));
            }
            if let Ty::Ref(t) = t {
                self.scopes[0].push(Local { name: n.clone(), c: format!("(*{c})"), ty: (**t).clone(), lent: true });
                continue;
            }
            self.scopes[0].push(Local { name: n.clone(), c, ty: t.clone(), lent: false });
        }
        let ends = match &f.c {
            Some(c) => self.call_c(f, c, &job.name),
            None => self.block(&f.body)?,
        };
        if !ends {
            if f.ret != Ty::Void {
                return err(f.pos, format!("`{}()` can reach its end without returning {}", f.name, show(&f.ret)));
            }
            self.leave(0);
        }
        let ret = if f.ret == Ty::Never { "void".into() } else { self.cty(&f.ret) };
        Ok(function(&ret, &job.name, &params, &self.out))
    }
    /// The body of a function that is written in C. The call is made on the worker's stack, which is large.
    fn call_c(&mut self, f: &Func, c: &InC, name: &str) -> bool {
        let as_c = |k: CTy, ret: bool| -> String {
            match k {
                CTy::Void => "void".into(),
                CTy::Bool => "bool".into(),
                CTy::Int(bits, sign) => format!("{}int{bits}_t", if sign { "" } else { "u" }),
                CTy::Float(32) => "float".into(),
                CTy::Float(_) => "double".into(),
                CTy::Str | CTy::Bytes if ret => "char *".into(),
                CTy::Str | CTy::Bytes => "const char *".into(),
                CTy::Ptr | CTy::Fn(_) => "void *".into(),
            }
        };
        let shown = f.name.replace('\\', "\\\\");
        let mut fields = String::from("char none; ");
        self.put(format!("struct {name}$c x;"));
        for (i, ((t, n), k)) in f.params.iter().zip(&c.params).enumerate() {
            let _ = write!(fields, "{} a{i}; ", as_c(*k, false));
            let v = format!("v_{n}");
            let opt = matches!(t, Ty::Opt(_));
            match k {
                CTy::Int(bits, sign) => {
                    let no = match (bits, sign) {
                        (64, true) => None,
                        (64, false) => Some(format!("{v} < 0")),
                        _ => Some(format!("({}){v} != {v}", as_c(*k, false))),
                    };
                    if let Some(no) = no {
                        let kind = format!("{}{bits}", if *sign { "i" } else { "u" });
                        self.put(format!("if (unlikely({no})) PANIC(p, 1, \"${n} of the C function `{shown}()` is `{kind}`, for which this number is too small or too large\");"));
                    }
                    self.put(format!("x.a{i} = {v};"));
                }
                CTy::Str => {
                    self.put(format!("Str *h{i} = {}rt_for_c(p, {v});", if opt { format!("!{v} ? NULL : ") } else { String::new() }));
                    self.put(format!("x.a{i} = {};", if opt { format!("h{i} ? h{i}->d : NULL") } else { format!("h{i}->d") }));
                }
                CTy::Bytes => self.put(format!("x.a{i} = {};", if opt { format!("{v} ? {v}->d : NULL") } else { format!("{v}->d") })),
                CTy::Ptr => self.put(format!("x.a{i} = {};", if opt { format!("{v} ? {v}->h.c : NULL") } else { format!("{v}->h.c") })),
                CTy::Fn(at) => {
                    let Ty::Fn(types, back) = t else { unreachable!() };
                    let (kinds, ret) = &c.calls[*at];
                    let (cb, r) = (format!("{name}$f{at}"), as_c(*ret, true));
                    let list: Vec<_> = kinds.iter().enumerate().map(|(i, k)| format!("{} a{i}", as_c(*k, false))).collect();
                    let list = if list.is_empty() { "void".into() } else { list.join(", ") };
                    let mut run = String::new();
                    for (i, (k, t)) in kinds.iter().zip(types).enumerate() {
                        let get = match (k, t) {
                            (CTy::Str, Ty::Opt(_)) => format!("x->a{i} ? rt_from_c(p, x->a{i}) : NULL"),
                            (CTy::Str, _) => format!("rt_from_c(p, x->a{i})"),
                            (CTy::Int(64, false), _) => format!("x->a{i}; if (unlikely(b{i} < 0)) PANIC(p, 1, \"C gave a function a number that is too large for an int\")"),
                            _ => format!("x->a{i}"),
                        };
                        let _ = write!(run, "{} b{i} = {get}; ", cty(t));
                    }
                    let args: String = (0..kinds.len()).map(|i| format!(", b{i}")).collect();
                    let params: String = types.iter().map(|t| format!(", {}", cty(t))).collect();
                    let call = format!("(({} (*)(clo *{params}))f->vt->call)(f{args});", cty(back));
                    if *ret == CTy::Void {
                        run += &call;
                    } else {
                        let _ = write!(run, "{} r = {call} ", cty(back));
                        match ret {
                            CTy::Int(64, false) => run += "if (unlikely(r < 0)) PANIC(p, 1, \"a function gave C a negative number for a `u64`\"); ",
                            CTy::Int(64, true) | CTy::Bool | CTy::Float(_) => {}
                            k => {
                                let _ = write!(run, "if (unlikely(({})r != r)) PANIC(p, 1, \"a function gave C a number that is too small or too large for its type\"); ", as_c(*k, true));
                            }
                        }
                        run += "x->r = r;";
                    }
                    for (i, t) in types.iter().enumerate().filter(|t| heap(t.1)) {
                        let _ = write!(run, " rel_{}(p, b{i});", mangle(t));
                    }
                    let own: String = kinds.iter().enumerate().map(|(i, k)| format!("{} a{i}; ", as_c(*k, false))).collect();
                    let set: String = (0..kinds.len()).map(|i| format!(".a{i} = a{i}, ")).collect();
                    let (field, back) = if *ret == CTy::Void { (String::new(), "") } else { (format!("{r} r; "), " return x.r;") };
                    let _ = writeln!(
                        self.code,
                        "struct {cb} {{ clo *f; {own}{field}}};\nstatic void {cb}$run(void *a) {{ struct {cb} *x = a; clo *f = x->f; RT_TICK(p); {run} }}\n\
                         static {r} {cb}$c({list}) {{ struct {cb} x = {{ rt_called({cb}$run), {set}}}; rt_call_back({cb}$run, &x);{back} }}"
                    );
                    let _ = writeln!(self.protos, "static {r} {cb}$c({list});\nstatic void {cb}$run(void *a);");
                    self.put(format!("struct called k{i} = {{p->w->called, {cb}$run, {v}}};\np->w->called = &k{i};\nx.a{i} = (void *){cb}$c;"));
                }
                _ => self.put(format!("x.a{i} = {v};")),
            }
        }
        let ret = as_c(c.ret, true);
        let types: Vec<_> = c.params.iter().map(|k| as_c(*k, false)).collect();
        let args: Vec<_> = (0..types.len()).map(|i| format!("x->a{i}")).collect();
        let (mut set, mut after) = ("", "");
        if c.ret != CTy::Void {
            let _ = write!(fields, "{ret} r; ");
            set = "x->r = ";
        }
        if c.ret == CTy::Str {
            fields += "int64_t len; ";
            after = " if (x->r) x->len = strlen(x->r);";
        }
        // Under a name of its own, since the headers of C that the runtime uses may have declared it with other types.
        let _ = write!(
            self.protos,
            "extern {ret} {name}$x({}) __asm__(\"{}\");\nstruct {name}$c {{ {fields}}};\nstatic void {name}$go(void *a) {{ struct {name}$c *x = a; {set}{name}$x({});{after} }}\n",
            if types.is_empty() { "void".into() } else { types.join(", ") },
            c.symbol,
            args.join(", ")
        );
        self.put(format!("rt_sys(p->w, {name}$go, &x);"));
        if let Some(first) = c.params.iter().position(|k| matches!(k, CTy::Fn(_))) {
            self.put(format!("p->w->called = k{first}.prev;"));
        }
        for (i, k) in c.params.iter().enumerate() {
            if *k == CTy::Str {
                self.put(if matches!(f.params[i].0, Ty::Opt(_)) { format!("if (h{i}) rel_string(p, h{i});") } else { format!("rel_string(p, h{i});") });
            }
        }
        if c.ret == CTy::Void {
            return false;
        }
        let t = if let Ty::Opt(t) = &f.ret { t } else { &f.ret };
        if matches!(c.ret, CTy::Str | CTy::Ptr) && *t == f.ret {
            self.put(format!("if (unlikely(!x.r)) PANIC(p, 1, \"the C function `{shown}()` gave NULL, but it was declared without a `?` in front of what it returns\");"));
        }
        if c.ret == CTy::Int(64, false) {
            self.put(format!("if (unlikely(x.r > INT64_MAX)) PANIC(p, 1, \"the C function `{shown}()` gave a number that is too large for an int\");"));
        }
        let get = match c.ret {
            CTy::Str => "rt_str_of(p, x.r, x.len)".to_string(),
            CTy::Ptr => {
                let drop = self.struct_of(t).and_then(|s| s.handle.clone()).flatten();
                format!("({})rt_handle(p, x.r, {})", cty(t), if drop.is_some() { format!("{}$drop", mangle(t)) } else { "NULL".into() })
            }
            _ => "x.r".into(),
        };
        let r = self.cty(&f.ret);
        self.put(format!("{r} r = {}{get};", if *t == f.ret { "" } else { "!x.r ? NULL : " }));
        self.leave(0);
        self.put("return r;");
        true
    }
    /// Writes the release of every variable in the scopes from `depth` on, without closing them.
    fn leave(&mut self, depth: usize) {
        let gone: Vec<_> = self.scopes[depth..].iter().rev().flatten().filter(|l| heap(&l.ty) && !l.lent && !self.chars.contains_key(&l.c)).map(|l| (mangle(&l.ty), l.c.clone())).collect();
        for (t, c) in gone {
            self.put(format!("rel_{t}(p, {c});"));
        }
    }
    /// Runs `f` in a scope of its own. `f` says whether the code after it is out of reach.
    fn scope(&mut self, f: impl FnOnce(&mut Self) -> Res<bool>) -> Res<bool> {
        self.put("{");
        self.scopes.push(Vec::new());
        let ends = self.apart(f)?;
        if !ends {
            self.leave(self.scopes.len() - 1);
        }
        self.scopes.pop();
        self.put("}");
        Ok(ends)
    }
    fn block(&mut self, b: &[Stmt]) -> Res<bool> {
        let mut ends = false;
        for s in b {
            if ends {
                return err(s.pos, "this code can never run");
            }
            ends = self.stmt(s)?;
        }
        Ok(ends)
    }
    fn local(&self, name: &str) -> Option<(String, Ty)> {
        self.scopes.iter().rev().flat_map(|s| s.iter().rev()).find(|l| l.name == name).map(|l| (l.c.clone(), l.ty.clone()))
    }
    fn declare_var(&mut self, name: &str, ty: Ty, value: &str) -> String {
        let c = format!("v{}_{name}", self.id());
        let t = self.cty(&ty);
        self.put(format!("{t} {c} = {value};"));
        self.scopes.last_mut().unwrap().push(Local { name: name.into(), c: c.clone(), ty, lent: false });
        c
    }
    /// Forgets what was known of the variables that these statements assign to.
    fn forget(&mut self, b: &[Stmt]) {
        let mut names = HashSet::new();
        assigned(b, &mut names);
        for n in names {
            if let Some((c, _)) = self.local(&n) {
                self.chars.remove(&c);
                self.known.remove(&c);
            }
        }
    }
    /// The same for what `&$x` in this expression may have changed.
    fn handed_out(&mut self, e: &Expr) {
        let mut names = Vec::new();
        handed(e, &mut names);
        for n in names {
            if let Some((c, _)) = self.local(&n) {
                self.chars.remove(&c);
                self.known.remove(&c);
                self.items.retain(|i| i.index != c);
            }
        }
    }
    fn body_handed_out(&mut self, b: &Body) {
        match b {
            Body::Block(b) => self.forget(b),
            Body::Expr(e) => self.handed_out(e),
        }
    }
    /// Nullable variables that are not null when the condition is `truth`.
    fn learns(&self, e: &Expr, truth: bool, out: &mut Vec<String>) {
        match &e.kind {
            Ex::Not(e) => self.learns(e, !truth, out),
            Ex::Bin("&&", a, b) if truth => {
                self.learns(a, true, out);
                self.learns(b, true, out)
            }
            Ex::Bin("||", a, b) if !truth => {
                self.learns(a, false, out);
                self.learns(b, false, out)
            }
            Ex::Bin(op, a, b) if (*op == "!=" && truth) || (*op == "==" && !truth) => {
                let ((Ex::Var(n), Ex::Null) | (Ex::Null, Ex::Var(n))) = (&a.kind, &b.kind) else { return };
                if let Some((c, Ty::Opt(_))) = self.local(n) {
                    out.push(c)
                }
            }
            Ex::Call(f, args) if f == "isset" && truth && args.len() == 1 => {
                if let Ex::Var(n) = &args[0].kind {
                    if let Some((c, Ty::Opt(_))) = self.local(n) {
                        out.push(c)
                    }
                }
            }
            _ => {}
        }
    }
    fn learn(&mut self, e: &Expr, truth: bool) {
        let mut v = Vec::new();
        self.learns(e, truth, &mut v);
        self.known.extend(v);
        self.handed_out(e);
    }

    /// Gives true when the code after the statement is out of reach.
    fn stmt(&mut self, s: &Stmt) -> Res<bool> {
        let guard = MUTS.get() && match &s.kind {
            St::Expr(e) | St::Unset(e) | St::Let(_, _, e) | St::Unpack(_, e) | St::If(e, ..) | St::Loop(e, ..) | St::Foreach(e, ..) | St::Return(Some(e)) => crossed(e),
            St::Set(a, _, b) | St::Push(a, b) => crossed(a) || crossed(b),
            St::Echo(v) => crossing(&v.iter().collect::<Vec<_>>()) || v.iter().any(crossed),
            _ => false,
        };
        let before = std::mem::replace(&mut self.guard, guard);
        let r = self.stmt_in(s);
        self.guard = before;
        r
    }
    fn stmt_in(&mut self, s: &Stmt) -> Res<bool> {
        let line = self.line(s.pos);
        match &s.kind {
            St::Expr(e) => match &e.kind {
                Ex::Match(subject, arms) => self.match_stmt(subject, arms, e.pos),
                Ex::Receive(arms, after) => self.receive_stmt(arms, after.as_deref(), e.pos),
                Ex::Try(inner) => {
                    let v = self.try_(inner, e.pos)?;
                    self.drop(&v);
                    Ok(false)
                }
                _ => {
                    let v = self.expr(e, None)?;
                    self.drop(&v);
                    Ok(v.ty == Ty::Never)
                }
            },
            St::Echo(list) => {
                let mut parts = Vec::new();
                for e in list {
                    let v = self.expr(e, None)?;
                    parts.push(self.text_in(v, e.pos, true)?);
                }
                let args: Vec<_> = parts.iter().map(|v| v.c.as_str()).collect();
                self.put(format!("rt_echo(p, {}, (Str *[]){{ {} }});", args.len(), args.join(", ")));
                parts.iter().for_each(|v| self.drop(v));
                Ok(false)
            }
            St::Let(t, n, e) => {
                // The value is made first if it starts with `try`, which can return.
                let tried;
                let e = if let Ex::Try(inner) = &e.kind {
                    let v = self.try_(inner, e.pos)?;
                    let ty = v.ty.clone();
                    let c = self.own(v);
                    let name = format!("try{}", self.id());
                    self.declare_var(&name, ty, &c);
                    tried = Expr { kind: Ex::Var(name), pos: e.pos };
                    &tried
                } else {
                    e
                };
                if n == "this" {
                    return err(s.pos, "`$this` cannot be assigned to: a method returns a changed copy, made with `$this with { ... }`");
                }
                let old = self.local(n);
                if let (Some(t), None) = (t, &old) {
                    self.valid(t, s.pos)?;
                    let v = self.expr_as(e, t)?;
                    let known = self.is_set(e, &v);
                    let c = self.own(v);
                    let c = self.declare_var(n, t.clone(), &c);
                    if known {
                        self.known.insert(c);
                    }
                    return Ok(false);
                }
                if t.is_some() {
                    return err(s.pos, format!("`${n}` already exists here"));
                }
                if let Some((c, ty)) = old {
                    let v = self.expr(e, Some(&ty))?;
                    let sure = !matches!(v.ty, Ty::Opt(_) | Ty::Null);
                    let v = self.fit(v, &ty, e.pos)?;
                    let new = self.own(v);
                    if heap(&ty) {
                        let new = self.tmp(&ty, new);
                        self.put(format!("rel_{}(p, {c});\n{c} = {new};", mangle(&ty)));
                    } else {
                        self.put(format!("{c} = {new};"));
                    }
                    self.items.retain(|i| i.index != c);
                    self.chars.remove(&c);
                    self.known.remove(&c);
                    if sure && matches!(ty, Ty::Opt(_)) {
                        self.known.insert(c);
                    }
                    return Ok(false);
                }
                let v = self.expr(e, None)?;
                let v = self.loose(v, e.pos)?;
                match v.ty {
                    Ty::Void | Ty::Never => return err(e.pos, "this gives no value"),
                    Ty::Null => return err(e.pos, format!("write the type: `?int ${} = null`", if n.contains('$') { "x" } else { n })),
                    _ => {}
                }
                let ty = v.ty.clone();
                if let Some(byte) = self.chars.get(&v.c).cloned() {
                    // These texts are always there, so nobody counts who has them.
                    let c = self.declare_var(n, ty, &v.c);
                    self.chars.insert(c, byte);
                    return Ok(false);
                }
                let c = self.own(v);
                self.declare_var(n, ty, &c);
                Ok(false)
            }
            St::Unpack(targets, e) => {
                self.unpack(targets, e, s.pos)?;
                Ok(false)
            }
            St::Set(place, op, e) => {
                let ty = self.place_ty(place)?;
                if *op == Some(".") {
                    if ty != Ty::Str {
                        return err(s.pos, format!("`.=` needs a string, found {}", show(&ty)));
                    }
                    let v = self.expr(e, None)?;
                    let v = self.text(v, e.pos)?;
                    let c = self.own(v);
                    // Kept apart, since in `$a .= $a` the variable changes before this is dropped.
                    let v = Val { ty: Ty::Str, own: true, c: self.tmp(&Ty::Str, c) };
                    let at = self.place(place, false)?.0;
                    self.put(format!("{at} = rt_append(p, {at}, {});", v.c));
                    self.drop(&v);
                    return Ok(false);
                }
                // `$sum += $x` with small numbers cannot get far in one go.
                if let (Ex::Var(n), true, Some(_)) = (&place.kind, ty == Ty::Int, &self.fast) {
                    let c = self.local(n).unwrap().0;
                    let few = matches!(op, Some("+" | "-")) && self.bits(e).is_some();
                    let f = self.fast.as_mut().unwrap();
                    if few && f.totals.contains(&c) {
                        f.sums.insert(c.clone());
                        let v = self.expr_as(e, &Ty::Int)?;
                        let op = op.unwrap();
                        self.put(format!("{c} = {};", alt(format!("rt_{}(p, {line}, {c}, {})", if op == "+" { "add" } else { "sub" }, v.c), format!("{c} {op} {}", v.c))));
                        return Ok(false);
                    }
                    f.bad.insert(c);
                }
                let v = if op.is_none() { self.expr_as(e, &ty)? } else { self.expr(e, None)? };
                let new = if op.is_none() { self.own(v.clone()) } else { v.c.clone() };
                let new = Val { c: if v.ty == Ty::Null || literal_of(&v).is_some() { new } else { self.tmp(&v.ty, new) }, ..v };
                let (at, fresh) = self.place(place, op.is_none())?;
                if let Some(op) = op {
                    let old = Val { c: at.clone(), ty: ty.clone(), own: false };
                    let r = self.arith(op, old, new, line, s.pos)?;
                    let r = self.fit(r, &ty, s.pos)?;
                    self.put(format!("{at} = {};", r.c));
                } else {
                    if heap(&ty) {
                        let check = fresh.map(|f| format!("if (!{f}) ")).unwrap_or_default();
                        self.put(format!("{check}rel_{}(p, {at});", mangle(&ty)));
                    }
                    self.put(format!("{at} = {};", new.c));
                }
                Ok(false)
            }
            St::Push(place, e) => {
                let ty = self.place_ty(place)?;
                let Ty::Arr(elem) = &ty else {
                    return err(s.pos, format!("`[]` adds to an array without keys, found {}", show(&ty)));
                };
                let v = self.expr_as(e, elem)?;
                let v = self.own(v);
                let v = self.tmp(elem, v);
                let m = mangle(&ty);
                if let Some(s @ Steady { cap: Some(_), .. }) = self.steady(place) {
                    self.unshare_steady(&m, &s);
                    let Steady { c, d, len, cap, .. } = s;
                    let cap = cap.unwrap();
                    self.put(format!("if (unlikely({len} == {cap})) {{ {m}_grow(p, {c}); {d} = {c}->d; {cap} = {c}->cap; }}\n{d}[{len}++] = {v};\n{c}->len = {len};"));
                    return Ok(false);
                }
                let at = self.place(place, false)?.0;
                self.unshare(&m, &at);
                self.put(format!("if (unlikely({at}->len == {at}->cap)) {m}_grow(p, {at});\n{at}->d[{at}->len++] = {v};"));
                Ok(false)
            }
            St::Unset(e) => {
                let Ex::Index(base, key) = &e.kind else { return err(s.pos, "`unset()` removes a key: `unset($map[\"key\"])`") };
                let ty = self.place_ty(base)?;
                let Ty::Map(k, _) = &ty else { return err(s.pos, format!("`unset()` needs an array with keys, found {}", show(&ty))) };
                let key = self.expr_as(key, k)?;
                let at = self.place(base, false)?.0;
                self.put(format!("{at} = {}_unset(p, {at}, {});", mangle(&ty), key.c));
                self.drop(&key);
                Ok(false)
            }
            St::If(c, then, other) => {
                let v = self.expr_as(c, &Ty::Bool)?;
                let before = self.known.clone();
                self.put(format!("if ({})", v.c));
                self.learn(c, true);
                let a = self.scope(|g| g.block(then))?;
                self.known = before.clone();
                self.learn(c, false);
                self.put("else");
                let b = self.scope(|g| g.block(other))?;
                self.known = before;
                if a && !b {
                    self.learn(c, false);
                }
                if b && !a {
                    self.learn(c, true);
                }
                self.forget(then);
                self.forget(other);
                Ok(a && b)
            }
            St::Loop(c, body, step) => {
                let id = self.id();
                self.forget(body);
                self.forget(step);
                self.handed_out(c);
                let before = self.known.clone();
                let had = self.hold(Some(c), &[body, step]);
                if let Some((var, end, by)) = self.counting(c, body, step).filter(|_| brief(body)) {
                    self.put("for (;;) {\nRT_TICK(p);");
                    self.start_fast(&var, body);
                    let step_line = self.line(step[0].pos);
                    // The condition goes behind the fast part.
                    let start = self.out.len();
                    let v = self.expr_as(c, &Ty::Bool)?;
                    self.put(format!("if (!{}) break;", v.c));
                    let cond = version(&self.out.split_off(start), false);
                    self.learn(c, true);
                    let mut breaks = false;
                    let next = format!("__label__ next{id};\n");
                    self.two_versions(
                        &var,
                        &end,
                        &by,
                        |g| {
                            g.loops.push(Loop { depth: g.scopes.len(), id, breaks: false });
                            g.scope(|g| g.block(body))?;
                            breaks = g.loops.pop().unwrap().breaks;
                            Ok(())
                        },
                        |b| format!("do {{\n{next}{b}next{id}:;\n{var} += {by};\n}} while ({var} < lim);\nif ({var} >= {end}) break;\n"),
                        |b| format!("{cond}{{\n{next}{b}next{id}:;\n}}\n{var} = rt_add(p, {step_line}, {var}, {by});"),
                    )?;
                    self.put(format!("}}\nend{id}:;"));
                    self.release(had);
                    self.items.clear();
                    self.known = before;
                    if !breaks {
                        self.learn(c, false);
                    }
                    return Ok(false);
                }
                self.put("for (;;) {\nRT_TICK(p);");
                self.columns(c, body, step)?;
                let forever = matches!(c.kind, Ex::Bool(true));
                if !forever {
                    let v = self.expr_as(c, &Ty::Bool)?;
                    self.put(format!("if (!{}) break;", v.c));
                    self.learn(c, true);
                }
                self.loops.push(Loop { depth: self.scopes.len(), id, breaks: false });
                self.scope(|g| g.block(body))?;
                self.put(format!("next{id}:;"));
                self.scope(|g| g.block(step))?;
                self.put(format!("}}\nend{id}:;"));
                self.release(had);
                self.items.clear();
                self.known = before;
                let l = self.loops.pop().unwrap();
                if !l.breaks {
                    self.learn(c, false); // the only way out
                }
                Ok(forever && !l.breaks)
            }
            St::Foreach(e, None, v, body) if self.range_of(e).is_some() && self.local(v).is_none() && v != "this" => {
                // This only counts, and makes no array.
                let (from, to) = self.range_of(e).unwrap();
                let id = self.id();
                let st = |kind| Stmt { kind, pos: s.pos };
                let var = |n: &str| Expr { kind: Ex::Var(n.into()), pos: s.pos };
                let mut changed = HashSet::new();
                assigned(body, &mut changed);
                let (end, mut body) = (format!("e${id}"), body.clone());
                let i = if changed.contains(v) {
                    let i = format!("i${id}");
                    body.insert(0, st(St::Let(None, v.clone(), var(&i))));
                    i
                } else {
                    v.clone()
                };
                let one = Expr { kind: Ex::Int(1), pos: s.pos };
                self.stmt(&st(St::Block(vec![
                    st(St::Let(Some(Ty::Int), i.clone(), from.clone())),
                    st(St::Let(Some(Ty::Int), end.clone(), to.clone())),
                    st(St::Loop(Expr { kind: Ex::Bin("<=", Box::new(var(&i)), Box::new(var(&end))), pos: s.pos }, body, vec![st(St::Set(var(&i), Some("+"), one))])),
                ])))
            }
            St::Foreach(e, k, v, body) => {
                let list = self.expr(e, None)?;
                let (key, val) = match &list.ty {
                    Ty::Arr(t) => (Ty::Int, (**t).clone()),
                    Ty::Map(k, v) => ((**k).clone(), (**v).clone()),
                    t => return err(e.pos, format!("`foreach` needs an array, found {}", show(t))),
                };
                let map = matches!(list.ty, Ty::Map(..));
                let (id, before) = (self.id(), self.known.clone());
                self.forget(body);
                self.scope(|g| {
                    // Holding on to the array means that changes made in the loop go to a copy.
                    let ty = list.ty.clone();
                    let c = g.own(list);
                    let list = g.declare_var("", ty.clone(), &c);
                    let i = g.tmp(&Ty::Int, "-1");
                    let len = g.tmp(&Ty::Int, format!("{list}->{}", if map { "used" } else { "len" }));
                    let (data, t) = (format!("t{}", g.id()), if map { format!("{}_ent", mangle(&ty)) } else { g.cty(&val) });
                    g.put(format!("{t} *{data} = {list}->{};", if map { "e" } else { "d" }));
                    let had = g.hold(None, &[body]);
                    let quick = !map && brief(body);
                    if quick {
                        g.put(format!("for (;;) {{\nRT_TICK(p);\nint64_t at = {i} + 1;"));
                    } else {
                        g.put(format!("while (++{i} < {len}) {{\nRT_TICK(p);"));
                    }
                    if map {
                        g.put(format!("if (unlikely({}_dead({list}, {i}))) continue;", mangle(&ty)));
                    }
                    g.loops.push(Loop { depth: g.scopes.len(), id, breaks: false });
                    let whole = |g: &mut Self| g.scope(|g| {
                        for (name, ty, field) in [(k.as_ref(), key, ".k"), (Some(v), val, ".v")] {
                            let Some(name) = name else { continue };
                            if name == "this" {
                                return err(s.pos, "`$this` cannot be assigned to");
                            }
                            let c = if map { format!("{data}[{i}]{field}") } else if field == ".k" { i.clone() } else { format!("{data}[{i}]") };
                            let small = matches!(ty, Ty::Num(n, _) if n < 64).then(|| if let Ty::Num(n, _) = ty { n as u32 } else { 0 });
                            let v = g.loose(Val { c, ty, own: false }, s.pos)?;
                            let ty = v.ty.clone();
                            let c = g.own(v);
                            let c = g.declare_var(name, ty, &c);
                            if let Some(f) = g.fast.as_mut().filter(|f| !f.changed.contains(name)) {
                                if let Some(n) = small {
                                    f.bits.insert(c, n);
                                } else if field == ".k" {
                                    f.var = c;
                                }
                            }
                        }
                        g.block(body)
                    });
                    if quick {
                        g.start_fast("", body);
                        g.fast.as_mut().unwrap().inside.extend(k.iter().cloned().chain([v.clone()]));
                        let next = format!("__label__ next{id};\n");
                        g.two_versions(
                            "at",
                            &len,
                            "1",
                            |g| whole(g).map(|_| ()),
                            |b| format!("while (++{i} < lim) {{\n{next}{b}next{id}:;\n}}\n{i}--;\n"),
                            |b| format!("if (at >= {len}) break;\n{i} = at;\n{{\n{next}{b}next{id}:;\n}}"),
                        )?;
                    } else {
                        whole(g)?;
                    }
                    g.loops.pop();
                    g.release(had);
                    g.items.clear();
                    g.put(if quick { format!("}}\nend{id}:;") } else { format!("next{id}:;\n}}\nend{id}:;") });
                    Ok(false)
                })?;
                self.known = before;
                self.forget(body);
                Ok(false)
            }
            St::Block(b) => {
                let ends = self.scope(|g| g.block(b))?;
                Ok(ends)
            }
            St::Return(e) => {
                let ret = self.ret.clone();
                if ret == Ty::Never {
                    return err(s.pos, "a function of type `never` cannot return");
                }
                match e {
                    None if ret != Ty::Void => return err(s.pos, format!("expected {} to return", show(&ret))),
                    None => {
                        self.leave(0);
                        self.put("return;");
                    }
                    Some(e) => {
                        if ret == Ty::Void {
                            return err(e.pos, "this function returns nothing: give it a return type, such as `: int`");
                        }
                        let v = if let Ex::Try(inner) = &e.kind { self.try_(inner, e.pos)? } else { self.expr(e, Some(&ret))? };
                        let v = self.fit(v, &ret, e.pos)?;
                        let c = self.own(v);
                        let c = self.tmp(&ret, c);
                        self.leave(0);
                        self.put(format!("return {c};"));
                    }
                }
                Ok(true)
            }
            St::Break | St::Continue => {
                let stop = matches!(s.kind, St::Break);
                let Some(l) = self.loops.last_mut() else { return err(s.pos, "this is not inside a loop") };
                l.breaks |= stop;
                let (depth, id) = (l.depth, l.id);
                self.leave(depth);
                self.put(format!("goto {}{id};", if stop { "end" } else { "next" }));
                Ok(true)
            }
        }
    }
    /// `[$a, $b] = e`, written as statements that take one part after another from a variable that nobody can name.
    fn unpack(&mut self, targets: &[Target], e: &Expr, pos: usize) -> Res<()> {
        let var = |n: &String| Expr { kind: Ex::Var(n.clone()), pos: e.pos };
        let mut hidden = Vec::new();
        let mut from: Vec<Expr> = Vec::new();
        match &e.kind {
            // Each value has a type of its own here, and all are there before the first is assigned: `[$a, $b] = [$b, $a]`.
            Ex::List(items) if targets.iter().all(|t| t.key.is_none()) => {
                if items.len() < targets.len() {
                    return err(e.pos, format!("this gives {} of the {} values that are needed", items.len(), targets.len()));
                }
                for (i, item) in items.iter().enumerate() {
                    let name = format!("u${}", self.id());
                    // `null` and `[]` get their type from the variable, if it is there already.
                    let ty = match targets.get(i).map(|t| &t.to) {
                        Some(To::Place(p)) if !matches!(&p.kind, Ex::Var(n) if self.local(n).is_none()) => match &p.kind {
                            Ex::Var(n) if n != "this" => self.local(n).map(|l| l.1),
                            _ => Some(self.place_ty(p)?),
                        },
                        _ => None,
                    };
                    self.stmt(&Stmt { kind: St::Let(ty, name.clone(), item.clone()), pos: item.pos })?;
                    from.push(var(&name));
                    hidden.push(name);
                }
            }
            _ => {
                let name = format!("u${}", self.id());
                self.stmt(&Stmt { kind: St::Let(None, name.clone(), e.clone()), pos: e.pos })?;
                let ty = self.local(&name).unwrap().1;
                let keyed = targets.iter().find(|t| t.key.is_some());
                for (i, t) in targets.iter().enumerate() {
                    let at = |i: Expr| Ex::Index(Box::new(var(&name)), Box::new(i));
                    let kind = match (&ty, &t.key) {
                        (Ty::Opt(_), _) => return err(e.pos, format!("this can be null ({}): check it with `!= null` first", show(&ty))),
                        (Ty::Map(..), Some(k)) => at(k.clone()),
                        (Ty::Map(..), None) => return err(t.pos, "this array has keys, so write them here as well: `[\"key\" => $x] = ...`"),
                        (Ty::Arr(_), Some(k)) => at(k.clone()),
                        (Ty::Arr(_), None) => at(Expr { kind: Ex::Int(i as i64), pos: t.pos }),
                        _ => {
                            let Some(s) = self.struct_of(&ty).filter(|s| !s.fields.is_empty()) else {
                                return err(e.pos, format!("only arrays and structs can be taken apart like this, not {}", show(&ty)));
                            };
                            if let Some(k) = keyed {
                                return err(k.pos, format!("the fields of a struct are taken in their order, without keys: {}", names_of(&s.fields)));
                            }
                            if s.fields.len() != targets.len() {
                                return err(t.pos, format!("`{}` has {} fields ({}), not {}: use `_` for what you do not need", show(&ty), s.fields.len(), names_of(&s.fields), targets.len()));
                            }
                            Ex::Field(Box::new(var(&name)), s.fields[i].1.clone())
                        }
                    };
                    from.push(Expr { kind, pos: t.pos });
                }
                hidden.push(name);
            }
        }
        for (t, value) in targets.iter().zip(from) {
            let kind = match &t.to {
                To::Skip => continue,
                To::Place(Expr { kind: Ex::Var(n), .. }) => St::Let(None, n.clone(), value),
                To::Place(p) => St::Set(p.clone(), None, value),
                To::Parts(v) => St::Unpack(v.clone(), value),
            };
            self.stmt(&Stmt { kind, pos: if matches!(t.to, To::Parts(_)) { pos } else { t.pos } })?;
        }
        // Not kept until the end of the block, since an array that something else holds is copied when it is changed.
        for name in hidden {
            let scope = self.scopes.last_mut().unwrap();
            let l = scope.remove(scope.iter().rposition(|l| l.name == name).unwrap());
            if heap(&l.ty) {
                self.put(format!("rel_{}(p, {});", mangle(&l.ty), l.c));
            }
        }
        Ok(())
    }
    /// Whether a value that was made to fit a nullable type is known not to be null.
    fn is_set(&self, e: &Expr, v: &Val) -> bool {
        matches!(v.ty, Ty::Opt(_))
            && matches!(e.kind, Ex::Int(_) | Ex::Float(_) | Ex::Bool(_) | Ex::Str(_) | Ex::List(_) | Ex::Map(_) | Ex::New(..) | Ex::Case(..))
    }

    // ---- Places: what can stand on the left of `=` ----

    fn place_ty(&mut self, e: &Expr) -> Res<Ty> {
        match &e.kind {
            Ex::Var(n) if n == "this" => err(e.pos, "`$this` cannot be changed: return a changed copy, made with `$this with { ... }`"),
            Ex::Var(n) => match self.local(n) {
                Some((c, Ty::Opt(t))) if self.known.contains(&c) => Ok(*t),
                Some((_, t)) => Ok(t),
                None => err(e.pos, format!("`${n}` has no value yet")),
            },
            Ex::Index(b, _) => match self.place_ty(b)? {
                Ty::Arr(t) | Ty::Map(_, t) => Ok(*t),
                Ty::Str => err(e.pos, "a character of a string cannot be changed: put a new string together, for example with `substr()`"),
                t => err(e.pos, format!("expected an array, found {}", show(&t))),
            },
            Ex::Field(b, n) => {
                let t = self.place_ty(b)?;
                self.unsealed(&t, e.pos)?;
                self.field(&t, n, e.pos)
            }
            _ => err(e.pos, "this cannot be assigned to"),
        }
    }
    /// Copies what is in this place first if something else uses it too.
    fn unshare(&mut self, m: &str, at: &str) {
        self.put(format!("if (unlikely({at}->rc != 1)) {at} = {m}_copy(p, {at});"));
    }
    /// The place as something that C can assign to. Whatever is shared on the way there is copied first. With
    /// `create`, a key that is missing is added, and the second value tells at run time whether that happened.
    /// The address of a variable is never taken, so that it can stay in a register.
    fn place(&mut self, e: &Expr, create: bool) -> Res<(String, Option<String>)> {
        match &e.kind {
            Ex::Var(n) => {
                let (c, t) = self.local(n).unwrap();
                let scalar = matches!(&t, Ty::Opt(t) if !heap(t)) && self.known.contains(&c);
                self.items.retain(|i| i.index != c);
                self.chars.remove(&c);
                Ok((if scalar { format!("{c}.v") } else { c }, None))
            }
            Ex::Field(b, n) => {
                let whole = self.place_ty(b)?;
                let m = mangle(&whole);
                if let Some((s, t, at)) = self.item_of(b)? {
                    self.unshare_steady(&format!("arr_{}", mangle(&t)), &s);
                    let i = self.items[at].clone();
                    if !i.only {
                        // Others can stand for the same place.
                        let others = self.items.iter().filter(|o| o.array == i.array && o.ptr != i.ptr);
                        let again: String = others.map(|o| format!("{} = {}[{}]; ", o.ptr, s.d, o.index)).collect();
                        self.put(format!("if (unlikely({0}->rc != 1)) {{ {0} = {1}[{2}] = {m}_copy(p, {0}); {again}}}", i.ptr, s.d, i.index));
                        self.items[at].only = true;
                    }
                    return Ok((format!("{}->f_{n}", i.ptr), None));
                }
                let at = self.place(b, false)?.0;
                if heap(&whole) {
                    self.unshare(&m, &at);
                }
                Ok((format!("{at}{}f_{n}", dot(&whole)), None))
            }
            Ex::Index(b, i) => {
                let t = self.place_ty(b)?;
                let (m, line) = (mangle(&t), self.line(e.pos));
                match &t {
                    Ty::Map(k, _) => {
                        let key = self.expr_as(i, k)?;
                        let key = Val { c: self.tmp(k, &key.c), ..key };
                        let at = self.place(b, false)?.0;
                        self.unshare(&m, &at);
                        let mut fresh = None;
                        let slot = if create {
                            let f = format!("t{}", self.id());
                            self.put(format!("bool {f};"));
                            let slot = self.tmp(&Ty::Int, format!("{m}_slot(p, {at}, {}, &{f})", key.c));
                            fresh = Some(f);
                            slot
                        } else {
                            let slot = self.tmp(&Ty::Int, format!("{m}_find({at}, {})", key.c));
                            self.put(format!("if (unlikely({slot} < 0)) PANIC(p, {line}, \"this key is not in the array\");"));
                            slot
                        };
                        self.drop(&key);
                        Ok((format!("{at}->e[{slot}].v"), fresh))
                    }
                    _ => {
                        let index = i;
                        let i = self.expr_as(i, &Ty::Int)?;
                        let i = self.tmp(&Ty::Int, i.c);
                        if let Some(s) = self.steady(b) {
                            self.items.retain(|x| x.array != s.c); // something else may be put in this place
                            self.unshare_steady(&m, &s);
                            self.check(index, &i, &s.len, s.cap.is_none(), line);
                            return Ok((format!("{}[{i}]", s.d), None));
                        }
                        let at = self.place(b, false)?.0;
                        self.unshare(&m, &at);
                        self.put(format!("if (unlikely((uint64_t){i} >= (uint64_t){at}->len)) rt_panic_index(p, {line}, {i}, {at}->len);"));
                        Ok((format!("{at}->d[{i}]"), None))
                    }
                }
            }
            _ => unreachable!("place_ty() refuses it"),
        }
    }
    /// Refuses to make or change what only the standard library may, such as a permission.
    fn unsealed(&self, t: &Ty, pos: usize) -> Res<()> {
        match self.struct_of(t) {
            Some(s) if s.sealed && pos >= self.std_end => err(pos, format!("a `{}` cannot be made or changed here: it has to come from where it is given out", s.name)),
            _ => Ok(()),
        }
    }
    /// Refuses a private field in code of another namespace.
    fn shown(&self, s: &Struct, field: &str, pos: usize) -> Res<()> {
        if s.hidden.iter().any(|h| h == field) && !visible(&self.units, s.pos, pos) {
            return err(pos, format!("`{field}` of `{}` is private to {}", s.name, owner(&self.units, s.pos)));
        }
        Ok(())
    }
    fn field(&self, t: &Ty, name: &str, pos: usize) -> Res<Ty> {
        if let Some(s) = self.struct_of(t) {
            return match s.fields.iter().find(|f| f.1 == name) {
                Some(f) => self.shown(&s, name, pos).map(|_| f.0.clone()),
                None => err(pos, format!("`{}` has no field `{name}`", show(t))),
            };
        }
        if let Ty::Opt(_) = t {
            return err(pos, format!("this can be null ({}): check it with `!= null` first", show(t)));
        }
        if self.interface_of(t).is_some() {
            return err(pos, format!("`{}` is an interface, of which only the methods can be used", show(t)));
        }
        err(pos, format!("{} has no fields", show(t)))
    }

    // ---- Expressions ----

    fn expr(&mut self, e: &Expr, want: Option<&Ty>) -> Res<Val> {
        let v = self.expr_in(e, want)?;
        if !MUTS.get() {
            return Ok(v);
        }
        if matches!(e.kind, Ex::Cond(..) | Ex::Bin("&&" | "||" | "??", ..) | Ex::Match(..) | Ex::Receive(..) | Ex::Safe(..)) {
            self.handed_out(e);
        }
        if !self.guard || v.own || matches!(v.ty, Ty::Void | Ty::Never | Ty::Null | Ty::Ref(_)) || literal_of(&v).is_some() {
            return Ok(v);
        }
        let ty = v.ty.clone();
        let c = self.own(v);
        Ok(self.val(ty, c))
    }
    fn expr_in(&mut self, e: &Expr, want: Option<&Ty>) -> Res<Val> {
        let line = self.line(e.pos);
        let inner = match want {
            Some(Ty::Opt(t)) => Some(&**t),
            w => w,
        };
        let plain = |c: String, ty: Ty| Ok(Val { c, ty, own: false });
        match &e.kind {
            Ex::Int(v) => plain(format!("INT64_C({v})"), Ty::Int),
            Ex::Big(v) => plain(format!("UINT64_C({v})"), U64),
            Ex::Float(v) => plain(format!("{v:e}"), Ty::Float),
            Ex::Bool(v) => plain(v.to_string(), Ty::Bool),
            Ex::Null => plain("0".into(), Ty::Null),
            Ex::Str(pieces) => {
                let mut parts = Vec::new();
                for p in pieces {
                    parts.push(match p {
                        Piece::Lit(s) => self.literal(s),
                        Piece::Expr(e) => {
                            let v = self.expr(e, None)?;
                            self.text_in(v, e.pos, pieces.len() > 1)?
                        }
                    });
                }
                match parts.len() {
                    0 => Ok(self.literal("")),
                    1 => Ok(parts.pop().unwrap()),
                    _ => Ok(self.concat(parts)),
                }
            }
            Ex::Var(n) => match self.local(n) {
                Some((c, Ty::Opt(t))) if self.known.contains(&c) => plain(if heap(&t) { c } else { format!("{c}.v") }, *t),
                Some((c, t)) => plain(c, t),
                None if n == "this" => err(e.pos, "there is no `$this` here: only methods have one, and not the static ones"),
                None => err(e.pos, format!("`${n}` has no value here (a variable lives until the end of the block it was first set in)")),
            },
            Ex::Mut(n) if n == "this" => err(e.pos, "`$this` cannot be changed: return a changed copy, made with `$this with { ... }`"),
            Ex::Mut(n) => match self.local(n) {
                Some((c, t)) => plain(format!("&{c}"), Ty::Ref(Box::new(t))),
                None => err(e.pos, format!("`${n}` has no value here, so there is nothing to change")),
            },
            Ex::List(items) => {
                let mut elem = match inner {
                    Some(Ty::Arr(t)) => Some((**t).clone()),
                    Some(t @ Ty::Map(..)) if items.is_empty() => {
                        let m = mangle(t);
                        self.reg(t);
                        return Ok(self.val(t.clone(), format!("{m}_new(p)")));
                    }
                    _ => None,
                };
                let mut vals = Vec::new();
                for i in items {
                    let v = self.expr(i, elem.as_ref())?;
                    let t = elem.get_or_insert_with(|| v.ty.clone()).clone();
                    if matches!(t, Ty::Null | Ty::Void | Ty::Never) {
                        return err(i.pos, "write the type of the array, such as `array<?int> $x = [...]`");
                    }
                    let v = self.fit(v, &t, i.pos)?;
                    vals.push(self.own(v));
                }
                let Some(elem) = elem else {
                    return err(e.pos, "write the type of an empty array, such as `array<int> $x = []`");
                };
                let ty = Ty::Arr(Box::new(elem));
                self.reg(&ty);
                let m = mangle(&ty);
                let r = self.val(ty, format!("{m}_new(p, {})", vals.len()));
                for (i, v) in vals.iter().enumerate() {
                    self.put(format!("{}->d[{i}] = {v};", r.c));
                }
                self.put(format!("{}->len = {};", r.c, vals.len()));
                Ok(r)
            }
            Ex::Map(items) => {
                let mut types = match inner {
                    Some(Ty::Map(k, v)) => Some(((**k).clone(), (**v).clone())),
                    _ => None,
                };
                let mut vals = Vec::new();
                for (k, v) in items {
                    let kv = self.expr(k, None)?;
                    let kv = self.loose(kv, k.pos)?;
                    let vv = self.expr(v, types.as_ref().map(|t| &t.1))?;
                    let (kt, vt) = types.get_or_insert_with(|| (kv.ty.clone(), vv.ty.clone())).clone();
                    if kt != Ty::Int && kt != Ty::Str {
                        return err(k.pos, format!("array keys are int or string, found {}", show(&kt)));
                    }
                    if matches!(vt, Ty::Null | Ty::Void | Ty::Never) {
                        return err(v.pos, "write the type of the array, such as `array<string, ?int> $x = [...]`");
                    }
                    let kv = self.fit(kv, &kt, k.pos)?;
                    let vv = self.fit(vv, &vt, v.pos)?;
                    let vv = self.own(vv);
                    vals.push((kv, vv));
                }
                let (k, v) = types.unwrap();
                let ty = Ty::Map(Box::new(k), Box::new(v.clone()));
                self.reg(&ty);
                let m = mangle(&ty);
                let r = self.val(ty, format!("{m}_new(p)"));
                for (kv, vv) in vals {
                    self.put(format!(
                        "{{ bool fresh; int64_t i = {m}_slot(p, {r}, {k}, &fresh); if (!fresh) rel_{t}(p, {r}->e[i].v); {r}->e[i].v = {vv}; }}",
                        r = r.c, k = kv.c, t = mangle(&v)
                    ));
                    self.drop(&kv);
                }
                Ok(r)
            }
            Ex::New(name, args) => {
                if self.interfaces.contains_key(name) {
                    return err(e.pos, format!("`{name}` is an interface: make a struct that implements it"));
                }
                let Some(s) = self.structs.get(name).cloned() else { return err(e.pos, format!("there is no struct `{name}`")) };
                if !s.hidden.is_empty() && !visible(&self.units, s.pos, e.pos) {
                    return err(e.pos, format!("`{name}` has private fields, so only code in {} can make one with `new`", owner(&self.units, s.pos)));
                }
                let mut order = vec![None; s.fields.len()];
                for (i, (n, a)) in args.iter().enumerate() {
                    let at = match n {
                        Some(n) => s.fields.iter().position(|f| f.1 == *n),
                        None => (i < s.fields.len()).then_some(i),
                    };
                    let Some(at) = at else {
                        return err(a.pos, format!("`{name}` has no such field: it has {}", names_of(&s.fields)));
                    };
                    if order[at].replace(i).is_some() {
                        return err(a.pos, format!("`{}` is given twice", s.fields[at].1));
                    }
                }
                if let Some(i) = order.iter().position(|v| v.is_none()) {
                    return err(e.pos, format!("`{}` of `{name}` is missing", s.fields[i].1));
                }
                self.unsealed(&Ty::Named(name.clone(), vec![Ty::Void; s.generics.len()]), e.pos)?;
                // In the order in which they are written, since that is the order in which they are worked out.
                let types: Vec<Ty> = (0..args.len()).map(|i| s.fields[order.iter().position(|o| *o == Some(i)).unwrap()].0.clone()).collect();
                let exprs: Vec<Expr> = args.iter().map(|a| a.1.clone()).collect();
                let (vals, m) = self.arguments(&s.generics, &s.bounds, &types, &self.whole(name, &s.generics), &exprs, want, true, e.pos)?;
                let ty = self.whole(name, &s.generics).subst(&m);
                self.valid(&ty, e.pos)?;
                let vals: Vec<String> = vals.into_iter().map(|v| self.own(v)).collect();
                if !heap(&ty) {
                    self.reg(&ty);
                    let fields: String = order.iter().zip(&s.fields).map(|(o, f)| format!(".f_{} = {}, ", f.1, vals[o.unwrap()])).collect();
                    return Ok(self.val(ty.clone(), format!("({}){{ {fields}}}", mangle(&ty))));
                }
                let r = self.val(ty.clone(), format!("rt_alloc(p, sizeof({}))", mangle(&ty)));
                self.put(format!("{}->rc = 1;", r.c));
                for (o, f) in order.iter().zip(&s.fields) {
                    self.put(format!("{}->f_{} = {};", r.c, f.1, vals[o.unwrap()]));
                }
                Ok(r)
            }
            Ex::Case(en, case, args) => {
                let Some(d) = self.enums.get(en).cloned() else { return err(e.pos, format!("there is no enum `{en}`")) };
                let Some(tag) = d.cases.iter().position(|c| c.0 == *case) else {
                    return err(e.pos, format!("`{en}` has no case `{case}`"));
                };
                let fields = &d.cases[tag].1;
                let (args, order) = self.in_order(&format!("{en}::{case}"), fields, &[], args, e.pos)?;
                let types: Vec<Ty> = order.iter().map(|i| fields[*i].0.clone()).collect();
                let (vals, m) = self.arguments(&d.generics, &d.bounds, &types, &self.whole(en, &d.generics), &args, want, true, e.pos)?;
                let ty = self.whole(en, &d.generics).subst(&m);
                self.valid(&ty, e.pos)?;
                let name = mangle(&ty);
                self.reg(&ty);
                if fields.is_empty() {
                    return plain(format!("(&{name}_{case})"), ty);
                }
                let vals: Vec<String> = vals.into_iter().map(|v| self.own(v)).collect();
                let r = self.val(ty, format!("rt_alloc(p, sizeof({name}))"));
                self.put(format!("{0}->rc = 1;\n{0}->tag = {tag};", r.c));
                for (i, v) in order.iter().zip(&vals) {
                    self.put(format!("{}->u.c_{case}.a{i} = {v};", r.c));
                }
                Ok(r)
            }
            Ex::Const(name) => match self.consts.get(name).cloned() {
                Some(c) => self.expr(&c, want),
                None => err(e.pos, format!("there is no constant `{name}` (a variable starts with `$`)")),
            },
            Ex::Lambda(l) => self.lambda(l, want, e.pos),
            Ex::Ref(name) => {
                let f = self.find(name, e.pos)?;
                if f.params.iter().any(|p| matches!(p.0, Ty::Ref(_))) {
                    return err(e.pos, format!("`{name}()` changes a variable of its caller, so it can only be called"));
                }
                let params: Vec<_> = f.params.iter().enumerate().map(|(i, (t, _))| (f.generics.is_empty().then(|| t.clone()), format!("a{i}"))).collect();
                let args = params.iter().map(|(_, n)| Expr { kind: Ex::Var(n.clone()), pos: e.pos }).collect();
                let body = Body::Expr(Expr { kind: Ex::Call(name.clone(), args), pos: e.pos });
                self.lambda(&Lambda { params, ret: f.generics.is_empty().then(|| f.ret.clone()), body }, want, e.pos)
            }
            Ex::Safe(a, name, rest) => {
                // A nullable variable that is known not to be null right now is fine as well.
                let o = match &a.kind {
                    Ex::Var(n) if self.local(n).is_some() => {
                        let (c, ty) = self.local(n).unwrap();
                        Val { c, ty, own: false }
                    }
                    _ => self.expr(a, None)?,
                };
                let Ty::Opt(t) = o.ty.clone() else {
                    return err(e.pos, format!("{} is never null here, so write `->`", show(&o.ty)));
                };
                let ty = o.ty.clone();
                let c = self.own(o);
                let c = self.tmp(&ty, c);
                let there = present(&t, &c);
                let local = Local { name: name.clone(), c: if heap(&t) { c.clone() } else { format!("{c}.v") }, ty: *t, lent: false };
                let (v, code) = self.aside(|g| {
                    g.scopes.push(vec![local]);
                    let v = g.expr(rest, None);
                    g.scopes.pop();
                    v
                })?;
                let whole = Val { c, ty, own: true };
                if matches!(v.ty, Ty::Void | Ty::Never) {
                    self.put(format!("if ({there}) {{\n{code}}}"));
                    self.drop(&whole);
                    return Ok(Val { c: String::new(), ty: Ty::Void, own: false });
                }
                let ty = match &v.ty {
                    Ty::Null => return err(e.pos, "this gives no value"),
                    t @ Ty::Opt(_) => t.clone(),
                    t => Ty::Opt(Box::new(t.clone())),
                };
                self.reg(&ty);
                let r = self.dest(&ty);
                self.put(format!("if ({there}) {{\n{code}"));
                self.store(&r, v, e.pos)?;
                self.put("} else {");
                self.store(&r, Val { c: "0".into(), ty: Ty::Null, own: false }, e.pos)?;
                self.put("}");
                self.drop(&whole);
                Ok(r)
            }
            Ex::Named(..) => err(e.pos, "arguments only have names for functions that are declared with `function`: not for built-in ones, and not for those in a variable"),
            Ex::Try(_) => err(e.pos, "`try` can return, so it has to come first: `$x = try ...;`, `return try ...;` or `try ...;`"),
            Ex::Apply(f, args) => {
                let f = self.expr(f, None)?;
                self.apply(f, args, e.pos)
            }
            Ex::Call(name, args) => {
                if name == "count" {
                    if let Some(v) = self.fused(e) {
                        return Ok(v);
                    }
                }
                if BUILTINS.contains(&name.as_str()) || (name.starts_with("__") && e.pos < self.std_end) {
                    return self.builtin(name, args, e.pos, want);
                }
                if let ("parallel_map", [list, f]) = (self.std_name(name, e.pos), &args[..]) {
                    if let Some((from, to)) = self.range_of(list) {
                        return self.expr(&Expr { kind: Ex::Call("\\parallel_range".into(), vec![from.clone(), to.clone(), f.clone()]), pos: e.pos }, want);
                    }
                }
                if let Some(v) = self.fused(e) {
                    return Ok(v);
                }
                let f = self.find(name, e.pos)?;
                let (f, c, vals) = self.prepare(&f, args, want, true, e.pos)?;
                if let Some(t) = &f.receives {
                    if self.receives.as_ref() != Some(t) {
                        return err(e.pos, format!("`{name}()` receives {0} messages, so only a function that `receives {0}` can call it (or `spawn` it)", show(t)));
                    }
                }
                if (f.pos < self.std_end || f.c.is_some()) && e.pos >= self.std_end {
                    self.put(format!("p->at = {line};")); // so that a crash in there can tell who called
                }
                self.call(c, vals, &f.ret)
            }
            Ex::Method(obj, name, args) => {
                let o = self.expr(obj, None)?;
                if let Ty::Opt(_) = &o.ty {
                    return err(e.pos, format!("this can be null ({}): check it with `!= null` first", show(&o.ty)));
                }
                if let Some(i) = self.interface_of(&o.ty) {
                    let Some(m) = i.methods.iter().find(|m| m.name == *name).cloned() else {
                        return err(e.pos, format!("`{}` has no method `{name}()`", show(&o.ty)));
                    };
                    let c = self.need_method(&o.ty, name);
                    let (m, _, mut vals) = self.prepare(&Rc::new(m), args, want, false, e.pos)?;
                    vals.insert(0, o);
                    return self.call(c, vals, &m.ret);
                }
                let Some(m) = self.methods_of(&o.ty).into_iter().find(|m| m.name == *name) else {
                    // A field that holds a function.
                    if self.struct_of(&o.ty).is_some_and(|s| s.fields.iter().any(|f| f.1 == *name && matches!(f.0, Ty::Fn(..)))) {
                        let ty = self.field(&o.ty, name, e.pos)?;
                        let c = format!("{}->f_{name}", o.c);
                        let f = self.part(o, c, ty);
                        return self.apply(f, args, e.pos);
                    }
                    if let Ty::Named(n, _) = &o.ty {
                        if self.funcs.contains_key(&format!("f_{}", in_c(&format!("{n}::{name}")))) {
                            return err(e.pos, format!("`{name}()` is static, so it belongs to the type: write `{n}::{name}()`"));
                        }
                    }
                    return err(e.pos, format!("{} has no method `{name}()`", show(&o.ty)));
                };
                if m.private && !visible(&self.units, m.pos, e.pos) {
                    return err(e.pos, format!("`{name}()` of {} is private to {}", show(&o.ty), owner(&self.units, m.pos)));
                }
                let c = format!("m_{}${name}", mangle(&o.ty));
                let m = Rc::new(m);
                self.need_func(c.clone(), m.clone(), Some(o.ty.clone()));
                let (m, _, mut vals) = self.prepare(&m, args, want, false, e.pos)?;
                vals.insert(0, o);
                self.call(c, vals, &m.ret)
            }
            Ex::Field(obj, name) => {
                if let Some((_, t, at)) = self.item_of(obj)? {
                    let ty = self.field(&t, name, e.pos)?;
                    return Ok(Val { c: format!("{}->f_{name}", self.items[at].ptr), ty, own: false });
                }
                let o = self.expr(obj, None)?;
                let ty = self.field(&o.ty, name, e.pos)?;
                let c = format!("{}{}f_{name}", o.c, dot(&o.ty));
                Ok(self.part(o, c, ty))
            }
            Ex::Index(obj, i) => {
                if let Some((r, t)) = self.row(obj) {
                    let index = i;
                    let i = self.expr_as(i, &Ty::Int)?;
                    let i = self.tmp(&Ty::Int, i.c);
                    let steady = self.fast.as_ref().is_some_and(|f| f.var != r.index);
                    self.check(index, &i, &r.len, steady, line);
                    return Ok(Val { c: format!("{}[{i}]", r.d), ty: t, own: false });
                }
                self.spread(obj);
                let o = self.expr(obj, None)?;
                let m = mangle(&o.ty);
                match o.ty.clone() {
                    Ty::Arr(t) => {
                        let index = i;
                        let i = self.expr_as(i, &Ty::Int)?;
                        let i = self.tmp(&Ty::Int, i.c);
                        if let Some(s) = self.steady(obj) {
                            self.check(index, &i, &s.len, s.cap.is_none(), line);
                            return Ok(Val { c: format!("{}[{i}]", s.d), ty: *t, own: false });
                        }
                        self.put(format!("if (unlikely((uint64_t){i} >= (uint64_t){0}->len)) rt_panic_index(p, {line}, {i}, {0}->len);", o.c));
                        let c = format!("{}->d[{i}]", o.c);
                        Ok(self.part(o, c, *t))
                    }
                    Ty::Map(k, v) => {
                        let key = self.expr_as(i, &k)?;
                        let slot = self.tmp(&Ty::Int, format!("{m}_find({}, {})", o.c, key.c));
                        self.drop(&key);
                        self.put(format!("if (unlikely({slot} < 0)) PANIC(p, {line}, \"this key is not in the array\");"));
                        let c = format!("{}->e[{slot}].v", o.c);
                        Ok(self.part(o, c, *v))
                    }
                    Ty::Str => {
                        let mut by = self.offset(i);
                        let i = self.expr_as(i, &Ty::Int)?;
                        let mut get = format!("rt_char_at({}, {})", o.c, i.c);
                        let mut code = format!("if (unlikely((uint64_t){{at}} >= (uint64_t){}->len)) rt_panic_char(p, {line});", o.c);
                        by = by.filter(|_| matches!(&obj.kind, Ex::Var(n) if !self.fast.as_ref().unwrap().changed.contains(n)));
                        if let Some(by) = by {
                            self.fast.as_mut().unwrap().limits.push((format!("{}->len", o.c), by));
                            get = alt(get, &i.c);
                            code = alt(code, "");
                        }
                        let at = self.tmp(&Ty::Int, get);
                        self.put(code.replace("{at}", &at));
                        let byte = self.tmp(&Ty::Num(8, false), format!("(unsigned char){}->d[{at}]", o.c));
                        let c = self.tmp(&Ty::Str, format!("rt_char({byte})"));
                        self.chars.insert(c.clone(), byte);
                        self.drop(&o);
                        plain(c, Ty::Str)
                    }
                    t => err(e.pos, format!("expected an array, found {}", show(&t))),
                }
            }
            Ex::With(obj, fields) => {
                let o = self.expr(obj, None)?;
                let ty = o.ty.clone();
                self.unsealed(&ty, e.pos)?;
                if self.struct_of(&ty).is_none() {
                    return err(e.pos, format!("`with` needs a struct, found {}", show(&ty)));
                }
                let mut vals = Vec::new();
                let mut seen = HashSet::new();
                for (n, v) in fields {
                    let t = self.field(&ty, n, v.pos)?;
                    if !seen.insert(n) {
                        return err(v.pos, format!("`{n}` is given twice"));
                    }
                    let v = self.expr_as(v, &t)?;
                    let v = self.own(v);
                    vals.push((n, self.tmp(&t, v), t));
                }
                let c = self.own(o);
                let r = self.val(ty.clone(), c);
                if heap(&ty) {
                    self.unshare(&mangle(&ty), &r.c);
                }
                for (n, v, t) in vals {
                    if heap(&t) {
                        self.put(format!("rel_{}(p, {}->f_{n});", mangle(&t), r.c));
                    }
                    self.put(format!("{}{}f_{n} = {v};", r.c, dot(&ty)));
                }
                Ok(r)
            }
            Ex::Not(a) => {
                let v = self.expr_as(a, &Ty::Bool)?;
                plain(format!("(!{})", v.c), Ty::Bool)
            }
            Ex::Flip(a) => {
                let v = self.expr(a, None)?;
                if !whole(&v.ty) {
                    return err(e.pos, format!("`~` needs a whole number, found {}", show(&v.ty)));
                }
                plain(format!("(({})~{})", cty(&v.ty), v.c), v.ty)
            }
            Ex::Neg(a) => {
                match a.kind {
                    Ex::Int(v) if v > 0 => return plain(format!("INT64_C(-{v})"), Ty::Int),
                    Ex::Big(v) if v == 1 << 63 => return plain("INT64_MIN".into(), Ty::Int),
                    _ => {}
                }
                let v = self.expr(a, None)?;
                let v = self.loose(v, a.pos)?;
                match v.ty {
                    Ty::Int => Ok(self.val(Ty::Int, format!("rt_sub(p, {line}, 0, {})", v.c))),
                    Ty::Float => plain(format!("(-{})", v.c), Ty::Float),
                    t => err(e.pos, format!("`-` needs a number, found {}", show(&t))),
                }
            }
            Ex::Bin(op, a, b) => self.binary(op, a, b, e.pos, want),
            Ex::Cond(c, a, b) => {
                let v = self.expr_as(c, &Ty::Bool)?;
                let known = self.known.clone();
                self.learn(c, true);
                let (a_val, a_code) = self.aside(|g| g.expr(a, want))?;
                self.known = known.clone();
                self.learn(c, false);
                let (b_val, b_code) = self.aside(|g| g.expr(b, want))?;
                self.known = known;
                let ty = join(&a_val.ty, &b_val.ty, want);
                if matches!(ty, Ty::Void | Ty::Null) {
                    return err(e.pos, "this gives no value");
                }
                let r = self.dest(&ty);
                self.put(format!("if ({}) {{\n{a_code}", v.c));
                self.store(&r, a_val, a.pos)?;
                self.put(format!("}} else {{\n{b_code}"));
                self.store(&r, b_val, b.pos)?;
                self.put("}");
                Ok(r)
            }
            Ex::Match(subject, arms) => self.arms_value(want, e.pos, |g, r| g.match_arms(subject, arms, e.pos, r)),
            Ex::Receive(arms, after) => self.arms_value(want, e.pos, |g, r| g.receive_arms(arms, after.as_deref(), e.pos, r)),
            Ex::Spawn(name, args) => self.spawn(name, args, false, e.pos),
        }
    }
    fn spawn(&mut self, name: &str, args: &[Expr], link: bool, pos: usize) -> Res<Val> {
        let line = self.line(pos);
        let f = self.find(name, pos)?;
        let (f, c, vals) = self.prepare(&f, args, None, false, pos)?;
        if f.ret != Ty::Void && f.ret != Ty::Never {
            return err(pos, format!("`{name}()` returns {}, which nobody would get: send it as a message instead", show(&f.ret)));
        }
        f.params.iter().try_for_each(|t| self.sendable(&t.0, pos))?;
        self.encode(vals);
        self.spawned.insert(c.clone(), f.clone());
        let ty = Ty::Pid(Box::new(f.receives.clone().unwrap_or(Ty::Void)));
        Ok(self.val(ty, format!("rt_spawn(p, {line}, s_{c}, \"{}\", {}, {link})", f.name.replace('\\', "\\\\"), f.max.unwrap_or(0))))
    }
    /// The type of a generic struct or enum with its parameters still open.
    fn whole(&self, name: &str, generics: &[String]) -> Ty {
        Ty::Named(name.into(), generics.iter().map(|g| Ty::Named(g.clone(), Vec::new())).collect())
    }
    /// Works out arguments, and with them the type parameters. `first` means that the type that is wanted counts
    /// for more than the arguments do.
    #[allow(clippy::too_many_arguments)]
    fn arguments(&mut self, generics: &[String], bounds: &[Vec<Ty>], types: &[Ty], ret: &Ty, args: &[Expr], want: Option<&Ty>, first: bool, pos: usize) -> Res<(Vec<Val>, Subst)> {
        let mut m = Subst::new();
        let mut out: Vec<Option<(Val, String)>> = args.iter().map(|_| None).collect();
        if !generics.is_empty() {
            if let (true, Some(w)) = (first, want) {
                unify(ret, w, generics, &mut m);
            }
            // First what has a type of its own, then what needs a hint, then functions, whose parameters come from
            // the others. The code is put in order again afterwards.
            // A number in `T $value` can be of any type, so what `array<T>` is given counts first.
            let bare = |i: usize| matches!(&types[i], Ty::Named(n, a) if a.is_empty() && generics.contains(n));
            let rank = |i: usize, e: &Expr| match &e.kind {
                Ex::Lambda(_) | Ex::Ref(_) => 2,
                _ if bare(i) => 1,
                Ex::List(v) if v.is_empty() => 1,
                Ex::Null | Ex::Case(..) => 1,
                _ => 0,
            };
            for round in 0..3 {
                if let (2, false, Some(w)) = (round, first, want) {
                    unify(ret, w, generics, &mut m);
                }
                for (i, a) in args.iter().enumerate().filter(|(i, a)| rank(*i, a) == round) {
                    let t = types[i].subst(&m);
                    let r = if !t.mentions(generics) {
                        self.aside(|g| g.expr_as(a, &t))?
                    } else if let (2, Ty::Fn(params, ret)) = (round, &t) {
                        // `never` stands for what is not known yet.
                        let open = |t: &Ty| if t.mentions(generics) { Ty::Never } else { t.clone() };
                        let hint = Ty::Fn(params.iter().map(open).collect(), Box::new(open(ret)));
                        self.aside(|g| g.expr(a, Some(&hint)))?
                    } else {
                        self.aside(|g| g.expr(a, None))?
                    };
                    let ty = self.seen_as(&t, &r.0.ty);
                    unify(&t, &ty, generics, &mut m);
                    out[i] = Some(r);
                }
                // In `<T, S: Source<T>>` the type for `S` also tells what `T` is.
                for (g, b) in generics.iter().zip(bounds) {
                    let Some(t) = m.get(g).cloned() else { continue };
                    for b in b {
                        unify(b, &self.seen_as(b, &t), generics, &mut m);
                    }
                }
            }
            if let Some(w) = want {
                unify(ret, w, generics, &mut m);
            }
            if let Some(g) = generics.iter().find(|g| !m.contains_key(*g)) {
                return err(pos, format!("cannot tell what `{}` is here: write the type, as in `type $x = ...`", g.trim_end_matches('\'')));
            }
        }
        let mut vals = Vec::new();
        for ((a, t), v) in args.iter().zip(types).zip(out) {
            let t = t.subst(&m);
            self.valid(&t, a.pos)?;
            let v = match v {
                Some((v, code)) => {
                    self.out += &code;
                    self.fit(v, &t, a.pos)?
                }
                None => self.expr_as(a, &t)?,
            };
            vals.push(v);
        }
        let given: Vec<(&String, usize)> = args.iter().filter_map(|a| if let Ex::Mut(n) = &a.kind { Some((n, a.pos)) } else { None }).collect();
        for (i, (n, pos)) in given.iter().enumerate() {
            if given[..i].iter().any(|g| g.0 == *n) {
                return err(*pos, format!("`${n}` can only be changed by one parameter at a time"));
            }
            self.handed_out(&args[args.iter().position(|a| a.pos == *pos).unwrap()]);
        }
        Ok((vals, m))
    }
    /// Where `Source<T>` is expected and a struct is given: the `Source<int>` that this struct implements.
    fn seen_as(&self, open: &Ty, t: &Ty) -> Ty {
        if let Ty::Named(n, _) = open {
            if self.interfaces.contains_key(n) {
                return self.implements(t).into_iter().find(|i| matches!(i, Ty::Named(k, _) if k == n)).unwrap_or_else(|| t.clone());
            }
        }
        t.clone()
    }
    /// Works out the arguments of a call, and which version of the function it needs.
    fn prepare(&mut self, f: &Rc<Func>, args: &[Expr], want: Option<&Ty>, call: bool, pos: usize) -> Res<(Rc<Func>, String, Vec<Val>)> {
        let (all, order) = self.in_order(&format!("{}()", f.name), &f.params, &f.defaults, args, pos)?;
        let types: Vec<Ty> = order.iter().map(|i| f.params[*i].0.clone()).collect();
        let (vals, m) = self.arguments(&f.generics, &f.bounds, &types, &f.ret, &all, want, false, pos)?;
        let mut vals: Vec<(usize, Val)> = order.into_iter().zip(vals).collect();
        vals.sort_by_key(|v| v.0);
        let vals: Vec<Val> = vals.into_iter().map(|v| v.1).collect();
        let mut name = self.function_name(f);
        // A function that is given one gets a version for it, in which that is called without a pointer.
        let mut direct = Vec::new();
        if call && f.c.is_none() && f.receives.is_none() && self.depth < 3 {
            direct.extend(vals.iter().enumerate().filter_map(|(i, v)| Some((i, *self.made.get(&v.c).or(self.direct.get(&v.c))?))));
        }
        let known: String = direct.iter().map(|(i, id)| format!("$F{i}_{id}")).collect();
        if f.generics.is_empty() {
            if !direct.is_empty() {
                name += &known;
                self.need_direct(name.clone(), f.clone(), direct);
                return Ok((f.clone(), name, vals));
            }
            if self.funcs.get(&name).is_some_and(|g| Rc::ptr_eq(f, g)) {
                self.need_func(name.clone(), f.clone(), None);
            }
            return Ok((f.clone(), name, vals));
        }
        let found: Vec<Ty> = f.generics.iter().map(|g| m[g].clone()).collect();
        self.bounded(&f.generics, &f.bounds, &found, &format!("{}()", f.name), pos)?;
        name += &format!("$L{}$R", f.generics.iter().map(|g| exact(&m[g])).collect::<Vec<_>>().join("$C"));
        let f = Rc::new(f.subst(&m));
        if direct.is_empty() {
            self.need_func(name.clone(), f.clone(), None);
        } else {
            name += &known;
            self.need_direct(name.clone(), f.clone(), direct);
        }
        Ok((f, name, vals))
    }
    /// The name of a function of the standard library, or nothing if a program calls one of its own.
    fn std_name<'a>(&self, name: &'a str, pos: usize) -> &'a str {
        let std = pos >= self.std_end && self.find(name, pos).is_ok_and(|f| f.pos < self.std_end);
        if std { name.trim_start_matches('\\') } else { "" }
    }
    /// The first and the last number of `range($a, $b)`.
    fn range_of<'a>(&self, e: &'a Expr) -> Option<(&'a Expr, &'a Expr)> {
        let Ex::Call(n, a) = &e.kind else { return None };
        match &a[..] {
            [a, b] if self.std_name(n, e.pos) == "range" && !matches!((&a.kind, &b.kind), (Ex::Named(..), _) | (_, Ex::Named(..))) => Some((a, b)),
            _ => None,
        }
    }
    /// Takes `array_map()` and `array_filter()` around each other apart, if their functions are small. Gives the array that all
    /// starts with, and what is done to each item: true for a map.
    fn chain<'a>(&self, e: &'a Expr, steps: &mut Vec<(bool, &'a str, &'a Expr)>) -> &'a Expr {
        if let Ex::Call(n, a) = &e.kind {
            let (list, f, map) = match (self.std_name(n, e.pos), &a[..]) {
                ("array_map", [f, list]) => (list, f, true),
                ("array_filter", [list, f]) => (list, f, false),
                _ => return e,
            };
            if let Some((name, body)) = small_lambda(f) {
                let from = self.chain(list, steps);
                steps.push((map, name, body));
                return from;
            }
        }
        e
    }
    /// `array_sum(array_map($f, array_filter($list, $g)))` and the like in a single loop, without the arrays in between, as
    /// iterators in Rust do it. None if it is something else, or if there is a mistake in it, which the usual way then reports.
    fn fused(&mut self, e: &Expr) -> Option<Val> {
        let Ex::Call(name, args) = &e.kind else { return None };
        let mut steps = Vec::new();
        let sink = if name == "count" { "count" } else { self.std_name(name, e.pos) };
        let (from, last) = match (sink, &args[..]) {
            ("array_sum" | "count", [list]) => (self.chain(list, &mut steps), None),
            ("array_any" | "array_all", [list, f]) => (self.chain(list, &mut steps), Some(small_lambda(f)?)),
            ("array_map" | "array_filter", _) => (self.chain(e, &mut steps), None),
            _ => return None,
        };
        let least = if matches!(sink, "array_map" | "array_filter") { 2 } else { 1 };
        let range = self.range_of(from);
        if steps.len() < least && (range.is_none() || sink == "count" || (least == 2 && steps.is_empty())) {
            return None;
        }
        // All of it is tried on a copy.
        let out = std::mem::take(&mut self.out);
        let mut g = self.clone();
        self.out = out;
        let v = g.fuse(sink, from, range, &steps, last, e.pos).ok()?;
        let code = std::mem::replace(&mut g.out, std::mem::take(&mut self.out));
        *self = g;
        let r = self.dest(&v.ty);
        self.put(format!("{{\n{code}{} = {};\n}}", r.c, v.c));
        Some(r)
    }
    fn fuse(&mut self, sink: &str, from: &Expr, range: Option<(&Expr, &Expr)>, steps: &[(bool, &str, &Expr)], last: Option<(&str, &Expr)>, pos: usize) -> Res<Val> {
        let no = || err(pos, "not made for this");
        let (id, depth) = (self.id(), self.scopes.len());
        let (item, list, end, out) = (format!("i${id}"), format!("l${id}"), format!("e${id}"), format!("o${id}"));
        let ex = |kind| Expr { kind, pos };
        let st = |kind| Stmt { kind, pos };
        let var = |n: &str| ex(Ex::Var(n.into()));
        self.scopes.push(Vec::new());
        // A small number would be an int in the loop, and then wrap elsewhere.
        let odd = |t: &Ty| *t != wide(t) || matches!(t, Ty::Null | Ty::Never | Ty::Void);
        let ty = if let Some((a, b)) = range {
            self.stmt(&st(St::Let(Some(Ty::Int), item.clone(), a.clone())))?;
            self.stmt(&st(St::Let(Some(Ty::Int), end.clone(), b.clone())))?;
            Ty::Int
        } else {
            let v = self.expr(from, None)?;
            let Ty::Arr(t) = v.ty.clone() else { return no() };
            let ty = v.ty.clone();
            let c = self.own(v);
            self.declare_var(&list, ty, &c);
            *t
        };
        if odd(&ty) {
            return no();
        }
        // What is done with an item, and its type at the end of that.
        let mut probe = self.clone();
        probe.scopes.push(Vec::new());
        if range.is_none() {
            probe.declare_var(&item, ty, "0");
        }
        let (mut now, mut parts) = (item.clone(), Vec::new());
        for (k, (map, name, body)) in steps.iter().enumerate() {
            let mut body = (*body).clone();
            rename(&mut body, name, &now);
            if *map {
                let ty = probe.expr(&body, None)?.ty;
                if odd(&ty) {
                    return no();
                }
                now = format!("m{k}${id}");
                probe.declare_var(&now, ty, "0");
                parts.push((Some(now.clone()), body));
            } else {
                parts.push((None, body));
            }
        }
        let ty = probe.local(&now).unwrap().1;
        let zero = |n| ex(Ex::Int(n));
        let (start, mut inner) = match (sink, last) {
            ("array_sum", _) => {
                if !number(&ty) {
                    return no();
                }
                let sum = Ty::Named("__Wide".into(), vec![ty]).subst(&Subst::new());
                (St::Let(Some(sum), out.clone(), zero(0)), vec![st(St::Set(var(&out), Some("+"), var(&now)))])
            }
            ("count", _) => (St::Let(None, out.clone(), zero(0)), vec![st(St::Set(var(&out), Some("+"), zero(1)))]),
            (_, Some((name, body))) => {
                let mut body = body.clone();
                rename(&mut body, name, &now);
                let any = sink == "array_any";
                let stop = vec![st(St::Let(None, out.clone(), ex(Ex::Bool(any)))), st(St::Break)];
                let c = if any { body } else { ex(Ex::Not(Box::new(body))) };
                (St::Let(None, out.clone(), ex(Ex::Bool(!any))), vec![st(St::If(c, stop, Vec::new()))])
            }
            _ => (St::Let(Some(Ty::Arr(Box::new(ty))), out.clone(), ex(Ex::List(Vec::new()))), vec![st(St::Push(var(&out), var(&now)))]),
        };
        for (to, e) in parts.into_iter().rev() {
            match to {
                Some(n) => inner.insert(0, st(St::Let(None, n, e))),
                None => inner = vec![st(St::If(e, inner, Vec::new()))],
            }
        }
        self.stmt(&st(start))?;
        self.stmt(&st(if range.is_some() {
            St::Loop(ex(Ex::Bin("<=", Box::new(var(&item)), Box::new(var(&end)))), inner, vec![st(St::Set(var(&item), Some("+"), zero(1)))])
        } else {
            St::Foreach(var(&list), None, item, inner)
        }))?;
        let v = self.expr(&var(&out), None)?;
        let ty = v.ty.clone();
        let c = self.own(v);
        let c = self.tmp(&ty, c);
        self.leave(depth);
        self.scopes.pop();
        Ok(Val { c, own: heap(&ty), ty })
    }
    fn apply(&mut self, f: Val, args: &[Expr], pos: usize) -> Res<Val> {
        let Ty::Fn(params, ret) = f.ty.clone() else { return err(pos, format!("{} is not a function", show(&f.ty))) };
        if params.len() != args.len() {
            return err(pos, format!("this function takes {}, not {}", params.len(), args.len()));
        }
        let mut vals = vec![f.clone()];
        let mut types = String::new();
        for (a, t) in args.iter().zip(&params) {
            vals.push(self.expr_as(a, t)?);
            types += &format!(", {}", self.cty(t));
        }
        if let Some(id) = self.direct.get(&f.c) {
            return self.call(format!("c{id}"), vals, &ret);
        }
        let r = self.cty(&ret);
        self.call(format!("(({r} (*)(clo *{types})){}->vt->call)", f.c), vals, &ret)
    }
    /// A function as a value. The variables from around it that it uses are copied into it.
    fn lambda(&mut self, l: &Lambda, want: Option<&Ty>, pos: usize) -> Res<Val> {
        let hint = match want {
            Some(Ty::Opt(t)) => Some(&**t),
            w => w,
        };
        let (hints, want_ret) = match hint {
            Some(Ty::Fn(p, r)) if p.len() == l.params.len() => (p.clone(), Some((**r).clone())),
            Some(Ty::Fn(p, _)) => return err(pos, format!("this function has to take {} parameters, not {}", p.len(), l.params.len())),
            _ => (vec![Ty::Never; l.params.len()], None),
        };
        let mut types = Vec::new();
        for ((t, n), hint) in l.params.iter().zip(hints) {
            let mut t = t.clone().unwrap_or(hint);
            // In `fn($to) => Msg::Get($to)` the case tells the type.
            if let (Ty::Never, Body::Expr(Expr { kind: Ex::Case(e, case, args), .. })) = (&t, &l.body) {
                let at = args.iter().position(|a| matches!(&a.kind, Ex::Var(v) if v == n));
                let case = self.enums.get(e).and_then(|e| e.cases.iter().find(|c| c.0 == *case).filter(|_| e.generics.is_empty()));
                if let Some(f) = at.and_then(|i| case?.1.get(i)) {
                    t = f.0.clone();
                }
            }
            if t == Ty::Never {
                return err(pos, format!("write the type of `${n}`, as in `fn(int ${n}) => ...`"));
            }
            self.valid(&t, pos)?;
            types.push(t);
        }
        let mut used: Vec<String> = Vec::new();
        visit_body(&mut l.body.clone(), &mut |n| {
            if let Node::Var(n) = n {
                if !used.iter().any(|u| u == n) && !l.params.iter().any(|p| p.1 == *n) {
                    used.push(n.to_string())
                }
            }
        });
        used.retain(|n| self.local(n).is_some());
        let mut kept = Vec::new();
        let mut changed = HashSet::new();
        if let Body::Block(b) = &l.body {
            assigned(b, &mut changed);
        }
        let inside: HashMap<String, usize> = used.iter().filter(|n| !changed.contains(*n)).filter_map(|n| Some((n.clone(), *self.direct.get(&self.local(n)?.0)?))).collect();
        for n in &used {
            let v = self.expr(&Expr { kind: Ex::Var(n.clone()), pos }, None)?;
            let ty = v.ty.clone();
            kept.push((n.clone(), ty, self.own(v)));
        }
        // From here on inside the new function.
        let id = self.id();
        let ret = l.ret.clone().or(want_ret).filter(|t| *t != Ty::Never || l.ret.is_some());
        if let Some(t) = &ret {
            self.valid(t, pos)?;
        }
        if ret.is_none() && matches!(l.body, Body::Block(_)) {
            return err(pos, "write what this function returns, as in `fn(int $x): int { ... }`");
        }
        let out = std::mem::take(&mut self.out);
        let scopes = std::mem::replace(&mut self.scopes, vec![Vec::new()]);
        let loops = std::mem::take(&mut self.loops);
        let known = std::mem::take(&mut self.known);
        let (steady, rows, items) = (std::mem::take(&mut self.steady), std::mem::take(&mut self.rows), std::mem::take(&mut self.items));
        let old_ret = std::mem::replace(&mut self.ret, ret.clone().unwrap_or(Ty::Null));
        let receives = self.receives.take();
        let direct = std::mem::take(&mut self.direct);
        let r = self.lambda_body(l, id, &types, &kept, &inside, ret);
        self.direct = direct;
        let body = std::mem::replace(&mut self.out, out);
        (self.steady, self.rows, self.items) = (steady, rows, items);
        (self.scopes, self.loops, self.known, self.ret, self.receives) = (scopes, loops, known, old_ret, receives);
        let (ret, params) = r?;
        let c = if ret == Ty::Never { "void".into() } else { self.cty(&ret) };
        let (proto, code) = function(&c, &format!("c{id}"), &params, &body);
        let each = |f: &dyn Fn(&str, &str) -> String| -> String { kept.iter().map(|(n, t, _)| f(&mangle(t), n)).collect() };
        let fields: String = kept.iter().map(|(n, t, _)| format!("{} v_{n}; ", cty(t))).collect();
        let _ = write!(self.protos, "struct c{id}$env {{ int64_t rc; const struct clo_type *vt; {fields}}};\nstatic const struct clo_type c{id}$vt;\n{proto};\n");
        let _ = write!(self.code, "
{code}
static void c{id}$free(Proc *p, void *a) {{ struct c{id}$env *x = a; {}rt_free(p, x, sizeof *x); }}
static void c{id}$enc(Proc *p, void *a) {{ struct c{id}$env *x = a; {}}}
static void *c{id}$dec(Proc *p) {{ struct c{id}$env *x = rt_alloc(p, sizeof *x); x->rc = 1; x->vt = &c{id}$vt; {}return x; }}
static const struct clo_type c{id}$vt = {{ c{id}, c{id}$free, c{id}$enc, c{id}$dec }};
",
            each(&|t, n| format!("rel_{t}(p, x->v_{n}); ")),
            each(&|t, n| format!("enc_{t}(p, x->v_{n}); ")),
            each(&|t, n| format!("x->v_{n} = dec_{t}(p); ")),
        );
        let ty = Ty::Fn(types, Box::new(ret));
        let v = self.val(ty, format!("rt_alloc(p, sizeof(struct c{id}$env))"));
        self.put(format!("{0}->rc = 1; {0}->vt = &c{id}$vt;", v.c));
        for (n, _, c) in &kept {
            self.put(format!("((struct c{id}$env *){})->v_{n} = {c};", v.c));
        }
        self.made.insert(v.c.clone(), id);
        Ok(v)
    }
    #[allow(clippy::type_complexity)]
    fn lambda_body(&mut self, l: &Lambda, id: usize, types: &[Ty], kept: &[(String, Ty, String)], direct: &HashMap<String, usize>, ret: Option<Ty>) -> Res<(Ty, Vec<(String, String)>)> {
        let mut params = vec![("clo *".to_string(), "self".to_string())];
        for (n, t, _) in kept {
            let c = self.declare_var(n, t.clone(), &format!("((struct c{id}$env *)self)->v_{n}"));
            if let Some(id) = direct.get(n) {
                self.direct.insert(c.clone(), *id);
            }
            if heap(t) {
                self.put(format!("ret_{}({c});", mangle(t)));
            }
        }
        for (t, (_, n)) in types.iter().zip(&l.params) {
            let c = format!("v_{n}");
            params.push((self.cty(t), c.clone()));
            if heap(t) {
                self.put(format!("ret_{}({c});", mangle(t)));
            }
            self.scopes[0].push(Local { name: n.clone(), c, ty: t.clone(), lent: false });
        }
        match &l.body {
            Body::Block(b) => {
                let ret = ret.unwrap();
                if !self.block(b)? {
                    if ret != Ty::Void {
                        return err(b.last().map_or(0, |s| s.pos), format!("this function can reach its end without returning {}", show(&ret)));
                    }
                    self.leave(0);
                }
                Ok((ret, params))
            }
            Body::Expr(e) => {
                let v = self.expr(e, ret.as_ref())?;
                let ret = match ret {
                    Some(t) => t,
                    None if v.ty == Ty::Null => return err(e.pos, "write what this function returns, as in `fn(): ?int => null`"),
                    None => v.ty.clone(),
                };
                if ret == Ty::Void || ret == Ty::Never {
                    // What the expression gives is not needed.
                    self.drop(&v);
                    self.leave(0);
                } else {
                    let v = self.fit(v, &ret, e.pos)?;
                    let c = self.own(v);
                    let c = self.tmp(&ret, c);
                    self.leave(0);
                    self.put(format!("return {c};"));
                }
                Ok((ret, params))
            }
        }
    }
    /// `try e`: gives the value, or returns the error from the function.
    fn try_(&mut self, e: &Expr, pos: usize) -> Res<Val> {
        let v = self.expr(e, None)?;
        let ret = self.ret.clone();
        match (v.ty.clone(), &ret) {
            (Ty::Opt(t), Ty::Opt(_)) => {
                let v = if v.own { v } else { Val { c: self.tmp(&v.ty, &v.c), ..v } };
                self.put(format!("if (!{}) {{", present(&t, &v.c)));
                self.leave(0);
                let none = self.fit(Val { c: "0".into(), ty: Ty::Null, own: false }, &ret, pos)?;
                self.put(format!("return {};\n}}", none.c));
                Ok(Val { c: if heap(&t) { v.c } else { format!("{}.v", v.c) }, ty: *t, own: v.own })
            }
            (Ty::Named(n, a), Ty::Named(m, b)) if n == "Result" && m == "Result" => {
                if a[1] != b[1] {
                    return err(pos, format!("the error is {}, but this function returns {}", show(&a[1]), show(&ret)));
                }
                self.put(format!("if ({}->tag == 1) {{", v.c));
                let error = self.own(Val { c: format!("{}->u.c_Err.a0", v.c), ty: a[1].clone(), own: false });
                let error = self.tmp(&a[1], error);
                self.drop(&v);
                self.leave(0);
                let r = self.val(ret.clone(), format!("rt_alloc(p, sizeof({}))", mangle(&ret)));
                self.put(format!("{0}->rc = 1;\n{0}->tag = 1;\n{0}->u.c_Err.a0 = {error};\nreturn {0};\n}}", r.c));
                let c = format!("{}->u.c_Ok.a0", v.c);
                Ok(self.part(v, c, a[0].clone()))
            }
            (t @ (Ty::Opt(_) | Ty::Named(..)), _) if matches!(&t, Ty::Opt(_)) || matches!(&t, Ty::Named(n, _) if n == "Result") => {
                err(pos, format!("`try` on {} needs a function that returns one too, but this one returns {}", show(&t), show(&ret)))
            }
            (t, _) => err(pos, format!("`try` needs a `Result<T, E>` or a `?T`, found {}", show(&t))),
        }
    }
    /// Writes values into the message that is being made.
    fn encode(&mut self, vals: Vec<Val>) {
        for v in &vals {
            self.put(format!("enc_{}(p, {});", mangle(&v.ty), v.c));
        }
        vals.iter().for_each(|v| self.drop(v));
    }
    /// A field or an item of `whole`, which may be about to go away.
    fn part(&mut self, whole: Val, c: String, ty: Ty) -> Val {
        if !whole.own {
            return Val { c, ty, own: false };
        }
        let c = self.own(Val { c, ty: ty.clone(), own: false });
        let v = self.val(ty, c);
        self.drop(&whole);
        v
    }
    fn arity(&self, name: &str, params: &[(Ty, String)], optional: usize, args: &[Expr], pos: usize) -> Res<()> {
        if args.len() <= params.len() && args.len() + optional >= params.len() {
            return Ok(());
        }
        err(pos, format!("`{name}` takes {} ({}), not {}", params.len(), names_of(params), args.len()))
    }
    /// The arguments as they are written, so that they are worked out in that order, with the defaults of those that are
    /// not there after them. Also says which parameter each of them is for.
    fn in_order(&self, name: &str, params: &[(Ty, String)], defaults: &[Expr], args: &[Expr], pos: usize) -> Res<(Vec<Expr>, Vec<usize>)> {
        let named = args.iter().any(|a| matches!(a.kind, Ex::Named(..)));
        if !named {
            self.arity(name, params, defaults.len(), args, pos)?;
        }
        let (mut out, mut order) = (Vec::new(), Vec::new());
        for (i, a) in args.iter().enumerate() {
            let (at, value) = match &a.kind {
                Ex::Named(n, v) => match params.iter().position(|p| p.1 == *n) {
                    Some(at) => (at, &**v),
                    None => return err(a.pos, format!("`{name}` has no parameter `{n}`: it takes {}", if params.is_empty() { "nothing".into() } else { names_of(params) })),
                },
                _ if order.len() < i || matches!(args[..i].last(), Some(Expr { kind: Ex::Named(..), .. })) => {
                    return err(a.pos, "arguments without a name come before those with one");
                }
                _ if i >= params.len() => return self.arity(name, params, defaults.len(), args, pos).map(|_| unreachable!()),
                _ => (i, a),
            };
            if order.contains(&at) {
                return err(a.pos, format!("`{}` is given twice", params[at].1));
            }
            order.push(at);
            out.push(value.clone());
        }
        let first = params.len() - defaults.len();
        for (i, p) in params.iter().enumerate() {
            if !order.contains(&i) {
                if i < first {
                    return err(pos, format!("`{}` of `{name}` is missing", p.1));
                }
                order.push(i);
                out.push(defaults[i - first].clone());
            }
        }
        Ok((out, order))
    }
    /// Calls `c`, which borrows its arguments.
    fn call(&mut self, c: String, vals: Vec<Val>, ret: &Ty) -> Res<Val> {
        let list: Vec<_> = vals.iter().map(|v| v.c.as_str()).collect();
        let code = format!("{c}({})", list.join(", "));
        let r = if matches!(ret, Ty::Void | Ty::Never) {
            self.put(format!("{code};"));
            if *ret == Ty::Never {
                self.put("__builtin_unreachable();");
            }
            Val { c: String::new(), ty: ret.clone(), own: false }
        } else {
            self.val(ret.clone(), code)
        };
        if *ret != Ty::Never {
            vals.iter().for_each(|v| self.drop(v));
        }
        Ok(r)
    }

    fn dest(&mut self, ty: &Ty) -> Val {
        let (c, t) = (format!("t{}", self.id()), if *ty == Ty::Never { "int".into() } else { self.cty(ty) });
        self.put(format!("{t} {c};"));
        Val { c, ty: ty.clone(), own: true }
    }
    fn store(&mut self, to: &Val, v: Val, pos: usize) -> Res<()> {
        if v.ty == Ty::Never {
            return Ok(());
        }
        let v = self.fit(v, &to.ty, pos)?;
        let c = self.own(v);
        self.put(format!("{} = {c};", to.c));
        Ok(())
    }

    /// The value as a string, for `echo` and inside strings.
    fn text(&mut self, v: Val, pos: usize) -> Res<Val> {
        self.text_in(v, pos, false)
    }
    /// `part` if it only becomes a part of another string, or is shown.
    fn text_in(&mut self, v: Val, pos: usize, part: bool) -> Res<Val> {
        match &v.ty {
            Ty::Str => Ok(v),
            Ty::Num(bits, _) if *bits < 64 => {
                let v = self.loose(v, pos)?;
                self.text_in(v, pos, part)
            }
            Ty::Int if part => {
                // Only used right here, so it needs no memory of the process.
                let t = format!("t{}", self.id());
                self.put(format!("struct digits {t};\nstr_digits(&{t}, {});", v.c));
                Ok(Val { c: format!("((Str *)&{t})"), ty: Ty::Str, own: false })
            }
            Ty::Bool => Ok(Val { c: format!("({} ? (Str *)&str_true : (Str *)&str_false)", v.c), ty: Ty::Str, own: false }),
            Ty::Int | Ty::Num(..) | Ty::Float | Ty::F32 | Ty::Pid(_) => Ok(self.val(Ty::Str, format!("str_{}(p, {})", mangle(&v.ty), v.c))),
            Ty::Opt(_) => err(pos, format!("this can be null ({}): give a default with `??`", show(&v.ty))),
            t => err(pos, format!("{} cannot be turned into a string", show(t))),
        }
    }
    fn concat(&mut self, parts: Vec<Val>) -> Val {
        let list: Vec<_> = parts.iter().map(|v| v.c.as_str()).collect();
        let r = self.val(Ty::Str, format!("rt_concat(p, {}, (Str *[]){{ {} }})", list.len(), list.join(", ")));
        parts.iter().for_each(|v| self.drop(v));
        r
    }

    fn arith(&mut self, op: &str, a: Val, b: Val, line: usize, pos: usize) -> Res<Val> {
        if !number(&a.ty) || !number(&b.ty) {
            let hint = if op == "+" && (a.ty == Ty::Str || b.ty == Ty::Str) { " (strings are joined with `.`)" } else { "" };
            return err(pos, format!("`{op}` needs numbers, found {} and {}{hint}", show(&a.ty), show(&b.ty)));
        }
        let ints = whole(&a.ty) && whole(&b.ty);
        if let Some(plain) = op.strip_suffix('%').filter(|o| !o.is_empty()) {
            if !ints {
                return err(pos, format!("`{op}` needs whole numbers, found {} and {}", show(&a.ty), show(&b.ty)));
            }
            let (a, b) = match (&a.ty, &b.ty) {
                (&U64, Ty::Int) => (a, self.fit(b, &U64, pos)?),
                (Ty::Int, &U64) => (self.fit(a, &U64, pos)?, b),
                _ => (a, b),
            };
            let Some(ty) = larger(&a, &b) else {
                return err(pos, format!("`{op}` cannot tell where to wrap: these are {} and {}. Make them the same type first, for example with `wrap_u32()`", show(&a.ty), show(&b.ty)));
            };
            return Ok(self.val(ty.clone(), format!("({})((uint64_t){} {plain} (uint64_t){})", cty(&ty), a.c, b.c)));
        }
        if matches!(op, "&" | "|" | "^" | "<<" | ">>") {
            if !ints {
                return err(pos, format!("`{op}` needs ints"));
            }
            if op == "<<" || op == ">>" {
                let b = self.fit(b, &Ty::Int, pos)?;
                // What goes out on the left is still there in a small number, but not in one of 64 bits.
                let ty = if op == ">>" { a.ty.clone() } else { wide(&a.ty) };
                let f = match (op, &ty) { ("<<", &U64) => "ushl", ("<<", _) => "shl", (_, &U64) => "ushr", _ => "shr" };
                return Ok(self.val(ty, format!("rt_{f}(p, {line}, {}, {})", a.c, b.c)));
            }
            // These give nothing that is larger than both, so a small type can stay as it is.
            let ty = match larger(&a, &b) {
                Some(t) => t,
                None if a.ty == U64 || b.ty == U64 => U64,
                None => Ty::Int,
            };
            let (a, b) = (self.fit(a, &ty, pos)?, self.fit(b, &ty, pos)?);
            return Ok(self.val(ty, format!("{} {op} {}", a.c, b.c)));
        }
        if ints && op != "/" {
            let (ty, u) = if a.ty == U64 || b.ty == U64 { (U64, "u") } else { (Ty::Int, "") };
            let (a, b) = (self.fit(a, &ty, pos)?, self.fit(b, &ty, pos)?);
            let f = match op { "+" => "add", "-" => "sub", "*" => "mul", _ => "mod" };
            let code = format!("rt_{u}{f}(p, {line}, {}, {})", a.c, b.c);
            // It is below 2^62 there.
            let near = u.is_empty() && matches!(op, "+" | "-") && self.fast.as_ref().is_some_and(|f| f.var == a.c) && literal_of(&b).is_some_and(|n| n.unsigned_abs() < 1 << 30);
            return Ok(self.val(ty, if near { alt(code, format!("{} {op} {}", a.c, b.c)) } else { code }));
        }
        let (a, b) = (format!("(double){}", a.c), format!("(double){}", b.c));
        match op {
            "%" => err(pos, "`%` needs ints"),
            "/" => Ok(self.val(Ty::Float, format!("rt_fdiv(p, {line}, {a}, {b})"))),
            _ => Ok(self.val(Ty::Float, format!("{a} {op} {b}"))),
        }
    }
    /// Compares two numbers of different types by their value.
    fn compared(&self, x: &Val, op: &str, y: &Val) -> String {
        let t = match (&x.ty, &y.ty) {
            (a, b) if a == b => return format!("{} {op} {}", x.c, y.c),
            (a, b) if !whole(a) || !whole(b) => "double",
            (a, b) if *a == U64 || *b == U64 => "__int128",
            _ => "int64_t",
        };
        format!("({t}){} {op} ({t}){}", x.c, y.c)
    }
    /// Whether this is a text of one byte, which can be compared as a number.
    fn is_char(&self, e: &Expr) -> bool {
        match &e.kind {
            Ex::Str(p) => matches!(&p[..], [Piece::Lit(s)] if s.len() == 1),
            Ex::Var(n) => self.local(n).is_some_and(|l| self.chars.contains_key(&l.0)),
            Ex::Index(s, _) => matches!(&s.kind, Ex::Var(n) if self.local(n).is_some_and(|l| l.1 == Ty::Str)),
            _ => false,
        }
    }
    fn char(&mut self, e: &Expr) -> Res<String> {
        if let Ex::Str(p) = &e.kind {
            let [Piece::Lit(s)] = &p[..] else { unreachable!() };
            return Ok(s.bytes().next().unwrap().to_string());
        }
        let v = self.expr(e, None)?;
        Ok(self.chars[&v.c].clone())
    }
    fn binary(&mut self, op: &'static str, a: &Expr, b: &Expr, pos: usize, want: Option<&Ty>) -> Res<Val> {
        let line = self.line(pos);
        if matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=") && self.is_char(a) && self.is_char(b) {
            let (a, b) = (self.char(a)?, self.char(b)?);
            return Ok(Val { c: format!("({a} {op} {b})"), ty: Ty::Bool, own: false });
        }
        match op {
            "&&" | "||" => {
                let v = self.expr_as(a, &Ty::Bool)?;
                let r = self.tmp(&Ty::Bool, v.c);
                let known = self.known.clone();
                self.learn(a, op == "&&");
                self.put(format!("if ({}{r}) {{", if op == "&&" { "" } else { "!" }));
                let v = self.apart(|g| g.expr_as(b, &Ty::Bool))?;
                self.put(format!("{r} = {};\n}}", v.c));
                self.known = known;
                Ok(Val { c: r, ty: Ty::Bool, own: false })
            }
            "." => {
                // `a . b . c` is joined in one go.
                let mut all = vec![b];
                let mut left = a;
                while let Ex::Bin(".", x, y) = &left.kind {
                    all.push(y);
                    left = x;
                }
                all.push(left);
                let mut parts = Vec::new();
                for e in all.into_iter().rev() {
                    let v = self.expr(e, None)?;
                    parts.push(self.text_in(v, e.pos, true)?);
                }
                Ok(self.concat(parts))
            }
            "??" => self.default(a, b, pos, want),
            "==" | "!=" => {
                let not = if op == "!=" { "!" } else { "" };
                let null = |e: &Expr| matches!(e.kind, Ex::Null);
                if null(a) || null(b) {
                    let e = if null(a) { b } else { a };
                    // Look at the variable itself, even where it is known not to be null.
                    let v = match &e.kind {
                        Ex::Var(n) if self.local(n).is_some() => {
                            let (c, ty) = self.local(n).unwrap();
                            Val { c, ty, own: false }
                        }
                        _ => self.expr(e, None)?,
                    };
                    let Ty::Opt(t) = &v.ty else { return err(pos, format!("{} is never null", show(&v.ty))) };
                    let r = self.tmp(&Ty::Bool, if heap(t) { format!("{not}({} == NULL)", v.c) } else { format!("{not}!{}.has", v.c) });
                    self.drop(&v);
                    return Ok(Val { c: r, ty: Ty::Bool, own: false });
                }
                let x = self.expr(a, None)?;
                let hint = matches!(b.kind, Ex::List(_) | Ex::Map(_)).then(|| x.ty.clone());
                let y = self.expr(b, hint.as_ref())?;
                let r = self.equal(&x, &y, pos)?;
                let r = self.tmp(&Ty::Bool, format!("{not}({r})"));
                self.drop(&x);
                self.drop(&y);
                Ok(Val { c: r, ty: Ty::Bool, own: false })
            }
            "<" | ">" | "<=" | ">=" => {
                let (x, y) = (self.expr(a, None)?, self.expr(b, None)?);
                let c = match (&x.ty, &y.ty) {
                    (a, b) if number(a) && number(b) => self.compared(&x, op, &y),
                    (Ty::Str, Ty::Str) => format!("rt_str_cmp({}, {}) {op} 0", x.c, y.c),
                    (s, t) => return err(pos, format!("`{op}` cannot compare {} with {}", show(s), show(t))),
                };
                let r = self.tmp(&Ty::Bool, c);
                self.drop(&x);
                self.drop(&y);
                Ok(Val { c: r, ty: Ty::Bool, own: false })
            }
            "+%" | "-%" | "*%" => {
                // Wraps where the result is put, whose lowest bits are the same as those of a larger one.
                let want = match want {
                    Some(Ty::Opt(t)) => Some(&**t),
                    w => w,
                }.filter(|t| whole(t));
                let (x, y) = (self.expr(a, want)?, self.expr(b, want)?);
                match want {
                    Some(t) if whole(&x.ty) && whole(&y.ty) => {
                        Ok(self.val(t.clone(), format!("({})((uint64_t){} {} (uint64_t){})", cty(t), x.c, &op[..1], y.c)))
                    }
                    _ => self.arith(op, x, y, line, pos),
                }
            }
            _ => {
                let (x, y) = (self.expr(a, None)?, self.expr(b, None)?);
                self.arith(op, x, y, line, pos)
            }
        }
    }
    fn equal(&mut self, x: &Val, y: &Val, pos: usize) -> Res<String> {
        fn has_fn(g: &Gen, t: &Ty, seen: &mut Vec<Ty>) -> bool {
            if seen.contains(t) {
                return false;
            }
            seen.push(t.clone());
            match t {
                Ty::Fn(..) => true,
                Ty::Arr(t) | Ty::Opt(t) | Ty::Map(_, t) => has_fn(g, t, seen),
                Ty::Named(..) => match g.struct_of(t) {
                    Some(s) => s.fields.iter().any(|f| has_fn(g, &f.0, seen)),
                    None if g.interface_of(t).is_some() => true, // could be anything
                    None => g.enum_of(t).unwrap().cases.iter().flat_map(|c| &c.1).any(|f| has_fn(g, &f.0, seen)),
                },
                _ => false,
            }
        }
        match (&x.ty, &y.ty) {
            (Ty::Opt(t), Ty::Null) => Ok(format!("!{}", present(t, &x.c))),
            (a, b) if number(a) && number(b) => Ok(self.compared(x, "==", y)),
            (Ty::Opt(a), b) if number(a) && number(b) => {
                let there = Val { c: format!("{}.v", x.c), ty: (**a).clone(), own: false };
                Ok(format!("{}.has && {}", x.c, self.compared(&there, "==", y)))
            }
            (a, Ty::Opt(b)) if number(a) && number(b) => self.equal(y, x, pos),
            (Ty::Pid(_), Ty::Pid(_)) => Ok(format!("{} == {}", x.c, y.c)),
            (a, b) if a == b => {
                if has_fn(self, a, &mut Vec::new()) {
                    return err(pos, format!("{} holds functions or interfaces, which cannot be compared", show(a)));
                }
                Ok(format!("eq_{}(p, {}, {})", mangle(a), x.c, y.c))
            }
            (Ty::Opt(a), b) if **a == *b => {
                let y = self.fit(y.clone(), &x.ty, pos)?;
                self.equal(x, &y, pos)
            }
            (a, Ty::Opt(b)) if *a == **b => self.equal(y, x, pos),
            (a, b) => err(pos, format!("{} and {} are never equal", show(a), show(b))),
        }
    }
    /// `a ?? b`. A key that is missing counts as null.
    fn default(&mut self, a: &Expr, b: &Expr, pos: usize, want: Option<&Ty>) -> Res<Val> {
        let has = format!("t{}", self.id());
        self.put(format!("bool {has} = false;"));
        // The parts are written apart, since the type of the result depends on both.
        let (hold, look) = self.lookup(a, pos)?;
        let (inner, get, c) = match look {
            Look::Item { ty, cond, c } => match ty {
                Ty::Opt(t) => {
                    let get = format!("{has} = {cond};\nif ({has}) {has} = {};", present(&t, &c));
                    (*t, get, c)
                }
                t => (t, format!("{has} = {cond};"), c),
            },
            Look::Value(v) => match &v.ty {
                Ty::Opt(t) => ((**t).clone(), format!("{has} = {};", present(t, &v.c)), v.c.clone()),
                t => return err(pos, format!("{} is never null, so `??` does nothing", show(t))),
            },
        };
        let from_opt = get.contains(".has");
        self.put(get);
        let c = if from_opt { format!("{c}.v") } else { c };
        let (bv, code) = self.aside(|g| g.expr(b, Some(want.unwrap_or(&inner))))?;
        let ty = join(&inner, &bv.ty, None);
        let r = self.dest(&ty);
        self.put(format!("if ({has}) {{"));
        self.store(&r, Val { c, ty: inner, own: false }, pos)?;
        self.put(format!("}} else {{\n{code}"));
        self.store(&r, bv, b.pos)?;
        self.put("}");
        hold.iter().for_each(|v| self.drop(v));
        Ok(r)
    }
    /// Looks for an item without crashing when it is not there. The values given first have to be dropped after.
    fn lookup(&mut self, e: &Expr, pos: usize) -> Res<(Vec<Val>, Look)> {
        let Ex::Index(obj, i) = &e.kind else {
            let v = match &e.kind {
                Ex::Var(n) if self.local(n).is_some() => {
                    let (c, ty) = self.local(n).unwrap();
                    Val { c, ty, own: false }
                }
                _ => self.expr(e, None)?,
            };
            return Ok((vec![v.clone()], Look::Value(v)));
        };
        self.spread(obj);
        let o = self.expr(obj, None)?;
        match o.ty.clone() {
            Ty::Arr(t) => {
                let i = self.expr_as(i, &Ty::Int)?;
                let i = self.tmp(&Ty::Int, i.c);
                let look = Look::Item { ty: *t, cond: format!("(uint64_t){i} < (uint64_t){}->len", o.c), c: format!("{}->d[{i}]", o.c) };
                Ok((vec![o], look))
            }
            Ty::Map(k, v) => {
                let key = self.expr_as(i, &k)?;
                let slot = self.tmp(&Ty::Int, format!("{}_find({}, {})", mangle(&o.ty), o.c, key.c));
                let look = Look::Item { ty: *v, cond: format!("{slot} >= 0"), c: format!("{}->e[{slot}].v", o.c) };
                Ok((vec![o, key], look))
            }
            Ty::Str => {
                let i = self.expr_as(i, &Ty::Int)?;
                let i = self.tmp(&Ty::Int, format!("rt_char_at({}, {})", o.c, i.c));
                let look = Look::Item { ty: Ty::Str, cond: format!("(uint64_t){i} < (uint64_t){}->len", o.c), c: format!("rt_char({}->d[{i}])", o.c) };
                Ok((vec![o], look))
            }
            t => err(pos, format!("expected an array, found {}", show(&t))),
        }
    }

    // ---- match and receive ----

    /// Runs the arms with a place for their value. The type comes from the first arm that has one.
    fn arms_value(&mut self, want: Option<&Ty>, pos: usize, f: impl FnOnce(&mut Self, &mut Option<Val>) -> Res<bool>) -> Res<Val> {
        let c = format!("t{}", self.id());
        let mut r = Some(Val { c: c.clone(), ty: want.cloned().unwrap_or(Ty::Void), own: true });
        let (ends, code) = self.aside(|g| f(g, &mut r))?;
        let ty = r.unwrap().ty;
        if ends {
            self.put(code);
            return Ok(Val { c: String::new(), ty: Ty::Never, own: false });
        }
        if matches!(ty, Ty::Void | Ty::Null) {
            return err(pos, "this gives no value");
        }
        let t = self.cty(&ty);
        self.put(format!("{t} {c};\n{code}"));
        Ok(Val { c, ty, own: true })
    }
    fn body(&mut self, b: &Body, dest: &mut Option<Val>, pos: usize) -> Res<bool> {
        match (b, dest) {
            (Body::Block(b), None) => self.block(b),
            (Body::Expr(e), None) => self.stmt(&Stmt { kind: St::Expr(e.clone()), pos }),
            (Body::Block(_), Some(_)) => err(pos, "an arm that gives a value is an expression, not a block"),
            (Body::Expr(e), Some(d)) => {
                let want = (d.ty != Ty::Void).then(|| d.ty.clone());
                let v = self.expr(e, want.as_ref())?;
                if v.ty == Ty::Never {
                    return Ok(true);
                }
                if d.ty == Ty::Void {
                    d.ty = wide(&v.ty);
                }
                let d = d.clone();
                self.store(&d, v, e.pos)?;
                Ok(false)
            }
        }
    }
    fn match_stmt(&mut self, subject: &Expr, arms: &[Arm], pos: usize) -> Res<bool> {
        self.match_arms(subject, arms, pos, &mut None)
    }
    fn receive_stmt(&mut self, arms: &[Arm], after: Option<&(Expr, Body)>, pos: usize) -> Res<bool> {
        self.receive_arms(arms, after, pos, &mut None)
    }
    fn match_arms(&mut self, subject: &Expr, arms: &[Arm], pos: usize, dest: &mut Option<Val>) -> Res<bool> {
        let v = self.expr(subject, None)?;
        if matches!(v.ty, Ty::Void | Ty::Never | Ty::Null) {
            return err(subject.pos, "this gives no value to match");
        }
        let ty = v.ty.clone();
        // Owned, because an arm may assign to the variable that it came from.
        let c = self.own(v);
        let v = self.val(ty, c);
        let end = self.id();
        let ends = self.arms(&v, arms, pos, dest, end)?;
        self.put(format!("end{end}:;"));
        Ok(ends)
    }
    fn receive_arms(&mut self, arms: &[Arm], after: Option<&(Expr, Body)>, pos: usize, dest: &mut Option<Val>) -> Res<bool> {
        let line = self.line(pos);
        let Some(ty) = self.receives.clone() else {
            return err(pos, "say what this function receives: `function name() receives Type { ... }`");
        };
        let ms = match after {
            Some((ms, _)) => self.expr_as(ms, &Ty::Int)?.c,
            None => "0".into(),
        };
        let end = self.id();
        let known = self.known.clone();
        let mut ends = true;
        self.put(format!("if (!rt_receive(p, {line}, {}, {ms})) {{", after.is_some()));
        if let Some((_, body)) = after {
            ends = self.scope(|g| g.body(body, dest, pos))?;
            self.known = known.clone();
        }
        self.put(format!("goto end{end};\n}}"));
        if !arms.is_empty() || after.is_none() {
            let c = self.tmp(&ty, format!("dec_{}(p)", mangle(&ty)));
            self.put("rt_done_in(p);");
            let v = Val { c, own: heap(&ty), ty };
            ends &= self.arms(&v, arms, pos, dest, end)?;
        } else {
            return err(pos, "`receive` needs an arm for a message");
        }
        self.put(format!("end{end}:;"));
        self.known = known;
        arms.iter().map(|a| &a.body).chain(after.map(|a| &a.1)).for_each(|b| self.body_handed_out(b));
        Ok(ends)
    }
    /// `v` is owned here. Each arm drops it before its body runs.
    fn arms(&mut self, v: &Val, arms: &[Arm], pos: usize, dest: &mut Option<Val>, end: usize) -> Res<bool> {
        let known = self.known.clone();
        let cases = match &v.ty {
            t @ Ty::Named(..) => self.enum_of(t),
            _ => None,
        };
        let mut left: Vec<&str> = cases.iter().flat_map(|e| e.cases.iter().map(|c| c.0.as_str())).collect();
        let mut bools = HashSet::new();
        let mut all = false;
        let mut ends = true;
        for arm in arms {
            if all {
                return err(arm.pos, "the arms before this one already cover everything");
            }
            let hit = self.tmp(&Ty::Bool, "false");
            let mut binds: Vec<(String, Ty, String)> = Vec::new();
            for pat in &arm.pats {
                match pat {
                    Pat::Default => {
                        all = true;
                        self.put(format!("{hit} = true;"));
                    }
                    Pat::Bind(t, n) => {
                        if t.as_ref().is_some_and(|t| *t != v.ty) {
                            return err(arm.pos, format!("the messages here are of type {}", show(&v.ty)));
                        }
                        all = true;
                        self.put(format!("{hit} = true;"));
                        binds.push((n.clone(), v.ty.clone(), v.c.clone()));
                    }
                    Pat::Case(en, case, names, constant) => {
                        if let (true, true, Some(c)) = (cases.is_none(), names.is_empty(), constant) {
                            let c = Expr { kind: Ex::Const(c.clone()), pos: arm.pos };
                            self.put(format!("if (!{hit}) {{"));
                            let x = self.apart(|g| g.expr(&c, None))?;
                            let c = self.equal(v, &x, arm.pos)?;
                            self.put(format!("{hit} = {c};"));
                            self.drop(&x);
                            self.put("}");
                            continue;
                        }
                        let Some(e) = &cases else { return err(arm.pos, format!("{} is not an enum", show(&v.ty))) };
                        let tag = e.cases.iter().position(|c| c.0 == *case);
                        let (Some(tag), true) = (tag, en.as_ref().is_none_or(|n| *n == e.name)) else {
                            return err(arm.pos, format!("`{}` has no such case", e.name));
                        };
                        let Some(at) = left.iter().position(|c| c == case) else {
                            return err(arm.pos, format!("`{case}` is already handled above"));
                        };
                        left.remove(at);
                        let fields = &e.cases[tag].1;
                        if !names.is_empty() && arm.pats.len() > 1 {
                            return err(arm.pos, "an arm for more than one case cannot take values out");
                        }
                        if names.len() != fields.len() && !(names.is_empty() && arm.pats.len() > 1) {
                            return err(arm.pos, format!("`{case}` holds {}: ({}). Use `_` for what you do not need", fields.len(), names_of(fields)));
                        }
                        for (i, n) in names.iter().enumerate() {
                            if let Some(n) = n {
                                binds.push((n.clone(), fields[i].0.clone(), format!("{}->u.c_{case}.a{i}", v.c)));
                            }
                        }
                        self.put(format!("if ({}->tag == {tag}) {hit} = true;", v.c));
                    }
                    Pat::Value(e) => {
                        if cases.is_some() {
                            return err(e.pos, "match an enum with its cases");
                        }
                        if let Ex::Bool(b) = e.kind {
                            bools.insert(b);
                        }
                        self.put(format!("if (!{hit}) {{"));
                        let x = self.apart(|g| g.expr(e, None))?;
                        let c = self.equal(v, &x, e.pos)?;
                        self.put(format!("{hit} = {c};"));
                        self.drop(&x);
                        self.put("}");
                    }
                }
            }
            self.put(format!("if ({hit})"));
            ends &= self.scope(|g| {
                for (n, t, c) in binds {
                    if g.scopes.last().unwrap().iter().any(|l| l.name == n) || n == "this" {
                        return err(arm.pos, format!("`${n}` cannot be used here"));
                    }
                    let v = g.loose(Val { c, ty: t, own: false }, arm.pos)?;
                    let t = v.ty.clone();
                    let c = g.own(v);
                    g.declare_var(&n, t, &c);
                }
                g.drop(v);
                let ends = g.body(&arm.body, dest, arm.pos)?;
                if !ends {
                    g.leave(g.scopes.len() - 1);
                    g.put(format!("goto end{end};"));
                    // Already released, so `scope` has nothing left to do.
                    g.scopes.last_mut().unwrap().clear();
                }
                Ok(ends)
            })?;
            self.known = known.clone();
        }
        if cases.is_some() && left.is_empty() || v.ty == Ty::Bool && bools.len() == 2 {
            all = true;
        }
        if !all {
            return err(pos, if left.is_empty() { "this needs a `default` arm".into() } else { format!("not handled: {}", left.join(", ")) });
        }
        self.put("__builtin_unreachable();");
        arms.iter().for_each(|a| self.body_handed_out(&a.body));
        Ok(ends)
    }

    // ---- Built-in functions ----

    fn builtin(&mut self, name: &str, args: &[Expr], pos: usize, want: Option<&Ty>) -> Res<Val> {
        let line = self.line(pos);
        let need = |n: usize| {
            if args.len() == n { Ok(()) } else { err(pos, format!("`{name}()` takes {n}, not {}", args.len())) }
        };
        let none = Val { c: String::new(), ty: Ty::Void, own: false };
        // The simple ones: the types they take, what they return, and the C for it.
        let list = || Ty::Arr(Box::new(Ty::Str));
        use Ty::{Bool, Float, Int, Opt, Str, Void};
        let simple: Option<(Vec<Ty>, Ty, &str)> = match name {
            "strlen" => Some((vec![Str], Int, "@0->len")),
            "sqrt" => Some((vec![Float], Float, "sqrt(@0)")),
            "floor" => Some((vec![Float], Float, "floor(@0)")),
            "intval" => Some((vec![Float], Int, "rt_intval(p, @L, @0)")),
            "floatval" => Some((vec![Int], Float, "(double)@0")),
            "substr" => Some((vec![Str, Int, Int], Str, "rt_substr(p, @0, @1, @2)")),
            "str_contains" => Some((vec![Str, Str], Bool, "(rt_find(p, @0->d, @0->len, @1) != NULL)")),
            "str_repeat" => Some((vec![Str, Int], Str, "rt_repeat(p, @L, @0, @1)")),
            "strtoupper" => Some((vec![Str], Str, "rt_case(p, @0, 'a', 'z')")),
            "strtolower" => Some((vec![Str], Str, "rt_case(p, @0, 'A', 'Z')")),
            "explode" => Some((vec![Str, Str], list(), "rt_explode(p, @L, @0, @1)")),
            "implode" => Some((vec![Str, list()], Str, "rt_implode(p, @0, @1)")),
            "ord" => Some((vec![Str, Int], Int, "rt_ord(p, @L, @0, @1)")),
            "chr" => Some((vec![Int], Str, "rt_chr(p, @L, @0)")),
            "pow" => Some((vec![Float, Float], Float, "pow(@0, @1)")),
            "exp" => Some((vec![Float], Float, "exp(@0)")),
            "log" => Some((vec![Float], Float, "log(@0)")),
            "sin" => Some((vec![Float], Float, "sin(@0)")),
            "cos" => Some((vec![Float], Float, "cos(@0)")),
            "tan" => Some((vec![Float], Float, "tan(@0)")),
            "atan2" => Some((vec![Float, Float], Float, "atan2(@0, @1)")),
            "random_int" => Some((vec![Int, Int], Int, "rt_random(p, @L, @0, @1)")),
            "unix_time" => Some((vec![], Int, "rt_unix_time(p)")),
            "__find" => Some((vec![Str, Str, Int], Int, "rt_find_at(p, @0, @1, @2)")),
            "__pid" => Some((vec![], Int, "(int64_t)rt_self(p)")),
            "__fs" => Some((vec![Int, Str, Str, Str], Opt(Box::new(Str)), "rt_fs(p, @0, @1, @2, @3)")),
            "__error" => Some((vec![], Str, "rt_error(p)")),
            "__arg" => Some((vec![Int], Opt(Box::new(Str)), "rt_arg(p, @0)")),
            "__env" => Some((vec![Str], Opt(Box::new(Str)), "rt_env(p, @0)")),
            "__cores" => Some((vec![], Int, "(int64_t)nworkers")),
            "__stderr" => Some((vec![Str], Void, "rt_stderr(p, @0)")),
            "__open" => Some((vec![Str, Str, Bool], Int, "rt_open(p, @0, @1, @2)")),
            "__read_at" => Some((vec![Int, Int, Int], Opt(Box::new(Str)), "rt_read_at(p, @L, @0, @1, @2)")),
            "__write_at" => Some((vec![Int, Int, Str], Bool, "rt_write_at(p, @L, @0, @1, @2)")),
            "__file" => Some((vec![Int, Int, Int], Int, "rt_file(p, @L, @0, @1, @2)")),
            "__run" => Some((vec![Str, Str, Str, Int], Opt(Box::new(Str)), "rt_run(p, @L, @0, @1, @2, @3)")),
            "__signal" => Some((vec![Int], Int, "rt_signal(p, @0)")),
            "__line" => Some((vec![], Opt(Box::new(Str)), "rt_line(p, @L)")),
            "__recv" => Some((vec![Int, Int, Int], Opt(Box::new(Str)), "rt_recv(p, @L, @0, @1, @2)")),
            "__send" => Some((vec![Int, Str, Int], Bool, "rt_send_all(p, @L, @0, @1, @2)")),
            "__accept" => Some((vec![Int, Int], Int, "rt_accept(p, @L, @0, @1)")),
            "__listen" => Some((vec![Str, Int], Int, "rt_listen(p, @0, @1)")),
            "__connect" => Some((vec![Str, Int, Int], Int, "rt_connect(p, @L, @0, @1, @2)")),
            "__take" => Some((vec![Int], Bool, "rt_take(p, @0)")),
            "__port" => Some((vec![Int], Int, "rt_port(p, @0)")),
            "__close" => Some((vec![Int], Void, "rt_close(p, @0)")),
            "__ask" => Some((vec![], Int, "rt_ask(p)")),
            "__task_done" => Some((vec![Int, Int], Bool, "rt_task_done(p, @L, @0, @1)")),
            "__task_cancel" => Some((vec![Int, Int], Void, "rt_task_cancel(p, @L, @0, @1)")),
            "time_ms" => Some((vec![], Int, "(rt_now(p) / 1000000)")),
            _ => None,
        };
        if let Some((types, ret, code)) = simple {
            need(types.len())?;
            let mut vals = Vec::new();
            for (a, t) in args.iter().zip(&types) {
                vals.push(self.expr_as(a, t)?);
            }
            let mut c = code.replace("@L", &line.to_string());
            for (i, v) in vals.iter().enumerate() {
                c = c.replace(&format!("@{i}"), &v.c);
            }
            if name == "explode" || name == "implode" {
                self.helpers();
            }
            let r = if ret == Void {
                self.put(format!("{c};"));
                Val { c: String::new(), ty: Void, own: false }
            } else {
                self.val(ret, c)
            };
            vals.iter().for_each(|v| self.drop(v));
            return Ok(r);
        }
        match name {
            "count" => {
                need(1)?;
                if let Some(s) = self.steady(&args[0]) {
                    return Ok(Val { c: s.len, ty: Int, own: false });
                }
                let v = self.expr(&args[0], None)?;
                if !matches!(v.ty, Ty::Arr(_) | Ty::Map(..)) {
                    return err(pos, format!("`count()` needs an array, found {}", show(&v.ty)));
                }
                let r = self.val(Int, format!("{}->len", v.c));
                self.drop(&v);
                Ok(r)
            }
            "intdiv" => {
                need(2)?;
                let (a, b) = (self.expr(&args[0], None)?, self.expr(&args[1], None)?);
                let (ty, u) = if a.ty == U64 || b.ty == U64 { (U64, "u") } else { (Int, "") };
                let (a, b) = (self.fit(a, &ty, args[0].pos)?, self.fit(b, &ty, args[1].pos)?);
                Ok(self.val(ty, format!("rt_{u}div(p, {line}, {}, {})", a.c, b.c)))
            }
            // `parallel_map($list, $f)`
            // Starts `$f()` in a process of its own, and gives the number of the task.
            "__async" => {
                need(1)?;
                let f = self.expr(&args[0], None)?;
                let Ty::Fn(_, made) = f.ty.clone() else { unreachable!() };
                self.sendable(&made, pos)?;
                let (id, u, cu) = (self.id(), mangle(&made), self.cty(&made));
                let _ = writeln!(self.protos, "static void task{id}(Proc *p);");
                let _ = writeln!(
                    self.code,
                    "static void task{id}(Proc *p) {{\nuint64_t owner = dec_int(p);\nint64_t ref = dec_int(p);\nclo *f = dec_clo(p);\nrt_done_in(p);\n\
                     {cu} r = (({cu} (*)(clo *))f->vt->call)(f);\nrel_clo(p, f);\nenc_int(p, 0);\nenc_{u}(p, r);\nrel_{u}(p, r);\nrt_task_made(p, owner, ref);\n}}"
                );
                let r = self.val(Int, format!("rt_async(p, {line}, task{id}, {})", f.c));
                self.drop(&f);
                Ok(r)
            }
            // The result of a task, and the same with a time to wait, which gives null if that is over.
            "__await" | "__await_for" => {
                let timed = name == "__await_for";
                need(2 + timed as usize)?;
                let (owner, task) = (self.expr_as(&args[0], &Int)?, self.expr_as(&args[1], &Int)?);
                let ms = if timed { self.expr_as(&args[2], &Int)?.c } else { "0".into() };
                let Some(want) = want.cloned() else { return err(pos, "write the type of the result") };
                let ty = match &want {
                    Ty::Opt(t) if timed => (**t).clone(),
                    t => t.clone(),
                };
                let r = self.dest(&want);
                self.put(format!("if (rt_await(p, {line}, {}, {}, {timed}, {ms})) {{\ndec_int(p);", owner.c, task.c));
                let v = Val { c: self.tmp(&ty, format!("dec_{}(p)", mangle(&ty))), ty, own: true };
                self.put("rt_done_in(p);");
                self.store(&r, v, pos)?;
                self.put("} else {");
                if timed {
                    self.store(&r, Val { c: "0".into(), ty: Ty::Null, own: false }, pos)?;
                } else {
                    self.put("__builtin_unreachable();");
                }
                self.put("}");
                Ok(r)
            }
            "__parallel" | "__parallel_range" => {
                // The second one gets the first number and how many there are in place of an array.
                let range = name == "__parallel_range";
                need(2 + range as usize)?;
                let list = self.expr(&args[0], None)?;
                let n = if range { self.expr(&args[1], None)?.c } else { format!("{}->len", list.c) };
                let f = self.expr(&args[1 + range as usize], None)?;
                let Ty::Fn(takes, made) = f.ty.clone() else { unreachable!() };
                let item = takes[0].clone();
                self.sendable(&item, pos)?;
                self.sendable(&made, pos)?;
                let all = Ty::Arr(made.clone());
                let (t, u, ct, cu) = (mangle(&item), mangle(&made), self.cty(&item), self.cty(&made));
                let (id, arr) = (self.id(), mangle(&all));
                self.cty(&all);
                let get = if range { "int64_t v = x->from + i;".to_string() } else if heap(&item) { format!("enc_{t}(p, in[i]); rt_part_in(p); {ct} v = dec_{t}(p); rt_done_in(p);") } else { format!("{ct} v = in[i];") };
                let drop = if heap(&item) { format!("rel_{t}(p, v);") } else { String::new() };
                // What was made is in the block of the parent after each one, so that nothing is lost in a crash.
                let give = if heap(&made) {
                    format!("p->out = x->made[b]; x->made[b] = NULL; enc_{u}(p, r); x->made[b] = p->out; p->out = NULL; rel_{u}(p, r);")
                } else {
                    format!("(({cu} *)x->out)[i] = r;")
                };
                let _ = writeln!(self.protos, "static void part{id}(Proc *p, struct parallel *x);");
                let _ = writeln!(
                    self.code,
                    "static void part{id}(Proc *p, struct parallel *x) {{\nclo *f = dec_clo(p);\nrt_done_in(p);\nconst {ct} *in = x->in;\n\
                     for (;;) {{\nint64_t i = atomic_fetch_add(&x->next, x->step), b = i / x->step, end = i + x->step < x->n ? i + x->step : x->n;\nif (i >= x->n) break;\n\
                     for (; i < end; i++) {{\nRT_TICK(p);\n{get}\n{cu} r = (({cu} (*)(clo *, {ct}))f->vt->call)(f, v);\n{drop}\n{give}\n}}\n}}\nrel_clo(p, f);\n}}"
                );
                let r = self.tmp(&all, format!("{arr}_new(p, {n})"));
                self.put(format!("if ({n}) {{\nstruct parallel x = rt_parts({n});\n{}\nx.work = part{id};", if range { format!("x.from = {};", list.c) } else { format!("x.in = {}->d;", list.c) }));
                if heap(&made) {
                    self.put(format!(
                        "int64_t blocks = rt_blocks(&x);\nx.made = rt_alloc(p, blocks * sizeof(Msg *));\nmemset(x.made, 0, blocks * sizeof(Msg *));\nrt_parallel(p, {line}, &x, {});\n\
                         for (int64_t b = 0; b < blocks; b++) {{\np->in = x.made[b];\np->in_at = 0;\nfor (int64_t i = b * x.step; i < x.n && i < (b + 1) * x.step; i++) {r}->d[{r}->len++] = dec_{u}(p);\nrt_done_in(p);\n}}\n\
                         rt_free(p, x.made, blocks * sizeof(Msg *));",
                        f.c
                    ));
                } else {
                    self.put(format!("x.out = {r}->d;\nrt_parallel(p, {line}, &x, {});\n{r}->len = x.n;", f.c));
                }
                self.put("}");
                self.drop(&list);
                self.drop(&f);
                Ok(Val { c: r, ty: all, own: true })
            }
            "__wrap" => {
                need(1)?;
                let v = self.expr(&args[0], None)?;
                if !whole(&v.ty) {
                    return err(pos, format!("only whole numbers can be wrapped, not {}", show(&v.ty)));
                }
                let ty = want.unwrap().clone();
                Ok(self.val(ty.clone(), format!("({}){}", cty(&ty), v.c)))
            }
            "__bytes" | "__string" => {
                need(1)?;
                let bytes = Ty::Arr(Box::new(Ty::Num(8, false)));
                self.reg(&bytes);
                let v = self.expr_as(&args[0], if name == "__bytes" { &Str } else { &bytes })?;
                let r = if name == "__bytes" {
                    let r = self.val(bytes, format!("arr_u8_new(p, {}->len)", v.c));
                    self.put(format!("{0}->len = {1}->len;\nif ({1}->len) memcpy({0}->d, {1}->d, {1}->len);", r.c, v.c));
                    r
                } else {
                    self.val(Str, format!("rt_str_of(p, {0}->len ? (char *){0}->d : \"\", {0}->len)", v.c))
                };
                self.drop(&v);
                Ok(r)
            }
            "abs" => {
                need(1)?;
                let v = self.expr(&args[0], None)?;
                let v = self.loose(v, pos)?;
                match v.ty {
                    Int => Ok(self.val(Int, format!("{0} < 0 ? rt_sub(p, {line}, 0, {0}) : {0}", v.c))),
                    Float => Ok(self.val(Float, format!("fabs({})", v.c))),
                    t => err(pos, format!("`abs()` needs a number, found {}", show(&t))),
                }
            }
            "min" | "max" => {
                need(2)?;
                let (mut a, mut b) = (self.expr(&args[0], None)?, self.expr(&args[1], None)?);
                let ty = join(&a.ty, &b.ty, None);
                if !number(&a.ty) || !number(&b.ty) {
                    return err(pos, format!("`{name}()` needs numbers, found {} and {}", show(&a.ty), show(&b.ty)));
                }
                a = self.fit(a, &ty, args[0].pos)?;
                b = self.fit(b, &ty, args[1].pos)?;
                Ok(self.val(ty, format!("{0} {2} {1} ? {0} : {1}", a.c, b.c, if name == "min" { "<" } else { ">" })))
            }
            "parse_float" => {
                need(1)?;
                let v = self.expr_as(&args[0], &Str)?;
                let r = self.val(Ty::Opt(Box::new(Float)), "{0}");
                self.put(format!("{0}.has = rt_parse_float(p, {1}, &{0}.v);", r.c, v.c));
                self.drop(&v);
                Ok(r)
            }
            "parse_int" => {
                need(1)?;
                let v = self.expr_as(&args[0], &Str)?;
                let r = self.val(Ty::Opt(Box::new(Int)), "{0}");
                self.put(format!("{0}.has = rt_parse_int({1}, &{0}.v);", r.c, v.c));
                self.drop(&v);
                Ok(r)
            }
            "isset" => {
                need(1)?;
                let (hold, look) = self.lookup(&args[0], pos)?;
                let c = match look {
                    Look::Item { ty: Ty::Opt(t), cond, c } => format!("({cond}) && {}", present(&t, &c)),
                    Look::Item { cond, .. } => cond,
                    Look::Value(Val { ty: Ty::Opt(t), c, .. }) => present(&t, &c),
                    Look::Value(v) => return err(pos, format!("{} is always set", show(&v.ty))),
                };
                let r = self.val(Bool, c);
                hold.iter().for_each(|v| self.drop(v));
                Ok(r)
            }
            "sleep_ms" => {
                need(1)?;
                let v = self.expr_as(&args[0], &Int)?;
                self.put(format!("rt_sleep(p, {line}, {});", v.c));
                Ok(none)
            }
            "send" => {
                need(2)?;
                let to = self.expr(&args[0], None)?;
                let t = match &to.ty {
                    Ty::Pid(t) if **t == Ty::Void => return err(pos, "this process receives no messages"),
                    Ty::Pid(t) => (**t).clone(),
                    t => return err(args[0].pos, format!("expected a Pid, found {}", show(t))),
                };
                let v = self.expr_as(&args[1], &t)?;
                self.encode(vec![v]);
                self.put(format!("rt_send(p, {line}, {});", to.c));
                Ok(none)
            }
            "self" => {
                need(0)?;
                match self.receives.clone() {
                    Some(t) => Ok(self.val(Ty::Pid(Box::new(t)), "rt_self(p)")),
                    None => err(pos, "say what this function receives to use `self()`: `function name() receives Type { ... }`"),
                }
            }
            "monitor" => {
                need(2)?;
                let to = self.expr(&args[0], None)?;
                if !matches!(to.ty, Ty::Pid(_)) {
                    return err(args[0].pos, format!("expected a Pid, found {}", show(&to.ty)));
                }
                let Some(t) = self.receives.clone() else {
                    return err(pos, "say what this function receives to use `monitor()`: `function name() receives Type { ... }`");
                };
                let v = self.expr_as(&args[1], &t)?;
                self.encode(vec![v]);
                self.put(format!("rt_monitor(p, {});", to.c));
                Ok(none)
            }
            "kill" | "own" | "link" => {
                need(1)?;
                if let ("link", Ex::Spawn(f, a)) = (name, &args[0].kind) {
                    return self.spawn(f, a, true, pos);
                }
                let to = self.expr(&args[0], None)?;
                if !matches!(to.ty, Ty::Pid(_)) {
                    return err(args[0].pos, format!("expected a Pid, found {}", show(&to.ty)));
                }
                let c = match name {
                    "kill" => format!("rt_kill(p->w, {});\nRT_TICK(p);", to.c),
                    "own" => format!("rt_tie(p, rt_self(p), {}, END_ALWAYS);", to.c),
                    _ => format!("rt_link(p, {});", to.c),
                };
                self.put(c);
                Ok(to)
            }
            "__sort" => {
                need(1)?;
                let v = self.expr(&args[0], None)?;
                let sort = match &v.ty {
                    Ty::Arr(t) if matches!(**t, Int | Float) => format!("sort_numbers(p, {}->d, @->d, @->len, {});", v.c, **t == Float),
                    Ty::Arr(t) if **t == Str => format!("sort_strings(p, {}->d, @->d, @->len);", v.c),
                    _ => {
                        self.drop(&v);
                        return self.expr(&Expr { kind: Ex::Call("sort_compared".into(), args.to_vec()), pos }, None);
                    }
                };
                let to = self.val(v.ty.clone(), format!("{}_new(p, {}->len)", mangle(&v.ty), v.c));
                self.put(format!("{}->len = {}->len;\n{}", to.c, v.c, sort.replace('@', &to.c)));
                self.drop(&v);
                Ok(to)
            }
            // The places of the items in the order of their values.
            "__order" => {
                need(1)?;
                let v = self.expr(&args[0], None)?;
                let (strings, float) = match &v.ty {
                    Ty::Arr(t) if matches!(**t, Int | Float | Str) => (**t == Str, **t == Float),
                    _ => {
                        self.drop(&v);
                        return self.expr(&Expr { kind: Ex::Call("order_compared".into(), args.to_vec()), pos }, None);
                    }
                };
                let ty = Ty::Arr(Box::new(Int));
                self.reg(&ty);
                let to = self.val(ty, format!("arr_int_new(p, {}->len)", v.c));
                self.put(format!("{0}->len = {1}->len;\nsort_order(p, {1}->d, {0}->d, {1}->len, {strings}, {float});", to.c, v.c));
                self.drop(&v);
                Ok(to)
            }
            "__text" => {
                need(1)?;
                let v = self.expr(&args[0], None)?;
                if matches!(v.ty, Str | Bool) || number(&v.ty) {
                    return self.text(v, pos);
                }
                self.drop(&v);
                Ok(self.literal("it holds an error"))
            }
            "__reply" => {
                need(3)?;
                let (to, id) = (self.expr_as(&args[0], &Int)?, self.expr_as(&args[1], &Int)?);
                let v = self.expr(&args[2], None)?;
                self.encode(vec![v]);
                self.put(format!("rt_reply(p, {}, {});", to.c, id.c));
                Ok(none)
            }
            "__answer" => {
                need(2)?;
                let (id, ms) = (self.expr_as(&args[0], &Int)?, self.expr_as(&args[1], &Int)?);
                let Some(want @ Ty::Opt(t)) = want else { return err(pos, "write the type of the answer") };
                let r = self.dest(want);
                self.put(format!("if (rt_answer(p, {line}, {}, {})) {{", id.c, ms.c));
                let v = Val { c: self.tmp(t, format!("dec_{}(p)", mangle(t))), ty: (**t).clone(), own: true };
                self.put("rt_done_in(p);");
                self.store(&r, v, pos)?;
                self.put("} else {");
                self.store(&r, Val { c: "0".into(), ty: Ty::Null, own: false }, pos)?;
                self.put("}");
                Ok(r)
            }
            "panic" => {
                need(1)?;
                let v = self.expr_as(&args[0], &Str)?;
                self.put(format!("rt_panic(p, {line}, {0}->d, {0}->len);", v.c));
                Ok(Val { ty: Ty::Never, ..none })
            }
            "exit" => {
                let code = match args {
                    [] => "0".to_string(),
                    [a] => self.expr_as(a, &Int)?.c,
                    _ => return err(pos, format!("`exit()` takes 1, not {}", args.len())),
                };
                self.put(format!("rt_exit(p, {line}, {code});"));
                Ok(Val { ty: Ty::Never, ..none })
            }
            "assert" => {
                need(1)?;
                let v = self.expr_as(&args[0], &Bool)?;
                self.put(format!("if (unlikely(!{})) PANIC(p, {line}, \"assertion failed\");", v.c));
                Ok(none)
            }
            _ => unreachable!("{name} is in BUILTINS"),
        }
    }
    fn helpers(&mut self) {
        self.reg(&Ty::Arr(Box::new(Ty::Str)));
        if self.seen.insert("explode()".into()) {
            self.data += EXPLODE;
        }
    }
}

/// The prototype and the code of a function. When the small stack of a process is full, the call is made again
/// on its large stack. A function whose frame turns out too big for a small stack is compiled with `FAR_name`
/// set, and then always runs on the large one.
fn function(ret: &str, name: &str, params: &[(String, String)], body: &str) -> (String, String) {
    let all = |f: &dyn Fn(&str, &str) -> String| params.iter().map(|(t, n)| f(t, n)).collect::<Vec<_>>().join(", ");
    let list = if params.is_empty() { "void".into() } else { all(&|t, n| format!("{t} {n}")) };
    let args = all(&|_, n| n.into());
    let fields: String = params.iter().map(|(t, n)| format!("{t} {n}; ")).collect();
    let from = all(&|_, n| format!("x->{n}"));
    let void = ret == "void";
    let (field, set, get) = if void { ("".into(), "", "") } else { (format!("{ret} r; "), "x->r = ", " return x.r;") };
    let back = |c: String| if void { format!("{{ {c}; return; }}") } else { format!("return {c};") };
    let proto = format!("static {ret} {name}({list})");
    let code = format!(
        "struct {name}$args {{ char none; {fields}{field}}};
static NOINLINE __attribute__((cold)) {ret} {name}$far({list});
#ifdef FAR_{name}
static NOINLINE {ret} {name}$body({list});
{proto} {{ if (likely(p->on_big)) {direct} {far} }}
static NOINLINE {ret} {name}$body({list}) {{
#else
#define {name}$body {name}
{proto} {{
#endif
if (RT_LOW(p)) {far}
{body}}}
static void {name}$run(void *a) {{ struct {name}$args *x = a; {set}{name}$body({from}); }}
static NOINLINE __attribute__((cold)) {ret} {name}$far({list}) {{ struct {name}$args x = {{ 0{comma}{args} }}; rt_far(p, {name}$run, &x);{get} }}
",
        comma = if params.is_empty() { "" } else { ", " },
        direct = back(format!("{name}$body({args})")),
        far = back(format!("{name}$far({args})")),
    );
    (proto, code)
}

enum Look {
    Item { ty: Ty, cond: String, c: String },
    Value(Val),
}

fn cty(t: &Ty) -> String {
    match t {
        Ty::Num(bits, sign) => format!("{}int{bits}_t", if *sign { "" } else { "u" }),
        Ty::F32 => "float".into(),
        Ty::Int => "int64_t".into(),
        Ty::Float => "double".into(),
        Ty::Bool => "bool".into(),
        Ty::Str => "Str *".into(),
        Ty::Pid(_) => "uint64_t".into(),
        Ty::Ref(t) => cty(t) + " *",
        Ty::Opt(e) if heap(e) => cty(e),
        Ty::Opt(_) => mangle(t),
        Ty::Void | Ty::Never | Ty::Null => "void".into(),
        Ty::Fn(..) => "clo *".into(),
        Ty::Named(..) if !heap(t) => mangle(t),
        _ => mangle(t) + " *",
    }
}
fn present(inner: &Ty, c: &str) -> String {
    if heap(inner) { format!("({c} != NULL)") } else { format!("{c}.has") }
}
fn names_of(f: &[(Ty, String)]) -> String {
    f.iter().map(|(t, n)| format!("{} ${n}", show(t))).collect::<Vec<_>>().join(", ")
}
/// Like `mangle`, but it also tells apart types that look the same in C.
fn exact(t: &Ty) -> String {
    match t {
        Ty::Pid(t) => format!("pid$L{}$R", exact(t)),
        Ty::Fn(a, t) => format!("fn$L{}$R{}", a.iter().map(exact).collect::<Vec<_>>().join("$C"), exact(t)),
        Ty::Arr(t) => format!("arr_{}", exact(t)),
        Ty::Map(k, v) => format!("map_{}_{}", exact(k), exact(v)),
        Ty::Opt(t) => format!("opt_{}", exact(t)),
        Ty::Named(n, a) => format!("N_{}$L{}$R", in_c(n), a.iter().map(exact).collect::<Vec<_>>().join("$C")),
        t => mangle(t),
    }
}
/// Finds the type parameters in `open` that make it the same as `t`.
fn unify(open: &Ty, t: &Ty, names: &[String], m: &mut Subst) {
    match (open, t) {
        (_, Ty::Null | Ty::Never) => {}
        (Ty::Named(..), Ty::Ref(_)) => {}
        (Ty::Named(n, a), _) if n == "__Wide" => unify(&a[0], t, names, m),
        (Ty::Named(n, a), _) if a.is_empty() && names.contains(n) => {
            if *t != Ty::Void && !t.mentions(names) {
                m.entry(n.clone()).or_insert_with(|| t.clone());
            }
        }
        (Ty::Named(n, a), Ty::Named(k, b)) if n == k => a.iter().zip(b).for_each(|(a, b)| unify(a, b, names, m)),
        (Ty::Arr(a), Ty::Arr(b)) | (Ty::Opt(a), Ty::Opt(b)) | (Ty::Pid(a), Ty::Pid(b)) | (Ty::Ref(a), Ty::Ref(b)) => unify(a, b, names, m),
        (Ty::Opt(a), b) => unify(a, b, names, m),
        (Ty::Map(a, b), Ty::Map(c, d)) => {
            unify(a, c, names, m);
            unify(b, d, names, m)
        }
        (Ty::Fn(a, r), Ty::Fn(b, s)) => {
            a.iter().zip(b).for_each(|(a, b)| unify(a, b, names, m));
            unify(r, s, names, m)
        }
        _ => {}
    }
}
/// A method as it is written, without the names of what it takes.
fn signature_of(f: &Func) -> String {
    let params: Vec<_> = f.params.iter().map(|p| show(&p.0)).collect();
    let ret = if f.ret == Ty::Void { String::new() } else { format!(": {}", show(&f.ret)) };
    format!("function {}({}){ret}", f.name, params.join(", "))
}
/// The type that both branches fit.
fn join(a: &Ty, b: &Ty, want: Option<&Ty>) -> Ty {
    if let Some(w) = want {
        if *a != Ty::Never || *b != Ty::Never {
            return w.clone();
        }
    }
    let opt = |t: &Ty| if matches!(t, Ty::Opt(_)) { t.clone() } else { Ty::Opt(Box::new(t.clone())) };
    match (a, b) {
        (Ty::Never, t) | (t, Ty::Never) => t.clone(),
        (Ty::Null, t) | (t, Ty::Null) if *t != Ty::Null => opt(t),
        (a, b) if a != b && number(a) && number(b) => match (whole(a), whole(b)) {
            (true, true) if *a == U64 || *b == U64 => U64,
            (true, true) => Ty::Int,
            _ => Ty::Float,
        },
        (Ty::Opt(_), _) => a.clone(),
        (_, Ty::Opt(_)) => b.clone(),
        _ => a.clone(),
    }
}

const ARRAY: &str = include_str!("array.c.in");

// Entries stay in the order they were added, as in PHP. `idx` maps a hash to the entry plus one.
const MAP: &str = include_str!("map.c.in");

const EXPLODE: &str = include_str!("explode.c.in");
