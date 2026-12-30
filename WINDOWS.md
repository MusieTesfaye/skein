# Skein on Windows

This is not tested on a Windows computer yet, only on Linux: please run the check below.

Skein is made to run on Windows 10 and 11 through WSL2, the Linux that is a part of Windows. The programs that it makes are Linux
programs: they run in WSL2, and are not `.exe` files. The processor has to be x86-64, not ARM.

## Install

1. Open PowerShell as administrator, run this, and restart when it asks:

   ```
   wsl --install -d Ubuntu
   ```

2. Open **Ubuntu** from the start menu, choose a name and a password, and get a C compiler:

   ```bash
   sudo apt update && sudo apt install -y gcc libc6-dev
   ```

3. Unpack Skein in your Linux home and build it, which takes about a minute. Your Windows files are at `/mnt/c`:

   ```bash
   cd ~ && tar -xzf /mnt/c/Users/YOU/Downloads/skein-0.5.0.tar.gz && cd skein-0.5.0 && ./build.sh install
   ```

4. Try it:

   ```bash
   skein run examples/shapes.skein
   ```

If `skein` is not found, open a new Ubuntu window, or add `~/.local/bin` to your `PATH`.

## Check that all works

```bash
./tests/check.sh
```

It builds and runs every example and test, and writes the result to `check.txt`, together with what computer it ran on.

## Good to know

- A server in WSL2 can be reached from Windows at `http://localhost:PORT`.
- Edit with VS Code and its WSL extension: `code .` in the folder.
- Clone with git inside of WSL2, or with `git config --global core.autocrlf input`, so that `build.sh` keeps its line ends.
