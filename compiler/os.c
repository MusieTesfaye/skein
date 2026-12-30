// What the compiler needs from the system and the standard library of Skein does not have.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
static int why;  // the number of the last error

const char *os_error(void) { return strerror(why); }
static bool said(bool ok) { if (!ok) why = errno; return ok; }

const char *os_real(const char *path) {
  static char out[PATH_MAX];
  return said(realpath(path, out)) ? out : NULL;
}
// 0: whether it is a directory, 1: or a file, 2: whose it is, 3: its mode, 4: its size, 5 and 6: when it changed.
int64_t os_stat(const char *path, bool follow, int32_t what) {
  struct stat s;
  if (!said(!(follow ? stat : lstat)(path, &s))) return -1;
  switch (what) {
    case 0: return S_ISDIR(s.st_mode);
    case 1: return S_ISREG(s.st_mode);
    case 2: return s.st_uid;
    case 3: return s.st_mode & 07777;
    case 4: return s.st_size;
    case 5: return s.st_mtim.tv_sec;
    default: return s.st_mtim.tv_nsec;
  }
}
int64_t os_user(void) { return geteuid(); }
int64_t os_pid(void) { return getpid(); }
bool os_make_dir(const char *path) { return said(!mkdir(path, 0700)); }
bool os_touch(const char *path) { return said(!utimensat(AT_FDCWD, path, NULL, 0)); }
bool os_can_run(const char *path) { return said(!chmod(path, 0755)); }
int32_t os_open(const char *path) { int fd = open(path, O_RDONLY | O_CLOEXEC); said(fd >= 0); return fd; }
void os_env(const char *name, const char *value) { if (value) setenv(name, value, 1); else unsetenv(name); }

static char **args;
static int nargs;
void os_arg(const char *arg) {
  args = realloc(args, (nargs + 2) * sizeof *args);
  char *copy = args ? strdup(arg) : NULL;
  if (!copy) abort();
  args[nargs++] = copy;
  args[nargs] = NULL;
}
static void args_done(void) { while (nargs) free(args[--nargs]); }
// Becomes this program, so that signals and Ctrl-C reach it. Only comes back if that is not possible.
void os_exec(const char *path) {
  sigset_t none;
  sigemptyset(&none);
  fflush(stdout);
  signal(SIGPIPE, SIG_DFL);
  pthread_sigmask(SIG_SETMASK, &none, NULL);
  execv(path, args);
  said(false);
}
// Runs a program that uses the same input and output, and gives its code, or -1 if it could not start.
int32_t os_run(const char *path) {
  posix_spawnattr_t a;
  sigset_t none, all;
  pid_t pid;
  int status = 0;
  fflush(stdout);
  sigemptyset(&none);
  sigfillset(&all);
  posix_spawnattr_init(&a);
  posix_spawnattr_setsigmask(&a, &none);
  posix_spawnattr_setsigdefault(&a, &all);
  posix_spawnattr_setflags(&a, POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF);
  int err = posix_spawn(&pid, path, NULL, &a, args, environ);
  posix_spawnattr_destroy(&a);
  args_done();
  if (err) { why = err; return -1; }
  while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
  return WIFSIGNALED(status) ? 128 + WTERMSIG(status) : WEXITSTATUS(status);
}
