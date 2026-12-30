# Skein

PHP-like syntax, native code, memory safety and Erlang-style processes.

```bash
./build.sh install
skein new hello
skein run hello/main.skein
skein test hello/main.skein
```

```
skein run <file> [args]       compile and run
skein build <file> [-o out]   compile to a native program
skein lib <file> [-o out.so]  compile to a library for C, with a header
skein test <files>            run the `test "..." { }` blocks in them
skein check <file>            only look for mistakes
skein fmt [--check] <files>   set the indentation
skein new <directory>         start a project
skein add <git url>           put a package into packages/
```

`run`, `build` and `test` take `--dev`, which compiles faster to a slower program, and `run` and `build` take `--symbols`,
which keeps the names of functions for debuggers.

Needs Linux on x86-64 and GCC, both to build Skein and to compile programs. On Windows it runs in WSL2: see [WINDOWS.md](WINDOWS.md).

The compiler is written in Skein (`compiler/`). `build.sh` starts from a copy of it in C, `boot/skein.c.gz`, which it can also
write again. That takes about a minute.

**What 0.5 means.** The language is complete enough to have its own compiler written in it, and changes from here on are listed
in the changelog. It is not proven in use: nobody outside of this project has reviewed the compiler and its runtime or
relied on them yet, so try it on something small first.

- [CHANGELOG.md](CHANGELOG.md): what is new
- [DESIGN.md](DESIGN.md): the language, how it works, and what is missing
- `std/`: the standard library, written in the language itself. `std.skein` is always there, `std:http` is imported
- `examples/`: programs to start from, one of them a web server
- `editors/vscode/`: colors, mistakes and formatting for VS Code. Link it into `~/.vscode/extensions/`, and set
  `skein.path` to the compiler. Tested against a stand-in for VS Code, not yet in the editor itself
- `tests/check.sh`: runs `examples/` and `tests/` with a check for memory leaks. It needs only GCC and bash
- `cargo test --release`: the same and more, such as 5 seconds of fuzzing, for those who have Rust. `SKEIN_FUZZ=60` makes that a
  minute, `SKEIN_SEED=2` tries other programs, and `SKEIN_BIN=$PWD/skein` tests the compiler in Skein in place of the first
  one, which was written in Rust and is still in `src/`
- `bench/compare.py`: speed and memory next to Rust and Go

## License

[MIT](LICENSE), with an exception: programs that you compile with `skein` do not need to include its licence notice, although
they contain its runtime. They are yours to license as you like.
