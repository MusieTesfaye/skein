# Changes

## 0.5.0

The first version that is meant for others. What is below had numbers from 1.0.0 to 1.3.0 while it was worked on, and was never
published.

- **The compiler is written in Skein.** It writes the same program as the one in Rust did, and reproduces itself. `./build.sh` builds
  it with nothing but GCC
- `function add(int &$x)`, called as `add(&$n)`: the function can change the variable that it is given. Both sides say so
- `const TEXT = embed("file.txt");` puts a file into the program
- Parameters and variables of `foreach` and `match` that are only read are not counted any more. With that, and
  with less code around calls in programs that start no processes, the C code of the compiler itself became 25% smaller
- Less memory: `$a = sort($a)` needs no copy, maps grow in place, and `sort_by()` needs a quarter less
- `tests/check.sh` tests without Rust, and WINDOWS.md tells how to use Skein in WSL2
- **Fixed, important:** an array, map or text of more than 4 MB that grew in memory that something larger had used before could
  write outside of its memory
- Fixed: a statement that starts with `try $x->f()`, and functions that capture variables named like words of C, such as `$int`

## 1.3.0

- `async f($x)` and `await $future`, with `wait()`, `done()`, `cancel()` and `await_all()`. The new type `Future` belongs to the standard library
- `parallel_range()`, and `parallel_map(range(...), ...)` needs no array for the numbers
- `--native` compiles for the processor of this computer
- Matrices, chains of `array_map()` and `array_filter()`, characters and structs of up to 64 bytes are compiled to faster code. See DESIGN.md
- Less memory: sorting numbers needs no second copy, such chains need no arrays in between, and `foreach (range(...) as $i)` makes none

## 1.2.0

- `parallel_map()` does one job on all cores, and `cores()` says how many there are
- Simple loops over arrays check once for many rounds: changing 20,000,000 bytes 5 times takes 0.06 s in place of 0.26 s
- `skein lib` and `export function`: libraries for C, with a header
- `extern` functions can take functions, which C calls during the call
- `$sys->programs()` starts programs, `$sys->wait_signal()` waits for signals, and `Files::open()` and `edit()` give a `File` to
  read and write at any position
- `error_log()` and `error_write()` write to stderr
- Fixed: timers could be late while one core was in a long call to C and the others slept

## 1.1.0

- Numbers of other sizes: `u8`, `u16`, `u32`, `u64`, `i8`, `i16`, `i32` and `f32`, also in arrays and structs
- `+%`, `-%` and `*%`, which wrap in place of crashing, and `wrap_u8()` to `wrap_int()`
- `str_to_bytes()` and `bytes_to_str()`
- Structs of up to 32 bytes that hold only numbers are stored inside of arrays. 3,000,000 of them: 0.02 s and 30 MB in place of
  0.18 s and 119 MB. Existing programs get this by being compiled again
- `$list == [1, 2]` gives the list on the right the type of the one on the left

## 1.0.0

**Language**

- `?->`, `$s[0]`, arguments by name, `[$a, $b] = ...`, static methods, methods and interfaces for enums
- `test "..." { }` blocks, and `exit()`

**Tools**

- `skein test`, `skein new`, `skein version`, and the flags `--dev` and `--symbols`
- Programs are only built again if something in them changed: 0.02 s in place of 7.2 s for `examples/web.skein`
- Large programs are compiled on all cores: 4.1 s in place of 7.2 s. With `--dev`: 1.7 s
- `skein build` replaces the old program in one step, also while it is running
- Programs are smaller, since they do not hold the names of their functions any more

**Speed** (on the benchmarks in `bench/`)

- Sorting structs by a text: 1.7 s in place of 10.9 s
- Maps with numbers as keys: 0.65 s in place of 1.22 s, with 27% less memory
- `array_map`, `array_filter` and other functions that take a function: 0.15 s in place of 0.26 s
- Looking at each character of a text: 0.68 s in place of 1.56 s
- Nested arrays in loops: 0.83 s in place of 1.03 s

**Different from before**

- `sort_by` calls the function that gives the key once for each item, not once for each comparison
- `exit` cannot be the name of a function any more
