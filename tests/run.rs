//! Runs every program in `examples` and `tests` and compares what it does with the comments in it:
//! `// out: text` for a line of output, `// crash: text` for a crash, `// error: text` for a compile error.
//! Programs are built with SKEIN_CHECK, which makes a process that ends with memory left over fail.

use std::path::PathBuf;
use std::process::Command;

fn programs(dir: &str) -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut v: Vec<_> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "skein")).collect();
    v.sort();
    assert!(!v.is_empty());
    v
}
fn notes(src: &str, tag: &str) -> Vec<String> {
    src.lines().filter_map(|l| l.split_once(&format!("// {tag}: ")).map(|(_, t)| t.to_string())).collect()
}

/// The compiler to test: the one that SKEIN_BIN names, or else the one in Rust.
fn bin() -> String {
    std::env::var("SKEIN_BIN").unwrap_or(env!("CARGO_BIN_EXE_skein").into())
}
/// Programs that did not change are not built again, but they always run. One job each, since four run at a time.
fn skein() -> Command {
    let mut c = Command::new("timeout");
    c.args(["60", &bin()]).env("SKEIN_CACHE", concat!(env!("CARGO_TARGET_TMPDIR"), "/cache")).env("SKEIN_JOBS", "1");
    c
}

fn run(dir: &str, f: &PathBuf) -> Option<String> {
    let src = std::fs::read_to_string(f).unwrap();
    let o = skein().arg("run").arg(f).env("SKEIN_CHECK", "1").output().unwrap();
    let (out, errs) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let want = notes(&src, "out");
    let code = if !notes(&src, "error").is_empty() { 2 } else if !notes(&src, "crash").is_empty() { 1 } else { 0 };
    // Only in the message: the line of the program, which is shown below it, has the note too.
    let said = |t: &String| errs.lines().any(|l| l.starts_with("error: ") && l.contains(t.as_str()));
    let told = notes(&src, "error").iter().all(said) && notes(&src, "crash").iter().all(|t| errs.contains(t));
    let same = want.is_empty() && dir == "examples" || out.lines().collect::<Vec<_>>() == want;
    let good = told && same && o.status.code() == Some(code);
    (!good).then(|| format!("{}: {:?}\n--- out\n{out}--- err\n{errs}", f.display(), o.status.code()))
}

/// Four programs at a time, over all tests together.
static ONE_DIR: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn check(dir: &str) {
    let guard = ONE_DIR.lock().unwrap_or_else(|e| e.into_inner());
    let files = programs(dir);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let bad: Vec<String> = std::thread::scope(|s| {
        let work = || {
            let mut bad = Vec::new();
            while let Some(f) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                bad.extend(run(dir, f));
            }
            bad
        };
        let threads: Vec<_> = (0..4).map(|_| s.spawn(work)).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    drop(guard);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn examples() {
    check("examples")
}
#[test]
fn ok() {
    check("tests/ok")
}
#[test]
fn crash() {
    check("tests/crash")
}
#[test]
fn compile_errors() {
    check("tests/err")
}

/// A directory that goes away again.
struct Temp(PathBuf);
impl Temp {
    fn new(name: &str) -> Temp {
        let d = std::env::temp_dir().join(format!("skein-test-{name}-{}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        Temp(d)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn files_and_input() {
    use std::io::Write;
    let d = Temp::new("files");
    std::fs::create_dir(d.0.join("in")).unwrap();
    std::fs::write(d.0.join("secret"), "top").unwrap();
    std::os::unix::fs::symlink("../secret", d.0.join("in/link")).unwrap();
    std::os::unix::fs::symlink("/etc", d.0.join("out")).unwrap();
    let program = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/files.skein");
    let mut c = skein()
        .args(["run", program])
        .arg(&d.0)
        .env("SKEIN_CHECK", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = c.stdin.take().unwrap();
    input.write_all(b"l1\nl2\nlast").unwrap();
    drop(input);
    let o = c.wait_with_output().unwrap();
    let out = "outside of what this permission allows";
    let want = format!(
        "ok()ok()ok(one\ntwo)\n{out}\n{out}\n{out}\nInvalid argument\nIs a directory\nInvalid argument\nNo such file or directory\n{out}\n\
         this permission is only for reading\n{out}\n{out}\n{out}\nInvalid argument\n{out}\n{out}\n\
         ok()truefalsetrue in,out,secret\nok()ok()No such file or directory\n[l1][l2][last]3\n"
    );
    assert_eq!(String::from_utf8_lossy(&o.stdout), want);
    assert!(o.status.success());
    assert_eq!(std::fs::read_to_string(d.0.join("secret")).unwrap(), "top");
}

#[test]
fn command_line() {
    let d = Temp::new("cli");
    let file = |name: &str, text: &str| std::fs::write(d.0.join(name), text).unwrap();
    let does = |args: &[&str], code: i32, out: &str, err: &str| {
        let o = skein().args(args).current_dir(&d.0).env("SKEIN_CACHE", d.0.join("cache")).output().unwrap();
        let (got, errs) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(o.status.code() == Some(code) && got == out && errs.contains(err), "{args:?}: {:?}\n{got}{errs}", o.status.code());
    };
    does(&["new", "app"], 0, "made app\nrun it with: skein run app/main.skein\ntest it with: skein test app/main.skein\n", "");
    does(&["new", "app"], 2, "", "cannot make app");
    does(&["run", "app/main.skein", "Ali"], 0, "Hello, Ali!\n", "");
    does(&["test", "app/main.skein"], 0, "ok    it greets\n\n1 passed, 0 failed\n", "");
    file("t.skein", "namespace A;\nfunction half(int $n): int { return intdiv($n, 0); }\nfunction main() {}\ntest \"it's \\\\ one\" { if (true) { return; } }\ntest \"two\" { assert(half(1) == 0); }\ntest \"three\" { assert(1 > 2); }\n");
    let out = "ok    it's \\ one\nFAIL  two\nFAIL  three\n\n1 passed, 2 failed\n";
    does(&["test", "t.skein"], 1, out, "crashed at t.skein:2: division by zero");
    does(&["test", "--dev", "t.skein"], 1, out, "crashed at t.skein:6: assertion failed");
    does(&["run", "t.skein"], 0, "", "");
    file("bad.skein", "function main() {}\ntest \"x\" { $x = 1 + \"a\"; }\n");
    does(&["run", "bad.skein"], 0, "", "");
    does(&["check", "bad.skein"], 2, "", "bad.skein:2");
    file("exit.skein", "function main() { echo \"a\"; exit(7); }");
    does(&["run", "exit.skein"], 7, "a", "");
    does(&["test", "exit.skein"], 2, "", "there is no `test");
    does(&["run", "--no", "exit.skein"], 2, "", "there is no flag `--no`");
    // Another program under the same name is another program, and one that was built is found again.
    let kept = || std::fs::read_dir(d.0.join("cache")).unwrap().count();
    let before = kept();
    does(&["build", "exit.skein", "-o", "x"], 0, "", "");
    assert_eq!(kept(), before);
    file("exit.skein", "function main() { echo \"b\"; exit(8); }");
    does(&["build", "exit.skein", "-o", "x"], 0, "", "");
    assert_eq!(kept(), before + 1);
    assert_eq!(Command::new(d.0.join("x")).status().unwrap().code(), Some(8));
    does(&["build", "exit.skein", "-o", "no/x"], 2, "", "cannot write no/x");
    // A library, which a program in C uses from several threads.
    file("half.skein", "export function halve(int $n, int $by): int { return intdiv($n, $by); }\nexport function hello(?string $s): string { return \"hello \" . ($s ?? \"you\"); }\n");
    does(&["run", "half.skein"], 2, "", "with `skein lib`");
    does(&["check", "half.skein"], 0, "", "");
    does(&["lib", "half.skein"], 0, "", "");
    does(&["lib", "half.skein", "-o", "libm.so"], 2, "", "is a part of the system");
    does(&["lib", "exit.skein"], 2, "", "there is no `export function`");
    file("use.c", "#include \"half.h\"\n#include <pthread.h>\n#include <string.h>\nstatic void *go(void *a) { for (int i = 1; i < 500; i++) if (halve(i * 6, 3) != i * 2 || half_error()) return a; return halve(1, 0) == 0 && !strcmp(half_error(), \"division by zero\") ? 0 : a; }\nint main(void) { pthread_t t[6]; void *r; int bad = strcmp(hello(0), \"hello you\"); for (int i = 0; i < 6; i++) pthread_create(&t[i], 0, go, &bad); for (int i = 0; i < 6; i++) { pthread_join(t[i], &r); bad |= r != 0; } return bad; }\n");
    assert!(Command::new("cc").args(["use.c", "./libhalf.so", "-pthread", "-o", "use"]).current_dir(&d.0).status().unwrap().success());
    assert!(Command::new("./use").current_dir(&d.0).stderr(std::process::Stdio::null()).status().unwrap().success());
    // A cache that others could write to is not used.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(d.0.join("cache"), std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::read_dir(d.0.join("cache")).unwrap().for_each(|f| std::fs::write(f.unwrap().path(), "").unwrap());
    does(&["run", "exit.skein"], 8, "b", "");
}

fn all_programs() -> Vec<PathBuf> {
    ["std", "examples", "tests/ok", "tests/crash", "bench"].iter().flat_map(|d| programs(d)).collect()
}

#[test]
fn formatter() {
    let d = Temp::new("fmt");
    for f in all_programs() {
        let copy = d.0.join("a.skein");
        std::fs::copy(&f, &copy).unwrap();
        let fmt = |args: &[&str]| Command::new(bin()).arg("fmt").args(args).arg(&copy).output().unwrap().status.success();
        assert!(fmt(&[]), "{}", f.display());
        assert!(fmt(&["--check"]), "{} changes again the second time", f.display());
        let words = |f: &PathBuf| std::fs::read_to_string(f).unwrap().split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(words(&f), words(&copy));
    }
    let messy = "function main() {\necho \"a\n  b\";  \n\n\n\nif (true) {\n$x = 1\n+ 2;\n}\n}";
    std::fs::write(d.0.join("m.skein"), messy).unwrap();
    assert!(Command::new(bin()).arg("fmt").arg(d.0.join("m.skein")).status().unwrap().success());
    let want = "function main() {\n    echo \"a\n  b\";\n\n    if (true) {\n        $x = 1\n            + 2;\n    }\n}\n";
    assert_eq!(std::fs::read_to_string(d.0.join("m.skein")).unwrap(), want);
}

/// Changes programs at random. The compiler has to accept each or say what is wrong with it, and never crash or
/// hang; what it accepts, the C compiler has to accept as well. SKEIN_FUZZ sets the seconds, SKEIN_SEED the start.
#[test]
fn fuzz() {
    let env = |n: &str, or: u64| std::env::var(n).ok().and_then(|v| v.parse().ok()).unwrap_or(or);
    let (seconds, seed) = (env("SKEIN_FUZZ", 5), env("SKEIN_SEED", 1));
    let d = Temp::new("fuzz");
    let texts: Vec<Vec<String>> = all_programs().iter().filter(|f| !f.ends_with("std.skein")).map(|f| pieces(&std::fs::read_to_string(f).unwrap())).collect();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let work = |thread: u64| {
        let mut x = (seed * 4 + thread).wrapping_mul(0x9e3779b97f4a7c15) | 1;
        let mut random = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) as usize % n
        };
        let (file, code) = (d.0.join(format!("{thread}.skein")), d.0.join(format!("{thread}.c")));
        let (mut runs, mut good) = (0, 0);
        while std::time::Instant::now() < end {
            let mut t = texts[random(texts.len())].clone();
            for _ in 0..1 + random(3) {
                let (i, from) = (random(t.len()), &texts[random(texts.len())]);
                match random(5) {
                    0 => drop(t.remove(i)),
                    1 => t.insert(i, from[random(from.len())].clone()),
                    2 => t[i] = from[random(from.len())].clone(),
                    3 => {
                        let j = random(t.len());
                        t.swap(i, j)
                    }
                    _ => {
                        let j = random(t.len());
                        t[i] = t[j].clone()
                    }
                }
                if t.is_empty() {
                    break;
                }
            }
            std::fs::write(&file, t.concat()).unwrap();
            let o = Command::new("timeout").args(["10", &bin(), "c"]).arg(&file).output().unwrap();
            runs += 1;
            let keep = |why: &str, text: &[u8]| -> ! {
                let to = std::env::temp_dir().join("skein-fuzz-found.skein");
                std::fs::copy(&file, &to).unwrap();
                panic!("{why}, see {}\n{}", to.display(), String::from_utf8_lossy(text));
            };
            match o.status.code() {
                Some(0) => {
                    std::fs::write(&code, &o.stdout).unwrap();
                    let cc = Command::new("cc").args(["-std=gnu11", "-fsyntax-only", "-ffixed-r15", "-w"]).arg(&code).output().unwrap();
                    if !cc.status.success() {
                        keep("the C compiler refused it", &cc.stderr);
                    }
                    good += 1;
                }
                Some(2) => {}
                _ => keep("the compiler broke", &o.stderr),
            }
        }
        (runs, good)
    };
    let all: Vec<(u32, u32)> = std::thread::scope(|s| {
        let work = &work;
        let threads: Vec<_> = (0..4).map(|i| s.spawn(move || work(i))).collect();
        threads.into_iter().map(|t| t.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    println!("{} programs, {} of them accepted", all.iter().map(|a| a.0).sum::<u32>(), all.iter().map(|a| a.1).sum::<u32>());
}
/// Words, signs and spaces.
fn pieces(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    for c in text.chars() {
        match out.last_mut() {
            Some(l) if word(c) && l.chars().all(|c| word(c) || c == '$') || c.is_whitespace() && l.chars().all(char::is_whitespace) => l.push(c),
            _ => out.push(c.into()),
        }
    }
    out
}
