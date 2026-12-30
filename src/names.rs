//! Namespaces: finds out which declaration each name stands for, and puts its full name there, such as `Geo\Circle`.
//! After this the rest of the compiler does not have to know about `namespace` and `use`.

use crate::ast::*;
use crate::codegen::BUILTINS;
use crate::lexer::Error;
use std::collections::{HashMap, HashSet};

struct Sym {
    pos: usize,
    private: bool,
}

struct Names<'a> {
    units: &'a [Unit],
    std_end: usize,
    /// All declarations by their full names, except for the functions of `std.skein`, which a program can have as well.
    syms: HashMap<(Kind, String), Sym>,
    std: HashSet<String>,
    /// What `use` gives a name to, for each file.
    uses: Vec<HashMap<String, String>>,
    errors: Vec<Error>,
    // Where the code is that is being looked at:
    unit: usize,
    generics: Vec<String>,
}

fn full(ns: &str, name: &str) -> String {
    if ns.is_empty() { name.into() } else { format!("{ns}\\{name}") }
}
/// `Circle` of `Geo\Circle`.
pub fn last(name: &str) -> &str {
    name.rsplit('\\').next().unwrap()
}
fn unit_at(units: &[Unit], pos: usize) -> usize {
    units.partition_point(|u| u.start <= pos).max(1) - 1
}
/// Whether code at `pos` can use what is private at `owner`: code of the same namespace, or of one inside of it.
/// A file without a namespace keeps such things to itself.
pub fn visible(units: &[Unit], owner: usize, pos: usize) -> bool {
    let (a, b) = (unit_at(units, owner), unit_at(units, pos));
    let ns = &units[a].ns;
    a == b || !ns.is_empty() && units[b].ns.strip_prefix(ns.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('\\'))
}
/// For whom something is that is private at `owner`.
pub fn owner(units: &[Unit], owner: usize) -> String {
    match units[unit_at(units, owner)].ns.as_str() {
        "" => "the file that it is in".into(),
        ns => format!("`{ns}`"),
    }
}
fn say(kind: Kind, name: &str) -> String {
    match kind {
        Kind::Func => format!("function `{name}()`"),
        Kind::Type => format!("type `{name}`"),
        Kind::Const => format!("constant `{name}`"),
    }
}

pub fn resolve(prog: &mut Program, std_end: usize) -> Result<(), Vec<Error>> {
    let units = std::mem::take(&mut prog.units);
    let mut n = Names { units: &units, std_end, syms: HashMap::new(), std: HashSet::new(), uses: Vec::new(), errors: Vec::new(), unit: 0, generics: Vec::new() };
    n.owners();
    for f in &mut prog.funcs {
        n.declare(Kind::Func, &mut f.name, f.pos, f.private);
    }
    for s in &mut prog.structs {
        n.declare(Kind::Type, &mut s.name, s.pos, s.private);
    }
    for e in &mut prog.enums {
        n.declare(Kind::Type, &mut e.name, e.pos, e.private);
    }
    for i in &mut prog.interfaces {
        n.declare(Kind::Type, &mut i.name, i.pos, i.private);
    }
    for c in &mut prog.consts {
        n.declare(Kind::Const, &mut c.name, c.pos, c.private);
    }
    for i in 0..units.len() {
        let uses = n.read_uses(i);
        n.uses.push(uses);
    }
    // `std.skein` only uses its own names.
    for f in prog.funcs.iter_mut().filter(|f| f.pos >= std_end) {
        n.enter(&mut f.generics, f.pos);
        n.func(f);
    }
    for s in prog.structs.iter_mut().filter(|s| s.pos >= std_end) {
        n.enter(&mut s.generics, s.pos);
        s.bounds.iter_mut().flatten().chain(&mut s.implements).for_each(|t| n.ty(t, s.pos));
        s.fields.iter_mut().for_each(|f| n.ty(&mut f.0, s.pos));
        s.methods.iter_mut().for_each(|f| n.func(f));
    }
    for e in prog.enums.iter_mut().filter(|e| e.pos >= std_end) {
        n.enter(&mut e.generics, e.pos);
        e.bounds.iter_mut().flatten().chain(&mut e.implements).for_each(|t| n.ty(t, e.pos));
        e.methods.iter_mut().for_each(|f| n.func(f));
        e.cases.iter_mut().flat_map(|c| &mut c.1).for_each(|f| n.ty(&mut f.0, e.pos));
    }
    for i in prog.interfaces.iter_mut().filter(|i| i.pos >= std_end) {
        n.enter(&mut i.generics, i.pos);
        i.bounds.iter_mut().flatten().chain(&mut i.extends).for_each(|t| n.ty(t, i.pos));
        i.methods.iter_mut().for_each(|f| n.func(f));
    }
    for c in prog.consts.iter_mut().filter(|c| c.pos >= std_end) {
        n.enter(&mut Vec::new(), c.pos);
        visit(&mut c.value, &mut |x| n.node(x));
    }
    // The program starts in the file that was given.
    let main = units.get(1).map_or("main".into(), |u| full(&u.ns, "main"));
    prog.main = if n.syms.contains_key(&(Kind::Func, main.clone())) { main } else { "main".into() };
    let errors = n.errors;
    prog.units = units;
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

impl Names<'_> {
    fn err(&mut self, pos: usize, msg: String) {
        self.errors.push(Error { pos, msg });
    }
    /// The first part of a namespace belongs to one package, so that no other can get at what is private in it.
    fn owners(&mut self) {
        let mut roots: HashMap<&str, &Unit> = HashMap::new();
        for u in self.units.iter().filter(|u| !u.ns.is_empty()) {
            let root = u.ns.split('\\').next().unwrap();
            let first = *roots.entry(root).or_insert(u);
            if first.origin != u.origin {
                // The program is told that a package has the name, whichever came first.
                let (at, of) = if first.origin.is_empty() { (first, u) } else { (u, first) };
                self.err(at.ns_pos, format!("the namespace `{root}` belongs to the package `{}`, so choose another name", of.origin));
                return;
            }
        }
    }
    fn declare(&mut self, kind: Kind, name: &mut String, pos: usize, private: bool) {
        if kind == Kind::Func && pos < self.std_end {
            self.std.insert(name.clone());
            return;
        }
        *name = full(&self.units[unit_at(self.units, pos)].ns, name);
        // If it is there twice, that is reported later.
        self.syms.entry((kind, name.clone())).or_insert(Sym { pos, private });
    }
    fn read_uses(&mut self, unit: usize) -> HashMap<String, String> {
        const KINDS: [Kind; 3] = [Kind::Func, Kind::Type, Kind::Const];
        let mut out: HashMap<String, String> = HashMap::new();
        let u = &self.units[unit];
        for (path, name, pos) in &u.uses {
            let path = path.trim_start_matches('\\');
            let found: Vec<Kind> = KINDS.into_iter().filter(|k| self.syms.contains_key(&(*k, path.to_string()))).collect();
            let inside = format!("{path}\\");
            if found.is_empty() && !self.units.iter().any(|u| u.ns == path || u.ns.starts_with(&inside)) {
                self.err(*pos, format!("there is no `{path}` (the file it is in has to be there with `import`)"));
                continue;
            }
            if let Some(k) = found.iter().find(|k| !self.allowed(&(**k, path.to_string()), *pos)) {
                self.private(*k, path, *pos);
                continue;
            }
            let own = full(&u.ns, name);
            if own != path && found.iter().any(|k| self.syms.contains_key(&(*k, own.clone()))) || out.insert(name.clone(), path.into()).is_some() {
                self.err(*pos, format!("`{name}` is something else here already: write `use {path} as ...;`"));
            }
        }
        out
    }
    fn allowed(&self, key: &(Kind, String), pos: usize) -> bool {
        let s = &self.syms[key];
        !s.private || visible(self.units, s.pos, pos)
    }
    fn private(&mut self, kind: Kind, name: &str, pos: usize) {
        let to = owner(self.units, self.syms[&(kind, name.to_string())].pos);
        self.err(pos, format!("the {} is private to {to}", say(kind, name)));
    }

    /// Goes to a declaration with these type parameters. In a namespace they get a name that no type can have, so
    /// that a `T` in a package has nothing to do with a type `T` of the program.
    fn enter(&mut self, generics: &mut [String], pos: usize) {
        let units = self.units;
        self.unit = unit_at(units, pos);
        self.generics = generics.to_vec();
        let ns = &units[self.unit].ns;
        if ns.is_empty() {
            return;
        }
        for g in generics {
            if self.syms.contains_key(&(Kind::Type, full(ns, g))) {
                self.errors.push(Error { pos, msg: format!("`{g}` is a type already, so choose another name for the type parameter") });
            }
            g.push('\'');
        }
    }
    fn func(&mut self, f: &mut Func) {
        f.bounds.iter_mut().flatten().for_each(|t| self.ty(t, f.pos));
        f.params.iter_mut().for_each(|p| self.ty(&mut p.0, f.pos));
        self.ty(&mut f.ret, f.pos);
        f.receives.iter_mut().for_each(|t| self.ty(t, f.pos));
        f.defaults.iter_mut().for_each(|e| visit(e, &mut |x| self.node(x)));
        visit_all(&mut f.body, &mut |x| self.node(x));
    }
    fn node(&mut self, n: Node) {
        match n {
            Node::Ty(t, pos) => self.ty(t, pos),
            Node::Name(Kind::Type, n, _) if n == "self" => {} // the struct that it is in
            // `Geo\Point::origin()`: a static method is found by its type.
            Node::Name(Kind::Func, name, pos) if name.contains("::") => {
                let (of, method) = name.split_once("::").unwrap();
                if of != "self" {
                    if let Some(to) = self.find(Kind::Type, of, pos) {
                        *name = format!("{to}::{method}");
                    }
                }
            }
            Node::Name(kind, name, pos) => {
                if let Some(to) = self.find(kind, name, pos) {
                    *name = to;
                }
            }
            // `MAX` in a `match` can be a case or a constant, which depends on what is matched.
            Node::Maybe(name, to) => *to = self.look(Kind::Const, name).filter(|n| self.allowed(&(Kind::Const, n.clone()), self.units[self.unit].start)),
            _ => {}
        }
    }
    fn ty(&mut self, t: &mut Ty, pos: usize) {
        match t {
            Ty::Named(n, _) if n == "self" => {}
            Ty::Named(n, args) => {
                if self.generics.contains(n) {
                    if !self.units[self.unit].ns.is_empty() {
                        n.push('\'');
                    }
                } else if let Some(to) = self.find(Kind::Type, n, pos) {
                    *n = to;
                }
                args.iter_mut().for_each(|t| self.ty(t, pos));
            }
            Ty::Arr(t) | Ty::Opt(t) | Ty::Pid(t) | Ty::Ref(t) => self.ty(t, pos),
            Ty::Map(k, v) => {
                self.ty(k, pos);
                self.ty(v, pos)
            }
            Ty::Fn(p, t) => {
                p.iter_mut().for_each(|t| self.ty(t, pos));
                self.ty(t, pos)
            }
            _ => {}
        }
    }

    /// The full name of what `name` stands for in this file. A function of `std.skein` starts with `\` if the program
    /// has one with the same name, which is not meant here.
    fn look(&self, kind: Kind, name: &str) -> Option<String> {
        let has = |n: String| self.syms.contains_key(&(kind, n.clone())).then_some(n);
        let u = &self.units[self.unit];
        let from_std = |n: &str| (kind == Kind::Func && self.std.contains(n)).then(|| if has(n.into()).is_some() { format!("\\{n}") } else { n.into() });
        if let Some(n) = name.strip_prefix('\\') {
            let built_in = kind == Kind::Func && BUILTINS.contains(&n);
            return if built_in { Some(n.into()) } else { has(n.into()).or_else(|| from_std(n)) };
        }
        if let Some((first, rest)) = name.split_once('\\') {
            // Starting from a name that `use` gave, from this namespace, or from the top.
            let used = self.uses[self.unit].get(first).and_then(|p| has(format!("{p}\\{rest}")));
            return used.or_else(|| has(full(&u.ns, name))).or_else(|| has(name.into()));
        }
        if let Some(n) = self.uses[self.unit].get(name).and_then(|p| has(p.clone())) {
            return Some(n);
        }
        if !u.ns.is_empty() {
            if let Some(n) = has(full(&u.ns, name)) {
                return Some(n);
            }
        }
        if u.ns.is_empty() && u.origin != "std" {
            return has(name.into()).or_else(|| from_std(name));
        }
        // Everywhere else only the standard library is there without a namespace.
        from_std(name).or_else(|| has(name.into()).filter(|n| {
            let pos = self.syms[&(kind, n.clone())].pos;
            pos < self.std_end || self.units[unit_at(self.units, pos)].origin == "std"
        }))
    }
    fn find(&mut self, kind: Kind, name: &str, pos: usize) -> Option<String> {
        if let Some(n) = self.look(kind, name) {
            let key = (kind, n);
            if self.syms.contains_key(&key) && !self.allowed(&key, pos) {
                self.private(kind, &key.1, pos);
            }
            return Some(key.1);
        }
        if kind == Kind::Func && (BUILTINS.contains(&name) || name.starts_with("__")) {
            return None;
        }
        // There is none. If something in another place has this name, that may have been meant.
        let mut others: Vec<&String> = self.syms.keys().filter(|k| k.0 == kind && last(&k.1) == last(name) && self.allowed(k, pos)).map(|k| &k.1).collect();
        others.sort();
        let what = say(kind, name);
        match others.first() {
            Some(n) if n.contains('\\') => self.err(pos, format!("there is no {what} here: write `{n}`, or put `use {n};` at the top of the file")),
            Some(n) => self.err(pos, format!("there is no {what} here: write `\\{n}` for the one that is not in a namespace")),
            None if name.contains('\\') => self.err(pos, format!("there is no {what}")),
            None => {} // reported later, together with the other mistakes
        }
        None
    }
}
