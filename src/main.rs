mod ast;
mod cache;
mod codegen;
mod fmt;
mod lexer;
mod names;
mod parser;

use ast::{Links, Program};
use codegen::Source;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const HELP: &str = "usage:
  skein run [flags] <file> [args]       compile and run
  skein build [flags] <file> [-o out]   compile to a native program
  skein lib [flags] <file> [-o out.so]  compile to a library for C, with a header next to it
  skein test [flags] <files>            run the `test \"...\" { }` blocks in them
  skein check <file>                    only look for mistakes
  skein fmt [--check] <files>           set the indentation; `-` reads the input
  skein new <directory>                 start a project
  skein add <git url>                   put a package into packages/
  skein c <file>                        print the C code that is generated
  skein version

flags:
  --dev       compile faster, to a program that is slower
  --symbols   keep the names of functions, for debuggers and profilers
  --native    use all that the processor of this computer has: the program may not run on others";

fn report(src: &Source, e: &lexer::Error) {
    let n = src.files.partition_point(|f| f.0 <= e.pos).max(1) - 1;
    let (from, file) = &src.files[n];
    let to = src.files.get(n + 1).map_or(src.text.len(), |f| f.0);
    let text = &src.text[*from..to];
    let pos = (e.pos - from).min(text.len());
    let start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let line = text[..pos].matches('\n').count() + 1;
    let col = text[start..pos].chars().count() + 1;
    let shown = text[start..].lines().next().unwrap_or("").replace('\t', " ");
    let gutter = " ".repeat(line.to_string().len());
    eprintln!("error: {}\n{gutter}--> {file}:{line}:{col}\n{gutter} |\n{line} | {shown}\n{gutter} | {}^\n", e.msg, " ".repeat(col - 1));
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    exit(2)
}

/// Reads a file and everything that it imports.
fn read(file: &str) -> (Source, Program, Links) {
    let mut src = Source { text: String::new(), files: Vec::new() };
    let mut prog = Program::default();
    let mut done = std::collections::HashSet::new();
    let mut links = Links::default();
    // The packages that may use C, and those that want to: the package and the position.
    let mut may = std::collections::HashSet::from([String::new()]);
    let mut wants = Vec::new();
    let root = Path::new(file).parent().unwrap_or(Path::new("")).to_path_buf();
    let packages = std::fs::canonicalize(root.join("packages")).ok();
    // The file, what to call it, where it was asked for, and the package that it is from.
    let mut todo = vec![(PathBuf::from(file), file.to_string(), None, String::new(), false)];
    add(&mut src, &mut prog, "std", "std", include_str!("../std/std.skein"));
    while let Some((path, name, from, mut origin, c)) = todo.pop() {
        let std = name.strip_prefix("std:").map(|n| STD.iter().find(|s| s.0 == n).map(|s| s.1.to_string()));
        let text = match std {
            Some(Some(t)) => Ok((PathBuf::from(&name), t)),
            Some(None) => Err("there is no such file in the standard library".into()),
            None => std::fs::canonicalize(&path).and_then(|p| Ok((p.clone(), std::fs::read_to_string(p)?))).map_err(|e| e.to_string()),
        };
        let (path, text) = match text {
            Ok(t) => t,
            Err(e) => match from {
                Some(pos) => stop(&src, &[lexer::Error { pos, msg: format!("cannot read {name}: {e}") }]),
                None => fail(format!("cannot read {name}: {e}")),
            },
        };
        if let Some(Ok(inside)) = packages.as_ref().map(|p| path.strip_prefix(p)) {
            origin = first_part(inside);
        }
        if c {
            may.insert(origin.clone());
        }
        if !done.insert(path.clone()) {
            continue;
        }
        let known = prog.externs.len();
        let first = prog.imports.len();
        let consts = prog.consts.len();
        add(&mut src, &mut prog, &name, &origin, &text);
        // `const TEXT = embed("file");` puts what is in a file into the program.
        for c in &mut prog.consts[consts..] {
            let ast::Ex::Call(f, args) = &c.value.kind else { continue };
            let ("embed", [ast::Expr { kind: ast::Ex::Str(p), pos }]) = (f.as_str(), &args[..]) else { continue };
            let [ast::Piece::Lit(from)] = &p[..] else { continue };
            if !origin.is_empty() && (from.starts_with('/') || from.split('/').any(|p| p == "..")) {
                stop(&src, &[lexer::Error { pos: *pos, msg: "a package can only `embed` files that are next to it or below".into() }]);
            }
            let text = std::fs::read_to_string(path.parent().unwrap_or(Path::new("")).join(from));
            let text = text.unwrap_or_else(|e| stop(&src, &[lexer::Error { pos: *pos, msg: format!("cannot read {from}: {e}") }]));
            c.value.kind = ast::Ex::Str(vec![ast::Piece::Lit(text)]);
        }
        for e in &prog.externs[known..] {
            wants.push((origin.clone(), e.pos));
            for from in &e.from {
                if !from.ends_with(".c") {
                    if !links.libs.contains(from) {
                        links.libs.push(from.clone());
                    }
                    continue;
                }
                match std::fs::canonicalize(path.parent().unwrap_or(Path::new("")).join(from)) {
                    Ok(f) if links.files.contains(&f) => {}
                    Ok(f) => links.files.push(f),
                    Err(err) => stop(&src, &[lexer::Error { pos: e.pos, msg: format!("cannot read {from}: {err}") }]),
                }
            }
        }
        for ast::Import { name: import, pos, c } in prog.imports[first..].iter().rev() {
            if *c && !origin.is_empty() {
                stop(&src, &[lexer::Error { pos: *pos, msg: "only the program itself can allow a package to use C, so leave out `with extern`".into() }]);
            }
            // Next to the file that asks for it, or else in the packages of the project.
            let near = path.parent().unwrap_or(Path::new("")).join(import);
            let package = root.join("packages").join(import);
            let shown = near.strip_prefix(std::fs::canonicalize(&root).unwrap_or_default()).unwrap_or(&near).display().to_string();
            if import.starts_with("std:") {
                todo.push((PathBuf::new(), import.clone(), Some(*pos), "std".into(), false));
            } else if near.exists() || !package.exists() {
                todo.push((near.clone(), shown, Some(*pos), origin.clone(), *c));
            } else {
                todo.push((package, format!("packages/{import}"), Some(*pos), first_part(Path::new(import)), *c));
            }
        }
    }
    let errors: Vec<_> = wants.into_iter().filter(|(origin, _)| !may.contains(origin)).map(|(origin, pos)| lexer::Error {
        pos,
        msg: format!("the package `{origin}` uses C, which can do everything that this user can, without a `System`: if you trust it, write `import \"{origin}/...\" with extern;` in the program"),
    }).collect();
    if !errors.is_empty() {
        stop(&src, &errors);
    }
    (src, prog, links)
}
const STD: &[(&str, &str)] = &[("http", include_str!("../std/http.skein"))];

fn first_part(p: &Path) -> String {
    p.components().next().map_or(String::new(), |c| c.as_os_str().to_string_lossy().into())
}

fn add(src: &mut Source, prog: &mut Program, name: &str, origin: &str, text: &str) {
    let start = src.text.len();
    src.text += text;
    src.text.push('\n');
    src.files.push((start, name.into()));
    if let Err(e) = parser::parse(&src.text, start, start + text.len(), prog) {
        stop(src, &[e]);
    }
    prog.units.last_mut().unwrap().origin = origin.into();
}

fn stop(src: &Source, errors: &[lexer::Error]) -> ! {
    errors.iter().for_each(|e| report(src, e));
    exit(2)
}

/// What to do with the `test` blocks of a program.
#[derive(PartialEq)]
enum Tests {
    Skip,
    Check,
    Run,
}

fn to_c(file: &str, tests: Tests) -> (String, Links) {
    let (mut src, mut prog, mut links) = read(file);
    let own = |pos: usize| pos >= src.files[1].0 && src.files.get(2).is_none_or(|f| pos < f.0);
    let main = |f: &ast::Func| f.name == "main" && own(f.pos);
    if tests == Tests::Skip {
        prog.funcs.retain(|f| !prog.tests.iter().any(|t| t.name == f.name));
    } else if tests == Tests::Run || prog.tests.iter().any(|t| own(t.pos)) && !prog.funcs.iter().any(main) {
        let all: Vec<_> = prog.tests.iter().filter(|t| own(t.pos)).collect();
        let quote = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
        let names: Vec<_> = all.iter().map(|t| quote(&t.what)).collect();
        let funcs: Vec<_> = all.iter().map(|t| format!("{}(...)", t.name)).collect();
        let ns = prog.units.get(1).map_or("", |u| &u.ns);
        let ns = if ns.is_empty() { String::new() } else { format!("namespace {ns}; ") };
        let text = format!("{ns}function main() receives TestEvent {{ \\run_tests([{}], [{}]); }}", names.join(", "), funcs.join(", "));
        if all.is_empty() {
            fail(format!("there is no `test \"...\" {{ }}` in {file}"));
        }
        prog.funcs.iter_mut().filter(|f| main(f)).for_each(|f| f.name = "main__".into());
        add(&mut src, &mut prog, "<tests>", "", &text);
    }
    if let Err(e) = names::resolve(&mut prog, src.std_end()) {
        stop(&src, &e);
    }
    match codegen::compile(&src, prog, &mut links) {
        Ok(c) => (format!("{}\n{c}", include_str!("runtime.c")), links),
        Err(e) => stop(&src, &e),
    }
}

fn read_file(file: &str) -> String {
    std::fs::read_to_string(file).unwrap_or_else(|e| fail(format!("cannot read {file}: {e}")))
}
fn formatted(file: &str, text: &str) -> String {
    fmt::format(text).unwrap_or_else(|e| stop(&Source { text: text.into(), files: vec![(0, file.into())] }, &[e]))
}

/// Gets a package with git, and writes down which version it was.
fn add_package(url: &str) {
    let name = url.trim_end_matches('/').rsplit(['/', ':']).next().unwrap_or("").trim_end_matches(".git");
    if name.is_empty() || name.starts_with('.') || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
        fail(format!("cannot tell the name of the package from {url}"));
    }
    let dir = Path::new("packages").join(name);
    if dir.exists() {
        fail(format!("{} is there already", dir.display()));
    }
    let git = |args: &[&str]| Command::new("git").args(args).output().unwrap_or_else(|e| fail(format!("cannot run git: {e}")));
    let path = dir.display().to_string();
    let o = git(&["clone", "--quiet", "--depth", "1", "--", url, &path]);
    if !o.status.success() {
        fail(String::from_utf8_lossy(&o.stderr).trim());
    }
    let version = String::from_utf8_lossy(&git(&["-C", &path, "rev-parse", "HEAD"]).stdout).trim().to_string();
    let mut list = std::fs::read_to_string("packages.txt").unwrap_or_default();
    list += &format!("{name} {url} {version}\n");
    std::fs::write("packages.txt", list).unwrap_or_else(|e| fail(format!("cannot write packages.txt: {e}")));
    println!("added {name} at {version}\nuse it with: import \"{name}/<file>.skein\";");
}

fn new_project(dir: &Path) {
    let files = [
        ("main.skein", "function greeting(string $name): string { return \"Hello, $name!\"; }\n\nfunction main(System $sys) {\n    echo greeting($sys->args[0] ?? \"world\"), \"\\n\";\n}\n\ntest \"it greets\" {\n    assert(greeting(\"Sara\") == \"Hello, Sara!\");\n}\n"),
        (".gitignore", "/main\n"),
    ];
    std::fs::create_dir(dir).unwrap_or_else(|e| fail(format!("cannot make {}: {e}", dir.display())));
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap_or_else(|e| fail(format!("cannot write {name}: {e}")));
    }
    println!("made {0}\nrun it with: skein run {0}/main.skein\ntest it with: skein test {0}/main.skein", dir.display());
}

/// A new directory that only this user can write to.
fn private_dir() -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    for n in 0..1000 {
        let d = std::env::temp_dir().join(format!("skein-{}-{n}", std::process::id()));
        if std::fs::DirBuilder::new().mode(0o700).create(&d).is_ok() {
            return d;
        }
    }
    fail("cannot create a temporary directory")
}

fn cc() -> Command {
    let mut cc = Command::new(std::env::var("CC").unwrap_or("cc".into()));
    cc.env("LC_ALL", "C");
    cc
}
#[derive(Default, Clone, Copy)]
struct Flags {
    dev: bool,
    symbols: bool,
    /// For the processor of this computer only.
    native: bool,
    /// Whether it is a library.
    lib: bool,
}
impl Flags {
    fn for_cc(&self, code: &str) -> Vec<String> {
        let mut all = vec!["-std=gnu11", "-fwrapv", "-fno-math-errno", "-fno-trapping-math", "-ffp-contract=off", "-ffixed-r15", "-fno-plt", "-pthread", "-Wl,-z,now"];
        if self.dev {
            // Without looking at how much stack each function needs, so every process gets a large one.
            all.extend(["-Og", "-DFAR_ALL=true"]);
        } else {
            all.extend(["-O2", "-ftree-vectorize", "-fvect-cost-model=dynamic", "-falign-functions=64", "--param", "early-inlining-insns=60", "--param", "max-inline-insns-auto=60", "-Wframe-larger-than=512"]);
        }
        if self.native {
            all.push("-march=native");
        }
        if self.lib {
            all.extend(["-shared", "-fPIC", "-fvisibility=hidden"]);
        }
        if !self.symbols {
            all.push("-s");
        }
        if std::env::var_os("SKEIN_CHECK").is_some() {
            all.push("-DRT_CHECK");
        }
        let mut all: Vec<String> = all.into_iter().map(String::from).collect();
        // A large program is split up after it was looked at as a whole. For a small one that takes longer.
        let jobs = std::env::var("SKEIN_JOBS").ok().and_then(|n| n.parse().ok()).unwrap_or(std::thread::available_parallelism().map_or(1, |n| n.get()).min(8));
        if !self.dev && jobs > 1 && code.len() > 200_000 {
            all.push(format!("-flto={jobs}"));
        }
        all
    }
}

/// Builds a program and gives the file it is in, which is in the cache, or else in the directory.
fn make((code, links): (String, Links), flags: Flags, dir: &Path) -> PathBuf {
    if !links.main && !flags.lib {
        fail("there is no `function main()` to start with: with `skein lib` this becomes a library");
    }
    let args = flags.for_cc(&code);
    // Files in C can include others, and libraries can change, so that is always done again.
    let own = links.files.is_empty() && links.libs.is_empty();
    let cached = cache::Cache::open().filter(|_| own).and_then(|c| Some((c, cache::key(cc().get_program(), &[&args.join(" "), &code])?)));
    let Some((cache, key)) = cached else {
        let out = dir.join("program");
        compile((code, links), &args, &out);
        return out;
    };
    cache.get(&key).unwrap_or_else(|| {
        let new = cache.new_file();
        compile((code, links), &args, &new);
        cache.put(&key, &new).unwrap_or_else(|e| fail(format!("cannot write to the cache: {e}")))
    })
}
/// A library, and its header.
fn library(file: &str, mut flags: Flags, out: &Path) {
    flags.lib = true;
    let (code, links) = to_c(file, Tests::Skip);
    if links.header.is_empty() {
        fail(format!("there is no `export function` in {file}"));
    }
    let name = out.file_name().unwrap_or_default().to_string_lossy();
    let short = name.strip_prefix("lib").unwrap_or(&name).split('.').next().unwrap_or("").to_string();
    let id: String = short.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if id.is_empty() || id.starts_with(|c: char| c.is_ascii_digit()) {
        fail(format!("a library cannot have the name {name}"));
    }
    if ["c", "m", "dl", "rt", "pthread", "util"].contains(&id.as_str()) {
        fail(format!("lib{id}.so is a part of the system: choose another name with `-o`"));
    }
    let header = format!(
        "// Made by skein from {file}. Any thread can call these, also at the same time.\n#pragma once\n#include <stdbool.h>\n#include <stdint.h>\n#ifdef __cplusplus\nextern \"C\" {{\n#endif\n\n\
         {}\n// Why the last call of this thread crashed, or NULL if it did not. A function that crashed gives 0 or NULL.\nconst char *{id}_error(void);\n\n#ifdef __cplusplus\n}}\n#endif\n",
        links.header
    );
    build((format!("#define SKEIN_ERROR {id}_error\n{code}"), links), flags, out);
    let h = out.with_file_name(format!("{short}.h"));
    std::fs::write(&h, header).unwrap_or_else(|e| fail(format!("cannot write {}: {e}", h.display())));
}
/// Puts the program where it was asked for, in one step, also while an older one is running.
fn build(code: (String, Links), flags: Flags, out: &Path) {
    let dir = private_dir();
    let exe = make(code, flags, &dir);
    let new = out.with_file_name(format!(".{}.{}", out.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let done = std::fs::copy(&exe, &new).and_then(|_| std::fs::rename(&new, out));
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = done {
        let _ = std::fs::remove_file(&new);
        fail(format!("cannot write {}: {e}", out.display()));
    }
}
/// The command that runs a program. Its file is open, so it can be removed meanwhile.
fn command(code: (String, Links), flags: Flags, name: &str) -> (Command, std::fs::File) {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    let dir = private_dir();
    let open = std::fs::File::open(make(code, flags, &dir));
    let _ = std::fs::remove_dir_all(&dir);
    let open = open.unwrap_or_else(|e| fail(e));
    let mut c = Command::new(format!("/proc/self/fd/{}", open.as_raw_fd()));
    c.arg0(name);
    (c, open)
}
fn compile((code, links): (String, Links), flags: &[String], out: &Path) {
    let dir = private_dir();
    let c = dir.join("program.c");
    let result = std::fs::write(&c, code).map_err(|e| e.to_string()).and_then(|_| {
        // The files in C are compiled like any others: nothing in them has to know about processes.
        let mut objects = Vec::new();
        for (i, f) in links.files.iter().enumerate() {
            let object = dir.join(format!("{i}.o"));
            let o = cc().args(["-O2", "-fPIC", "-pthread", "-c"]).arg(f).arg("-o").arg(&object).output().map_err(|e| format!("cannot start the C compiler: {e}"))?;
            eprint!("{}", String::from_utf8_lossy(&o.stderr));
            if !o.status.success() {
                return Err(format!("cannot compile {}", f.display()));
            }
            objects.push(object);
        }
        // Functions that need too much stack for a small one only show once they are compiled, so that is told to
        // the compiler the next time around.
        let mut far = std::collections::BTreeSet::new();
        for round in 0.. {
            let mut cc = cc();
            cc.args(flags);
            if round == 5 {
                cc.arg("-DFAR_ALL=true");
            }
            cc.args(far.iter().map(|f| format!("-DFAR_{f}")));
            let o = cc.arg(&c).arg("-o").arg(out).args(&objects).args(links.libs.iter().map(|l| format!("-l{l}"))).arg("-lm").output().map_err(|e| format!("cannot start the C compiler: {e}"))?;
            let text = String::from_utf8_lossy(&o.stderr);
            if !o.status.success() {
                if let Some(l) = links.libs.iter().find(|l| text.contains(&format!("cannot find -l{l}:")) || text.contains(&format!("cannot find -l{l}\n"))) {
                    return Err(format!("there is no library `{l}` here: the package that has it for developers may be missing (such as lib{l}-dev)"));
                }
                if let Some((_, rest)) = text.split_once("undefined reference to `") {
                    let name = rest.split('\'').next().unwrap_or("");
                    return Err(format!("there is no C function `{name}` in what `extern` names"));
                }
                return Err(format!("bug in skein: the C compiler (gcc 11 or later is needed) refused its output\n{text}"));
            }
            let mut name = "";
            let mut more = false;
            for l in text.lines() {
                if let Some((_, n)) = l.split_once("In function '") {
                    name = n.trim_end_matches("':");
                }
                let Some((_, size)) = l.split_once("the frame size of ") else { continue };
                if size.split(' ').next().and_then(|n| n.parse().ok()).is_none_or(|n: u32| n > 16384) {
                    return Err(format!("a function needs too much stack: {name}"));
                }
                if let Some(f) = name.strip_suffix("$body") {
                    debug_assert!(far.contains(f));
                } else {
                    more |= far.insert(name.to_string());
                }
            }
            if !more || round == 5 {
                break;
            }
        }
        Ok(())
    });
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = result {
        fail(e)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut flags = Flags::default();
    while let ["run" | "build" | "test" | "lib", flag, ..] = args[..] {
        match flag {
            "--dev" => flags.dev = true,
            "--symbols" => flags.symbols = true,
            "--native" => flags.native = true,
            f if f.starts_with('-') => fail(format!("there is no flag `{f}`")),
            _ => break,
        }
        args.remove(1);
    }
    match args[..] {
        ["fmt", "-"] => {
            let text = std::io::read_to_string(std::io::stdin()).unwrap_or_else(|e| fail(e));
            print!("{}", formatted("<input>", &text));
        }
        ["fmt", "--check", ref files @ ..] if !files.is_empty() => {
            let bad: Vec<_> = files.iter().filter(|f| read_file(f) != formatted(f, &read_file(f))).collect();
            bad.iter().for_each(|f| eprintln!("{f} is not formatted"));
            exit(!bad.is_empty() as i32)
        }
        ["fmt", ref files @ ..] if !files.is_empty() => {
            for f in files {
                let old = read_file(f);
                let new = formatted(f, &old);
                if new != old {
                    std::fs::write(f, new).unwrap_or_else(|e| fail(format!("cannot write {f}: {e}")));
                    println!("{f}");
                }
            }
        }
        ["add", url] => add_package(url),
        ["check", file] => {
            to_c(file, Tests::Check);
        }
        ["c", file] => println!("{}", to_c(file, Tests::Skip).0),
        ["build", file] => build(to_c(file, Tests::Skip), flags, &Path::new(file).with_extension("")),
        ["build", file, "-o", out] => build(to_c(file, Tests::Skip), flags, Path::new(out)),
        ["lib", file] => {
            let p = Path::new(file);
            library(file, flags, &p.with_file_name(format!("lib{}.so", p.file_stem().unwrap_or_default().to_string_lossy())));
        }
        ["lib", file, "-o", out] => library(file, flags, Path::new(out)),
        ["run", file, ref rest @ ..] => {
            // Become the program, so that signals and Ctrl-C reach it.
            use std::os::unix::process::CommandExt;
            let (mut c, _open) = command(to_c(file, Tests::Skip), flags, file);
            fail(c.args(rest).exec())
        }
        ["test", ref files @ ..] if !files.is_empty() => {
            let mut good = true;
            for f in files {
                if files.len() > 1 {
                    println!("{f}");
                }
                let (mut c, _open) = command(to_c(f, Tests::Run), flags, f);
                good &= c.status().unwrap_or_else(|e| fail(e)).success();
            }
            exit(!good as i32)
        }
        ["new", dir] => new_project(Path::new(dir)),
        ["version" | "--version" | "-V"] => println!("skein {}", env!("CARGO_PKG_VERSION")),
        ["help" | "--help" | "-h"] => println!("{HELP}"),
        _ => {
            eprintln!("{HELP}");
            exit(2)
        }
    }
}
