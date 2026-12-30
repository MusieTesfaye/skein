# The design of Skein

Status: version 0.5. All of this works today, except for what is under "What is missing".

**Goal:** PHP's syntax, compiled to native code, with memory safety that needs no annotations, and
Erlang's processes.

## The idea everything rests on

**Values are never shared.** PHP arrays already work like this: `$b = $a` gives you a copy. Here structs
and enums do too, and so do messages between processes. Four things follow from it:

- There are no data races, since no two processes can reach the same memory.
- There are no reference cycles, so reference counting frees everything and no garbage collector is needed.
- There are no lifetimes to write, because a program cannot keep a reference. A function can be given a variable to change, as in
  `add(&$n)`, but only for the time of the call.
- A crash cannot leave another process with half-changed data.

Copies are cheap. Data is only copied when it is changed while something else still uses it, and otherwise
it is changed in place.

## Syntax

```php
struct User {
    string $name;
    ?string $email;

    function label(): string { return "{$this->name} <" . ($this->email ?? "none") . ">"; }
}

enum Shape {
    case Circle(float $radius);
    case Rect(float $width, float $height);
}

function area(Shape $s): float {
    return match ($s) {
        Circle($r)   => 3.14159 * $r * $r,
        Rect($w, $h) => $w * $h,
    };
}

function main() {
    $user = new User(name: "Sara", email: null);
    $other = $user with { email: "sara@example.com" };
    array<string, int> $ages = ["Sara" => 30];
    $ages["Ali"] = 25;
    foreach ($ages as $name => $age) { echo "$name is $age\n"; }
}
```

### Differences from PHP

| PHP | Here |
|---|---|
| `<?php`, code anywhere | Only code, and it starts in `function main()` |
| Objects are shared handles | `struct`: copied like an array, no inheritance, but interfaces |
| `array` holds anything | `array<int>`, or `array<string, int>` with keys |
| `"5" + 1` is 6 | Compile error |
| `==` converts types | Compares the same type only, and by content, so `===` means the same |
| `sort($a)` changes `$a` | `$a = sort($a)`: a function only changes what is given to it with `&` |
| Exceptions | `Result<T, E>` and `?T` for failures you expect, a crash for bugs |
| Missing key gives a warning and null | Crash, or a default with `$m["k"] ?? 0` |
| Overflow turns into a float | Crash |
| Variables live in the whole function | Until the end of the block they were first set in |
| `&$references` | Only for parameters, `function add(int &$x)`, and also written in the call: `add(&$n)` |
| Globals | None |

`7 / 2` is `3.5`, as in PHP. `intdiv(7, 2)` is `3`.

`??` only covers the last index: in `$m["a"]["b"] ?? 0` a missing `"a"` still crashes.

### Shorter ways to write things

```php
echo $user?->address?->city ?? "unknown";       // null as soon as one of them is null
echo $s[0], $s[-1], $s[99] ?? "";               // characters of a string, the last one, one that may not be there
box(width: 3, open: true);                      // arguments by name, in any order
[$low, $high] = range_of($numbers);             // take a struct or an array apart
[$a[$i], $a[$j]] = [$a[$j], $a[$i]];            // swap
["name" => $name] = $row;                       // by key
foreach ($pairs as [$x, [_, $y]]) { ... }       // `_`, or nothing, skips one
```

- `?->`: if what is before it is null, nothing after it is worked out, arguments included. The result can be null, so it
  mostly comes with `??`. It is an error where the value cannot be null.
- `$s[$i]` is a string of one **byte**, and needs no memory. A place that is not there is a crash, also with a negative
  number. Strings cannot be changed in place.
- Names of arguments work for functions, methods, `spawn`, enum cases and `new`, not for built-in functions or for
  functions in a variable. Arguments are worked out in the order in which they are written.
- Structs are taken apart in the order of their fields and need a place for each, so this is also how a function returns
  several values: declare a small struct. An array needs at least as many values as there are places, or it is a crash.
  All values on the right are there before the first one is assigned.

## Types

Everything is checked before the program is built. Types are written on functions, fields and empty arrays,
and worked out elsewhere.

- `int` (64 bits), `float`, `bool`, `string` (bytes), `array<T>`, `array<K, V>`, `?T`, `Pid<T>`, structs, enums, interfaces,
  functions such as `fn(int): string`
- Only `?T` can be null, and it has to be checked first. After `if ($x != null)` it counts as `T`.
- `match` on an enum has to handle every case.

### Numbers of other sizes

```php
struct Pixel { u8 $r; u8 $g; u8 $b; }           // three bytes

array<u8> $bytes = str_to_bytes("hello");       // one byte for each
$bytes[0] -= 32;                                // "Hello": a result that does not fit is a crash

u32 $hash = 2166136261;
foreach ($bytes as $b) { $hash = ($hash ^ $b) *% 16777619; }
```

- `u8`, `u16`, `u32`, `u64`, `i8`, `i16`, `i32` and `f32` are for storing numbers. `i64` and `f64` are other names for `int` and `float`.
- They are calculated with as `int` and `float`, so `$bytes[0] + 300` is fine. Putting a number where it does not fit is a
  crash, and a compile error if it is written out: `u8 $x = 256`. An `f32` is rounded.
- `$n = $bytes[0]` makes an `int`: a variable is only small if you write its type. `array_sum()` gives an `int` as well.
- `u64` is the exception, since an `int` does not hold all of it. With one on either side the result is a `u64`, and a
  negative number there is a crash. Comparing it with an `int` is always right.
- `+%`, `-%` and `*%` wrap in place of crashing, at the size of what the result is put into, or else of the larger side.
- `wrap_u8($n)` up to `wrap_u64()`, `wrap_i8()` up to `wrap_i32()`, and `wrap_int()` keep the lowest bits of a number.
- `<<` on a small number gives an `int`, so that `$bytes[0] << 8 | $bytes[1]` loses nothing.
- Array keys are still `int` or `string`. An `array<int>` is not an `array<u8>`: `array_map(fn($n): u8 { return $n; }, $list)`.

### Methods

```php
enum Suit {
    case Hearts;
    case Spades;
    static function parse(string $s): ?self { return match ($s) { "h" => self::Hearts, "s" => self::Spades, default => null }; }
    function label(): string { return match ($this) { Hearts => "H", Spades => "S" }; }
}
echo Suit::parse("h")?->label() ?? "?";
```

Structs and enums have methods. A `static` one belongs to the type and has no `$this`: it is called as `Suit::parse()`, or
`self::parse()` inside. It can be `private`, spawned, and used as a value with `Suit::parse(...)`. There are no static
variables, since processes share nothing. Names tell the two uses of `::` apart: cases start with a capital, methods do not.

### Functions as values, and generics

```php
struct Pair<A, B> { A $a; B $b; }

function pairs<A, B>(array<A> $x, array<B> $y): array<Pair<A, B>> {
    return array_map(fn($i) => new Pair(a: $x[$i], b: $y[$i]), range(0, min(count($x), count($y)) - 1));
}
```

- `fn($x) => $x + $n` takes a copy of `$n` along, so it can be sent to another process like any other value.
  `fn(int $x): int { ... }` has a block, and `trim(...)` makes a value of a function.
- Each use of a generic function is compiled for its own types, so it costs nothing at run time.
- A function that is given a `fn` where it is called is compiled for that one, so the C compiler can put it into the loop.
- `$a < $b` needs no bound such as `T: Comparable`. Whether `$a < $b` is possible is checked for each use.

### Failures

```php
function port(Files $files): Result<int, string> {
    $text = try $files->read("port.txt");
    return ok_or(parse_int(trim($text)), "port.txt is not a number");
}
```

`try` gives the value, or returns the error from the function. It works on `?T` as well. As it can return, it has to
come first: `$x = try ...;`, `return try ...;` or `try ...;`. `unwrap()` crashes on an error instead.

### Tests

```php
test "a new counter starts at one" {
    $p = spawn counter(0);
    assert(ask($p, fn($to) => Msg::Get($to)) == 1);
}
```

`skein test file.skein` runs these blocks, each in a process of its own, so a crash is a failed test and the others go on.
One that takes longer than a minute is stopped. They can use what is private in their file. `skein run` and `skein build`
leave them out, `skein check` looks at them too. `exit(3)` ends a program, with 3 for whoever started it.

### Interfaces

```php
interface Shape {
    function area(): float;
    function describe(): string { return "a shape of " . $this->area(); }
}
struct Square implements Shape {
    float $side;
    function area(): float { return $this->side * $this->side; }
}

function total<T: Shape>(array<T> $all): float {
    $sum = 0.0;
    foreach ($all as $s) { $sum += $s->area(); }
    return $sum;
}

function main() {
    echo total([new Square(2.0), new Square(3.0)]), "\n";
    array<Shape> $mixed = [new Square(1.0)];
    foreach ($mixed as $s) { echo $s->describe(), "\n"; }
}
```

- A struct says which interfaces it has with `implements A, B`, and the compiler checks that the methods are there with
  the same types. A method with a body in the interface is there for all of them, unless a struct has its own.
- `interface B extends A, C` takes over what they have. Interfaces can have type parameters: `Source<T>`.
- `<T: Shape & Named>` asks for interfaces. If all type parameters have some, the code is checked where it is written, so
  it can only use what they promise. A type parameter without any is checked for each type that it is used with.
- `self` is the struct itself, as in `function before(self $other): bool`. Such an interface can only be used in
  `<T: ...>`, since two values behind it could be different structs.
- With `<T: Shape>` a call is as fast as any other. A `Shape` as a type can hold any struct that has it, which takes a
  block of memory for each value and a jump for each call: 1.9 s in place of 1.4 s for 200 million short calls. It can be
  sent to other processes like everything else.
- Structs and enums can implement interfaces. There is no way back from a `Shape` to the struct or enum (`instanceof`): use an enum
  when the cases are known. Values behind an interface cannot be compared with `==`.

## Memory

| | |
|---|---|
| While a process runs | Reference counts, without atomics since nothing is shared |
| Values nested very deep | Freed without recursion once the stack is used up, so any depth is fine |
| When it ends or crashes | Its whole heap is released at once, an idea shared with Goose |
| Array index, integer overflow, division by zero, recursion depth | Checked at run time, always |

These rules are for programs. The compiler and the runtime (written in C) still have to be right themselves:
they are new, have only been tested here, and have had no outside review.

**Small structs are not blocks of memory.** One of up to 64 bytes that holds only numbers, `bool`, `Pid`, or other such
structs is a plain value in C. It is never counted, and an array has them one after another: an `array<Pixel>` needs 3
bytes for each. No program can tell the difference, because values are never shared. Larger structs, and those with a string or an
array in them, are a pointer to a counted block.

## Processes

```php
enum Msg { case Add(int $by); case Get(Reply<int> $to); }

function counter(int $n) receives Msg {
    while (true) {
        receive {
            Add($by)   => { $n += $by; }
            Get($to)   => { reply($to, $n); }
        }
    }
}

function main() {
    $pid = spawn counter(0);
    send($pid, Msg::Add(5));
    echo ask($pid, fn($to) => Msg::Get($to)) ?? 0, "\n";
}
```

- `receives Msg` makes the mailbox typed: sending anything else is a compile error. Erlang and Elixir check this
  at run time, if at all.
- `spawn f(...)` gives a `Pid`. `self()`, `send()` and `receive { ... after ms => ... }` work as in Erlang.
- `ask()` sends a question and waits for the reply. It gives null if none comes in time, 5 seconds if you do not say.
- `receives Msg max 100` limits the mailbox: whoever sends more has to wait until there is room.
- `monitor($pid, $message)` sends *you* `$message` when that process ends. `link($pid)` lets a crash of either end the
  other. `kill($pid)` ends a process, also one that never waits.
- `spawn supervisor([fn() => start()], 10, 5000)` starts its children, starts each again when it ends, and gives up
  after more than 10 restarts in 5 seconds.
- A crash ends only its own process. A crash in `main` ends the program.
- Every core has a queue of processes. One more thread watches them: a process that keeps a core for a millisecond while
  others wait loses its turn at its next call or loop round.
- A core only shares its queue when it asks for help: after 64 processes in a row with more to come, before output that
  may block, or when that thread sees it stuck. Most processes do so little that moving them to another core costs more
  than running them.
- A process starts with a stack of 2 KB. One that needs more gets a large one, of 1 MB of address space, on the way.
- Messages are taken in the order they came. Erlang can pick one from the middle, this cannot.
- Without `max` a mailbox has no limit, so a slow receiver can use up memory.

### async and await

```php
function size_of(string $text): int { return strlen($text); }

function main() {
    $a = async size_of("first");
    $b = async size_of("second one");
    echo await $a + await $b, "\n";
    $slow = async size_of("third");
    echo $slow->wait(100) ?? -1, "\n";
}
```

- `async f($x)` starts `f` in a process of its own and gives a `Future`. `await` waits for its result. Any function can use both:
  there are no functions of another kind that only others of that kind can call.
- The whole expression after `async` is worked out in the new process, with copies of the variables in it. `async(fn() => ...)` does
  the same for more than a call.
- `$future->wait($ms)` gives null if the time is over, and it can be waited for again. `->done()` only looks, `->cancel()` ends it,
  and `await_all($futures)` gives all results in their order.
- This follows `Task` of Elixir. Only the process that called `async` can wait, and each result is taken once. If the function
  crashes, so does `await`. What still runs when that process ends is ended too.
- A result that nobody takes stays in memory until the process that started it ends. Use `spawn` for what has no result.

### One job on all cores

```php
function is_prime(int $n): bool {
    for ($i = 2; $i * $i <= $n; $i++) { if ($n % $i == 0) { return false; } }
    return $n > 1;
}

function main() {
    $found = parallel_map(range(0, 99999), fn($n) => is_prime($n));
    echo count(array_filter($found, fn($yes) => $yes)), " with ", cores(), " cores\n";
}
```

- With `range($a, $b)` as the list there is no array: the numbers are counted. `parallel_range($a, $b, $f)` is the same.
- `parallel_map($list, $f)` gives the same as `array_map($f, $list)`, in the same order.
- It starts at most one process per core. They take parts of the list until none is left, so uneven work spreads out.
- They read the list where it is, and write numbers and small structs right into the result. Texts, arrays and other
  structs are copied, so for those `$f` should do more than a little work.
- `$f` gets copies of the variables that it uses. So nothing is shared that can change, and there are no data races.
- A crash in `$f` is a crash of the process that called. If that one is killed, its parts are stopped first.

## Several files, namespaces and private names

`import "lib/math.skein";` looks next to the file it is in, and then in `packages/`. `skein add <git url>` puts a package
there, and notes its version in `packages.txt`.

```php
// packages/geo/geo.skein
namespace Geo;

struct Stack<T> {
    private array<T> $items;
    function top(): ?T { return array_last($this->items); }
}
function stack<T>(array<T> $items): Stack<T> { return new Stack(items: check($items)); }
private function check<T>(array<T> $items): array<T> { return $items; }

// main.skein
import "geo/geo.skein";
use Geo\{Stack, stack as pile};

function main() { echo pile([1, 2])->top() ?? 0, " ", Geo\stack([3])->top() ?? 0, "\n"; }
```

- `namespace` comes first in a file and counts for all of it. Several files can have the same one.
- `use` gives a function, struct, enum, constant or namespace a short name in this file. It does not read a file, which
  `import` does.
- A name on its own is looked for in `use`, then in this namespace, then in the standard library. `\area()` is the one that
  has no namespace, and `\count()` the one that is built in.
- `private` before a function, struct, enum, constant, field or method keeps it to the namespace and the ones inside of
  it (`Geo\Inner` can use what is private in `Geo`). Everything else is public. In a file without a namespace, `private`
  is for that file. A struct with private fields can only be made with `new` in there, so its functions decide what is in
  it. PHP allows only the methods of the same class.
- The first part of a namespace belongs to one package. A program cannot say `namespace Geo;` to get at what is private.
- Without a namespace all names are shared, so two such files cannot have a function with the same name. A program can
  have a function named like one in the standard library, which then keeps using its own.

## Calling C

```php
extern "sqlite3", "more.c" {
    type Db free sqlite3_close_v2;
    function db_open(string $path): ?Db;
    function changes(Db $db): i32 = "sqlite3_changes";
}
```

- After `extern` come libraries (`"sqlite3"` is linked with `-lsqlite3`) and files in C, which are next to this one and are
  compiled with the program. The C library itself is `"c"`. `= "..."` is there when the name in C is another one.
- Numbers have the size that they have in C: `i8` to `i64`, `u8` to `u64`, `f32` and `f64`. Here they are an `int` or a
  `float`. A number that does not fit is a crash and not another number.
- `string` is a `const char *`. One with a zero byte in it is a crash, since it would end there for C. `bytes` is the same
  without that check, for functions that also get the length. A string that C returns is copied and not freed.
- `?` says that a pointer can be NULL. If C returns NULL without it, the process crashes at once.
- `type Db free f;` is a pointer that this language does not look into. `f` is called when nothing uses it anymore, and also
  when its process ends, crashes or is killed. So each function that returns a `Db` has to return one that is new, and
  `f` should not be declared as a function as well. Only what is still open when the whole program ends is not freed.
- Such a pointer stays in its process: sending it to another is an error.
- What has output parameters, structs or a variable number of arguments, such as `printf`, needs a few lines in
  a `.c` file.

**C is outside of what this language can promise.** A mistake in it, or a wrong declaration, can break the whole program
and not only one process, and it needs no `System` to reach files and the network. So a package with `extern` is refused
until the program itself says `import "sqlite/sqlite.skein" with extern;`. That also counts for packages that others use.
Keep the C functions `private` in a namespace, and give out a struct with safe methods.

Processes call C at the same time and from different threads, and one process can be on another thread after it waited. A
call keeps a processor busy until it returns, and cannot be interrupted.

### Functions that C calls

A function can be given to C for the time of one call:

```php
extern "sort.c" {
    function sort_with(int $n, fn(i32, i32): i32 $compare): i32;
}
```

- C gets a pointer to a function and a `void *` that it has to pass on, as `skein c` shows. Any function works, also one
  that uses variables around it.
- C must not keep it. Calling it after the call has ended stops the program with a message.
- It cannot wait: `receive`, `sleep_ms()` and `ask()` in it are a crash of the process.

### Libraries for C

```php
export function greet(string $name): string { return "hello $name"; }
```

- `skein lib greet.skein` makes `libgreet.so` and `greet.h`, for C and everything that can call C. It has no `main()`.
- Parameters and results are numbers, `bool`, `string` and `?string`. C has to `free()` a text that it gets.
- A first parameter `System $sys` is not visible in C, and has all permissions.
- Each call from a thread of C runs in a process of its own, and all threads can call at once. One costs about 14 µs, so give it more than a
  tiny piece of work.
- If it crashes, C gets 0 or NULL, and `greet_error()` says why. It gives NULL if the last call of this thread was fine.
- C code that is called from here, and there waits for other threads that call exported functions, can wait forever if all cores
  do that at once.

## How it is compiled

```
source -> tokens -> syntax tree -> type check + C code -> cc -O2 -> native program
```

The compiler is written in Skein, in `compiler/`. The first one was written in Rust and is still in `src/`. It writes C because C compilers optimise well and exist everywhere.
The runtime is about 2,400 lines of C that go into each program. Needs Linux on x86-64 and GCC.

- **Nothing is compiled twice.** A program that was built is kept in `~/.cache/skein` under a hash of its C code, the flags
  and the C compiler. Starting it again takes 0.02 s, and a change to a comment builds nothing. The directory
  holds 256 MB and then loses what was not used for the longest time. `SKEIN_CACHE` puts it somewhere else, or turns it `off`.
  Programs that use C files or libraries are always built, since those can change without a trace.
- **Large programs are split up**, after they were optimised as a whole, and use all cores (`SKEIN_JOBS` says how many).
- `--dev` optimises less, for a shorter wait.

| `examples/web.skein` | before 1.0 | 1.0 |
|---|---|---|
| Build | 7.2 s | 4.1 s |
| Build with `--dev` | | 1.7 s |
| Build or run again without a change | 7.2 s | 0.02 s |
| Size of the program | 191 KB | 170 KB |

The cache by content, the quick builds and the tests in the language are ideas from
[Blood](https://github.com/anomalyco/blood). Its ownership rules, with `mut` and `move` at each call, are not used here:
values that are never shared give the same safety without anything to write.

## Security

Works today: the checks above, no type juggling, and array keys hashed with a random secret so that input cannot
be made to collide: SipHash-1-3 for text, and for numbers two long multiplications with the secret, which is shorter and
less well studied.

**Permissions.** Only `main` can receive a `System`, and it decides what it passes on. A function or package that was
not given a permission cannot make one, so it cannot reach files or the network:

```php
import "std:http";

function main(System $sys) {
    $pages = $sys->files()->within("public")->readonly();
    $server = unwrap($sys->net()->listen("127.0.0.1", 8080));
    http_serve($server, fn($r) => match ($pages->read(ltrim($r->path, "/"))) {
        Ok($text) => http_html($text),
        Err($e)   => http_text("not found", 404),
    });
}
```

`System` has more:

```php
function main(System $sys) {
    $git = $sys->programs()->only(["git"]);
    match ($git->run("git", ["--version"], timeout_ms: 5000)) {
        Ok($ran) => { echo $ran->code, " ", $ran->out; }
        Err($e)  => { error_log("git: $e"); }
    }
    $file = unwrap($sys->files()->within("/tmp")->edit("skein-example.bin"));
    unwrap($file->write_at(4096, "data"));
    echo unwrap($file->read_at(4096, 4)), "\n";
}
```

- A program is started with a list of arguments, never through a shell, so nothing in them is a command. It is killed when
  its time is over or the process that waits for it ends.
- A started program is not held by the permissions here: it can do what the user can.
- `$sys->wait_signal(["INT", "TERM"])` waits for a signal, so that a server can end in order.
- `error_log()` and `error_write()` write to stderr, and need no permission, like `echo`.

- `within()` is enforced by the kernel (`openat2`): neither `..` nor a link leads out.
- `$net->only(["example.com:80"])` allows those connections only.
- These permissions stop honest mistakes and packages written in this language. They are not a sandbox against
  someone who finds a bug in the compiler.
- The web server refuses requests that two servers could read differently, limits their size, and gives each
  connection its own process.

## What is missing

- **Platforms other than Linux on x86-64.** The runtime switches stacks in x86-64 assembly and uses calls that only Linux has. There was no
  such machine to test a version on, so there is none.
- **HTTPS**, for servers and for requests. Put a server such as nginx in front.
- JSON, databases, dates and regular expressions. A package can use a C library for those.
- Sending and comparing values uses the stack for what is nested in them, so doing that with a list of some 100,000 structs
  that each hold the next can end the process with "too much recursion". Use an array. Freeing has no such limit.
- `skein fmt` sets indentation and empty lines, not the spaces within a line.
- Reading a file keeps a core busy for as long as the disk takes.
- An outside review, and use in real programs.

## Measurements

Version 0.5.0 on one laptop (Celeron N4120, 4 cores), best of 4 runs, taking turns, with `bench/compare.py`. Rust is built with
`opt-level = 3`, `lto = "fat"`, one codegen unit and `panic = "abort"`, and uses Tokio 1.55 for processes. The memory is all
that the program used at most. Small benchmarks like these say little about real programs, and other computers give other numbers.

| | Skein | Rust | Go 1.22 |
|---|---|---|---|
| Start 100,000 processes that stay alive, and pass a message through all | 247 ms, 263 MB | **194 ms**, **39 MB** | 453 ms, 266 MB |
| Start 300,000 short processes, 100 at a time | **150 ms**, **2 MB** | 423 ms, 2 MB | 255 ms, 7 MB |
| 1,000,000 round trips between two processes | **294 ms**, 2 MB | 518 ms, 2 MB | 653 ms, **2 MB** |
| `fib(38)` | **227 ms**, 2 MB | 262 ms, 2 MB | 465 ms, **2 MB** |
| Count 3,000,000 words in a map | **385 ms**, **4 MB** | 683 ms, 4 MB | 830 ms, 6 MB |
| Sort 2,000,000 numbers | 141 ms, 20 MB | **139 ms**, **17 MB** | 412 ms, 50 MB |
| Primes up to 20 million | **383 ms**, 24 MB | 394 ms, **21 MB** | 510 ms, 51 MB |
| Physics with 5 bodies, 2,000,000 steps | 454 ms, 2 MB | **335 ms**, 2 MB | 386 ms, **2 MB** |
| Make and count trees | **142 ms**, **3 MB** | 330 ms, **3 MB** | 823 ms, 7 MB |
| Build, split and search text | **615 ms**, 20 MB | 946 ms, **17 MB** | 1148 ms, 23 MB |
| Sort 1,000,000 structs by a text, 5 times | **1781 ms**, 144 MB | 2097 ms, **86 MB** | 3792 ms, 97 MB |
| Count 5,000,000 numbers in a map | 666 ms, 13 MB | **572 ms**, **8 MB** | 728 ms, 12 MB |
| Filter, map and sum with functions | **70 ms**, **12 MB** | 84 ms, 14 MB | 258 ms, 28 MB |
| Multiply matrices of 300 by 300, 5 times | **272 ms**, 5 MB | 554 ms, **5 MB** | 820 ms, 6 MB |
| Look at 47 million characters of a text | 171 ms, 12 MB | **154 ms**, **10 MB** | 206 ms, 10 MB |
| Make 3,000,000 structs of two `i32` and add them up | **22 ms**, 28 MB | 33 ms, **25 MB** | 183 ms, 69 MB |
| Hash 10 MB with FNV-1a | **33 ms**, 12 MB | 39 ms, **11 MB** | 43 ms, **11 MB** |
| Change 20,000,000 bytes, 5 times | 64 ms, 24 MB | **61 ms**, **21 MB** | 336 ms, 57 MB |
| Primes below 3,000,000 by division, on 4 cores | **711 ms**, 6 MB | 767 ms, 5 MB | 772 ms, **4 MB** |

Skein does not win everywhere. It is behind Rust in time for physics, for maps with numbers as keys, for starting processes that
all stay alive and for looking at characters, and it is behind Go for physics. It often needs more memory than Rust, and mostly
less than Go.

What is behind these numbers:

- Processes use more memory than Tokio's tasks: each has a stack of 2 KB, where a task only has the variables it needs
  while it waits. In return any function can wait, without `async`.
- Physics is slower: checks for indexes, sharing, turns and division by zero cost about 0.1 s of
  the 0.45, since the loops are very short. Written in C without any checks, it takes 0.34 s, as in Rust.
- `fib` is ahead because the C compiler puts calls inside of each other. Skein checks for overflow here and Rust does not.
  With `overflow-checks = on`, Rust needs 0.43 s.
- Words: both use SipHash-1-3, the default of Rust. A faster hash from a crate would change this, and is weaker against
  keys that were chosen to collide. Skein also remembers the last key, so `$m[$k] = ($m[$k] ?? 0) + 1` looks once.
- Simple loops over arrays are compiled twice. The fast one checks once, before up to 1024 rounds, that all indexes are inside, that
  nothing is shared and that no sum can overflow, and then the C compiler can change many numbers at once. If one of these is
  not certain, the careful one runs, and so a crash comes at the same place. Bytes took 0.26 s without this.
- Primes on 4 cores: with one worker the same program takes 2.2 s. Four take 2.6 times less and not 4, as they also do in Rust and Go.
- Trees: a small block of memory is taken from a list of its process, without a lock.
- Characters: `$s[$i]` is a text of one byte here and a number in the Rust program. With `str_to_bytes($s)` and numbers, this
  program takes 0.16 s as well.
- `sort_by` works out each key once, and sorts keys of up to 7 bytes by their digits.
- Numbers are sorted by their digits, in place if nothing else has the array.
- `sort_by` gives a sorted copy of the structs, where the Rust and Go programs only sort references to them. That is the additional memory.
- Maps keep the order in which keys were added, as in PHP. The table for that is why they need more memory than in Rust, and more time.
- Large blocks are on pages of 2 MB, which is faster and rounds the memory up.

What else makes programs fast:

- Structs of up to 64 bytes that hold only numbers are stored inside of arrays, as in Rust.
- Loops that add up a float for each column, as when matrices are multiplied, work out eight columns at once ("unroll and jam"
  in other compilers). Each sum is added in the same order as before, so the results are the same to the last bit.
- `array_map()` and `array_filter()` around each other, also in `array_sum()`, `count()`, `array_any()` and `array_all()`, are one loop without
  arrays in between, as iterators in Rust are. This is done if their functions are short, such as `fn($x) => $x * 2`. If several of
  them would crash, another one than before can be the first.
- `foreach (range(...) as $i)` counts and makes no array.
- `$s[$i]` that is compared with a text of one byte is compared as a number.
- Sorting numbers needs 0.5 MB of extra memory at most, in place of a second copy of all of them.
- `--native` lets the C compiler use everything that the processor has. Such a program may not run on another computer. Results of
  floats stay the same, since two operations are never joined into one that rounds differently.

How loops over arrays are made fast: when a loop uses an array only through `$a[...]`, `$a[] =` and `count($a)`, nothing
else can change it, so its address, length and whether it is shared are kept in variables of the loop (`compiler/loops.skein`). The same goes for `$a[$i]` in `$a[$i][$k]`, if the loop changes neither `$a` nor `$i`. A struct that was looked up in it is not looked up again until its place or its index may have changed.

The web server was measured with `ab` in an earlier version, 100 connections at a time, which was itself close to its limit: about 42,000
requests per second for both when connections stay open, and 7,500 when each request opens one. Go's server has far more
features. This one used 4 MB, and Go 14 MB.
