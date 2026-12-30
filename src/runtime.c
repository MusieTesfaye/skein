// The runtime that is compiled into every program: memory, strings, processes and the scheduler.
//
// Every process has its own stack and its own heap, and only ever touches those. What passes between
// processes is a Msg, a flat copy that belongs to no heap. That is why reference counts need no atomics.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/openat2.h>
#include <math.h>
#include <netdb.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <malloc.h>
#include <sys/mman.h>
#ifndef MADV_POPULATE_WRITE
#define MADV_POPULATE_WRITE 23
#endif
#include <sys/random.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#if !defined(__x86_64__) || !defined(__linux__)
#error "only Linux on x86-64 is supported so far"
#endif

// A process starts on a small stack. These lie side by side, so that many share the pages and the page tables
// that the kernel hands out. A call for which it is too small goes to a large stack instead (see rt_far).
#ifndef SMALL_STACK
#define SMALL_STACK 2048
#endif
#define SMALL_RESERVE (SMALL_STACK / 2)  // of that kept free: compiled functions with a larger frame than 512
                                   // bytes always run on the large stack, and libc runs on the worker's stack
#define STACK_SIZE (1024 * 1024)   // of a large stack, as address space; pages are only used once touched
#define STACK_RESERVE (64 * 1024)  // kept free for frames, which are at most 16 KB
#define STACK_KEEP (16 * 1024)     // stays allocated when a process ends
#define STACK_SHALLOW (8 * 1024)   // a process that stays within this has nothing to give back
#ifndef MAX_PROCS
#define MAX_PROCS (1 << 20)
#endif
#define SLOT_BATCH 32
#ifndef FAR_ALL
#define FAR_ALL false              // start every process on a large stack
#endif
#define BACKLOG 64                 // processes run in a row before a worker with more in its queue calls for help
#define SMALL 512
// For what is only called now and then: inside a program it would take registers from the loops around it.
typedef void *__attribute__((may_alias)) Link;  // of free blocks, in memory that held something else
#define NOINLINE __attribute__((noinline))
#define likely(x) __builtin_expect(!!(x), 1)
#define unlikely(x) __builtin_expect(!!(x), 0)

// Tells ThreadSanitizer about the switches between stacks, when a program is built with it.
#ifdef __SANITIZE_THREAD__
#include <sanitizer/tsan_interface.h>
#define FIBER void *fiber;
#define FIBER_TO(f) __tsan_switch_to_fiber(f, 0)
#define FIBER_NEW(p) if (!(p)->fiber) (p)->fiber = __tsan_create_fiber(0)
#define FIBER_SELF(w) (w)->fiber = __tsan_get_current_fiber()
#else
#define FIBER
#define FIBER_TO(f)
#define FIBER_NEW(p)
#define FIBER_SELF(w)
#endif

typedef struct Msg { struct Msg *next; size_t len, cap; char data[]; } Msg;
typedef struct Monitor { struct Monitor *next; uint64_t to; Msg *msg; int what; } Monitor;
enum { END_TELL, END_ALWAYS, END_CRASH, END_HOST, END_PART, END_TASK };  // what to do with `to`: give it a message, end it, or end it after a crash, or tell a thread of C or a parallel_map()
typedef struct Chunk { struct Chunk *next; size_t size; } Chunk;
typedef struct Big { struct Big *next, *prev; size_t mapped, pad; } Big;  // `mapped` is 0 if it came from malloc
typedef struct Worker Worker;
typedef struct Proc Proc;
typedef struct clo clo;

enum { RUNNING, WAITING, SLEEPING, ASKING };
enum { DO_YIELD, DO_WAIT, DO_SLEEP, DO_ASK, DO_EXIT, DO_PANIC };
#define PREEMPT ((char *)UINTPTR_MAX)

struct Proc {
  // Only touched by the worker that runs the process.
  char *stack_limit;  // lowest address before something has to be done, or PREEMPT, which others may set
  char *real_limit;
  uint32_t big;       // number of the large stack plus one, or 0
  bool on_big;
  void *sp;
  Worker *w;
  char *bump, *bump_end;
  void *freelist[SMALL / 16 + 1];
  Chunk *chunks;
  Big *bigs;
  int64_t live;
  Msg *out;    // being written
  Msg *in;     // being read
  Msg *inbox;  // messages that were already taken out of the mailbox
  bool deep;   // used more stack than STACK_SHALLOW
  size_t in_at;
  struct later *later;  // while values wait to be released (see rt_later)
  int action;
  const char *why;  // of a crash
  int64_t why_len;
  int why_line;
  int at;           // where the program last called the standard library
  bool crashed;
  void (*entry)(Proc *);
  const char *name;
  const char *err;  // why the last call to the system failed
  struct Handle *handles;  // pointers from C that have to be freed
  uint32_t socks;   // the first of its sockets plus one, or 0; under own_lock
  FIBER
  Proc *qnext;  // protected by the lock of the queue it is in
  // Protected by `lock`.
  pthread_mutex_t lock;
  uint32_t gen;
  bool alive;
  int state;
  uint64_t wait_id;
  bool timed_out;
  Msg *head, *tail;
  int64_t count, max;  // of messages in the mailbox
  int64_t ask;         // number of the question that waits for an answer
  Msg *answer;
  bool killed;
  Monitor *monitors;
  struct tasks *tasks;  // what it started with `async`
  // Protected by `timer_lock`.
  int64_t deadline;  // set by the process itself before it waits
  int timer_at;  // position in the heap plus one, or 0
};

struct Worker {
  void *sp;
  FIBER
  pthread_mutex_t lock;
  Proc *head, *tail;
  _Atomic int len;
  _Atomic bool help;     // others may take from the queue
  // Only touched by the worker itself: what it can hand out without a lock or a call to malloc.
  struct { void *head; int n; } spare[4];  // blocks of 64, 128, 256 and 512 bytes
  uint32_t slots[SLOT_BATCH * 2];
  int nslots;
  uint32_t bigs[SLOT_BATCH];  // large stacks
  int nbigs;
  Proc *next;    // runs as soon as the current process stops, without going through the queue
  int in_a_row;  // how often `next` was used since the queue got its turn
  bool io_turn;
  bool in_proc;  // running a process, and not the scheduler
  Proc *_Atomic cur;
  _Atomic uint64_t switches;
  int row;       // processes run since the queue was last empty
  struct called *called;  // the functions that C was given and may call now
  struct nest *nest;      // where C is in a call back
} __attribute__((aligned(64)));

static Proc *procs;
static char *stacks, *small_stacks;
static Worker *workers;
static int nworkers;
static Worker *io_worker;  // not a thread: a queue for processes that waited for the network
static __thread Proc *tl_proc;
static __thread Worker *tl_worker;
static bool rt_hosted;  // threads of C can call functions, so all processes waiting does not mean that nothing can happen
static uint64_t hash_seed[2];

// Address space that is filled with zeros when it is touched. With `dense` it is used from the start to the end,
// and past the first part in pages of 2 MB, which makes a large number of processes much cheaper.
static void *rt_reserve(size_t n, bool dense) {
  size_t huge = 2 * 1024 * 1024;
  char *m = mmap(NULL, n + huge, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  if (m == MAP_FAILED) { perror("could not reserve address space"); _exit(1); }
  m = (char *)(((uintptr_t)m + huge - 1) & ~(huge - 1));
  madvise(m, n, MADV_DONTDUMP);  // a core dump would walk through all of it
  if (dense && n > huge) { madvise(m, huge, MADV_NOHUGEPAGE); madvise(m + huge, n - huge, MADV_HUGEPAGE); }
  else madvise(m, n, MADV_NOHUGEPAGE);
  return m;
}
static __attribute__((noreturn, cold)) void rt_oom(void) {
  const char text[] = "out of memory\n";
  if (write(2, text, sizeof text - 1)) {}
  _exit(1);
}

// libc needs more stack than a small one has, so what calls it from a process runs on the worker's own stack,
// which is not in use then. `f` must not switch to another process.
__attribute__((visibility("hidden"))) void rt_call_on(void *stack, void (*f)(void *), void *arg);
__asm__(
    ".text\n.globl rt_call_on\n.hidden rt_call_on\n.type rt_call_on,@function\nrt_call_on:\n"
    "push %rbp\nmov %rsp,%rbp\nmov %rdi,%rsp\nmov %rdx,%rdi\ncall *%rsi\nmov %rbp,%rsp\npop %rbp\nret\n"
    ".size rt_call_on,.-rt_call_on\n");
struct nest { struct nest *prev; void *base; char *limit; uint32_t big; bool on_big, deep; };
static inline void rt_sys(Worker *w, void (*f)(void *), void *arg) {
  void *top = unlikely(w->nest) ? w->nest->base : w->sp;
  if (w->in_proc) rt_call_on((void *)(((uintptr_t)top - 128) & ~(uintptr_t)15), f, arg); else f(arg);
}
static void sys_malloc(void *a) { *(void **)a = malloc(*(size_t *)a); }
static NOINLINE void *rt_malloc(Worker *w, size_t n) {
  union { size_t n; void *m; } a = {n};
  rt_sys(w, sys_malloc, &a);
  if (unlikely(!a.m)) rt_oom();
  return a.m;
}
// Large blocks are mapped by themselves, on large pages, which saves the processor most of the work of looking up
// addresses. They grow without being copied: the kernel moves the pages to another address.
#define HUGE ((size_t)2 << 20)
struct map { void *old; size_t had, n; void *m; };
static void sys_map(void *a) {
  struct map *x = a;
  char *m = mmap(NULL, x->n + HUGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  if (m == MAP_FAILED) rt_oom();
  char *at = (char *)(((uintptr_t)m + HUGE - 1) & ~(HUGE - 1));
  if (at > m) munmap(m, at - m);
  if (at + x->n < m + x->n + HUGE) munmap(at + x->n, m + HUGE - at);
  if (x->old && mremap(x->old, x->had, x->had, MREMAP_MAYMOVE | MREMAP_FIXED, at) == MAP_FAILED) rt_oom();
  madvise(at, x->n, MADV_HUGEPAGE);
  x->m = at;
}
static void sys_unmap(void *a) { struct map *x = a; munmap(x->old, x->had); }
static NOINLINE void rt_release(Worker *w, void *m) { rt_sys(w, free, m); }
static int64_t rt_clock(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000000000LL + t.tv_nsec;
}
static void sys_clock(void *a) { *(int64_t *)a = rt_clock(); }
static int64_t rt_now(Proc *p) { int64_t t; rt_sys(p->w, sys_clock, &t); return t; }

// ---- Small blocks for messages and new heaps, kept by each worker ----

static inline int rt_class(size_t n) { return n <= 64 ? 0 : n <= 128 ? 1 : n <= 256 ? 2 : n <= 512 ? 3 : -1; }
// `n` is 64, 128, 256 or 512, or anything larger.
static inline void *rt_block(Worker *w, size_t n) {
  int c = rt_class(n);
  if (c < 0 || !w->spare[c].head) return rt_malloc(w, n);
  void *b = w->spare[c].head;
  w->spare[c].head = *(Link *)b;
  w->spare[c].n--;
  return b;
}
static inline void rt_unblock(Worker *w, void *b, size_t n) {
  int c = rt_class(n);
  if (c < 0 || w->spare[c].n >= 256) { rt_release(w, b); return; }
  *(Link *)b = w->spare[c].head;
  w->spare[c].head = b;
  w->spare[c].n++;
}
static inline void rt_free_msg(Worker *w, Msg *m) { if (m) rt_unblock(w, m, sizeof(Msg) + m->cap); }

// ---- Switching stacks ----

__attribute__((visibility("hidden"))) void rt_switch(void **save, void *to);
__asm__(
    ".text\n.globl rt_switch\n.hidden rt_switch\n.type rt_switch,@function\nrt_switch:\n"
    "push %rbp\npush %rbx\npush %r12\npush %r13\npush %r14\npush %r15\n"
    "mov %rsp,(%rdi)\nmov %rsi,%rsp\n"
    "pop %r15\npop %r14\npop %r13\npop %r12\npop %rbx\npop %rbp\nret\n"
    ".size rt_switch,.-rt_switch\n");

static void rt_leave_killed(Proc *p);
static bool rt_nested(Proc *p, int action);
static inline void rt_leave(Proc *p, int action) {
  if (unlikely(p->w->nest) && rt_nested(p, action)) return;
  p->action = action;
  FIBER_TO(p->w->fiber);
  rt_switch(&p->sp, p->w->sp);
  if (unlikely(__atomic_load_n(&p->killed, __ATOMIC_ACQUIRE)) && action != DO_EXIT) rt_leave_killed(p);
}
static __attribute__((noinline)) void rt_yield(Proc *p) { rt_leave(p, DO_YIELD); }

// ---- Crashing ----

extern const char *const rt_files[];  // the first is the standard library

static inline uint32_t rt_index(Proc *p) { return (uint32_t)(p - procs); }
static inline uint64_t rt_self(Proc *p) { return (uint64_t)p->gen << 32 | rt_index(p); }

static __attribute__((noreturn, noinline, cold)) void rt_panic(Proc *p, int line, const char *msg, int64_t len) {
  p->why = msg;
  p->why_len = len;
  p->why_line = line;
  rt_leave(p, DO_PANIC);  // the whole heap is dropped, so nothing has to be unwound
  __builtin_unreachable();
}
#define PANIC(p, line, s) rt_panic(p, line, s, sizeof(s) - 1)
// Leaving the process while C is in a call back. A crash gives up the calls of C as well: they are on the stack of the
// worker, below where it goes on. Nothing else may let the worker use that stack.
static void rt_unnest(Proc *p);
static NOINLINE bool rt_nested(Proc *p, int action) {
  if (action != DO_PANIC && action != DO_EXIT && !__atomic_load_n(&p->killed, __ATOMIC_ACQUIRE)) {
    if (action == DO_YIELD) return true;
    PANIC(p, 0, "a function that C called cannot wait for anything");
  }
  rt_unnest(p);
  return false;
}
static void rt_report(Proc *p) {
  fflush(stdout);
  flockfile(stderr);
  fprintf(stderr, "process %u (%s) crashed", rt_index(p), p->name);
  if (p->why_line && !(p->why_line >> 20) && p->at) p->why_line = p->at;
  if (p->why_line >> 20) fprintf(stderr, " at %s:%d", rt_files[p->why_line >> 20], p->why_line & 0xfffff);
  else if (p->why_line) fputs(" in the standard library", stderr);
  fputs(": ", stderr);
  fwrite(p->why, 1, p->why_len, stderr);
  fputc('\n', stderr);
  funlockfile(stderr);
  if (rt_index(p) == 0) _exit(1);
}

// ---- Stacks and taking turns ----
//
// Every function and every loop round compares the stack pointer or PREEMPT with p->stack_limit. That one check
// finds a stack that is full, and also a request from the monitor thread to let another process have its turn.

static inline char *rt_limit(Proc *p) { return __atomic_load_n(&p->stack_limit, __ATOMIC_RELAXED); }
static inline char *rt_big_base(Proc *p) { return stacks + (size_t)(p->big - 1) * STACK_SIZE; }
static void rt_set_limit(Proc *p, char *limit) {
  p->real_limit = limit;
  __atomic_store_n(&p->stack_limit, limit, __ATOMIC_SEQ_CST);
  if (unlikely(__atomic_load_n(&p->killed, __ATOMIC_SEQ_CST))) __atomic_store_n(&p->stack_limit, PREEMPT, __ATOMIC_SEQ_CST);
}
register char *rt_rsp __asm__("rsp");
// Gives others their turn if that was asked for. True if the stack is used up to its limit.
static inline __attribute__((always_inline)) bool rt_full(Proc *p) {
  if (rt_limit(p) == PREEMPT) {
    rt_set_limit(p, p->real_limit);
    rt_yield(p);
  }
  return rt_rsp < p->real_limit;
}
// The limit of the large stack is first set low, to learn whether a process goes deep. Most do not, and then the stack
// can be used again without asking the system to clear it. True if raising it now is enough for `sp`.
static inline bool rt_deeper(Proc *p, char *sp) {
  if (p->deep) return false;
  p->deep = true;
  rt_set_limit(p, rt_big_base(p) + STACK_RESERVE);
  return sp >= p->real_limit;
}
// True if the call has to go to the large stack.
static NOINLINE __attribute__((cold)) bool rt_low(Proc *p) {
  if (!rt_full(p)) return false;
  char *sp = rt_rsp;
  if (!p->on_big) return true;
  if (rt_deeper(p, sp)) return false;
  PANIC(p, 0, "too much recursion");
}
#define RT_LOW(p) (unlikely(rt_rsp < rt_limit(p)) && rt_low(p))
#if defined(__x86_64__) && !defined(__SANITIZE_THREAD__)
#define RT_TICK(p) do { __label__ low, on; \
  __asm__ goto("cmpq $-1, %0\n\tje %l1" : : "m"((p)->stack_limit) : "cc" : low); goto on; \
  low: __attribute__((cold)); rt_low(p); on:; } while (0)
#else
#define RT_TICK(p) do { if (unlikely(rt_limit(p) == PREEMPT)) rt_low(p); } while (0)
#endif
static uint32_t rt_big_stack(Worker *w);
static inline void rt_use_big(Proc *p) {
  if (!p->big) p->big = rt_big_stack(p->w) + 1;
  p->on_big = true;
  p->deep = false;
  rt_set_limit(p, rt_big_base(p) + STACK_SIZE - STACK_SHALLOW);
}
// Runs `f` on the large stack of the process, and comes back.
static NOINLINE void rt_far(Proc *p, void (*f)(void *), void *arg) {
  char *limit = p->real_limit;
  bool deep = p->deep;
  rt_use_big(p);
  p->deep |= deep;
  if (p->deep) rt_set_limit(p, rt_big_base(p) + STACK_RESERVE);
  rt_call_on(rt_big_base(p) + STACK_SIZE, f, arg);
  p->on_big = false;
  rt_set_limit(p, limit);
}
struct far_value { Proc *p; void *f, *v; };
static void far_give(void *a) { struct far_value *x = a; ((void (*)(Proc *, void *))x->f)(x->p, x->v); }
static void far_take(void *a) { struct far_value *x = a; x->v = ((void *(*)(Proc *))x->f)(x->p); }
static NOINLINE void rt_far_give(Proc *p, void *f, void *v) { struct far_value x = {p, f, v}; rt_far(p, far_give, &x); }
static NOINLINE void *rt_far_take(Proc *p, void *f) { struct far_value x = {p, f}; rt_far(p, far_take, &x); return x.v; }
struct far_pair { Proc *p; void *f, *a, *b; bool r; };
static void far_equal(void *a) { struct far_pair *x = a; x->r = ((bool (*)(Proc *, void *, void *))x->f)(x->p, x->a, x->b); }
static NOINLINE bool rt_far_equal(Proc *p, void *f, void *a, void *b) { struct far_pair x = {p, f, a, b}; rt_far(p, far_equal, &x); return x.r; }
#define FAR_EQ(M, a, b) if (RT_LOW(p)) return rt_far_equal(p, eq_##M, a, b);
// Releasing a value releases what is in it, which can be nested without end: a list of a million structs that each hold
// the next. That must not need a stack as deep as that. Where the large stack is used up to its limit, values are not
// released but wait in a list, and the first call that got there takes one after another from it. What is in those also
// comes to this place, and so into the list. The link to the next value is where the count of the value was, which is 0
// by now, with the number of its type in the lower 16 bits. So this needs no memory, and cannot fail.
static void rt_rel_any(Proc *p, int type, void *v);  // rel_... for the type with this number
struct far_release { Proc *p; int type; void *v; };
static void far_release(void *a) { struct far_release *x = a; rt_rel_any(x->p, x->type, x->v); }
struct later { uint64_t list; void *now; };  // `now` is the one that was taken from the list
// At the start of releasing `v`, whose count has reached 0, if the stack may be low. True if that is taken care of.
static NOINLINE __attribute__((cold)) bool rt_later(Proc *p, int type, void *v) {
  struct later *l = p->later;
  if (l && v == l->now) { l->now = NULL; return false; }
  if (!rt_full(p)) return false;
  if (!p->on_big) {
    struct far_release x = {p, type, v};
    *(int64_t *)v = 1;
    rt_far(p, far_release, &x);
    return true;
  }
  if (rt_deeper(p, rt_rsp)) return false;  // faster than the list
  uint64_t this = (uint64_t)(uintptr_t)v << 16 | type;
  if (l) {
    *(uint64_t *)v = l->list;
    l->list = this;
    return true;
  }
  *(uint64_t *)v = 0;
  struct later all = {this, NULL};
  p->later = &all;
  while (all.list) {
    type = all.list & 0xffff;
    v = (void *)(uintptr_t)(all.list >> 16);
    all.list = *(uint64_t *)v;
    *(int64_t *)v = 1;
    all.now = v;
    rt_rel_any(p, type, v);
    all.now = NULL;
  }
  p->later = NULL;
  return true;
}
// At the start of what recurs into a value: to release it (after its count reached 0), to write it and to read it.
#define FAR_REL(M, v) if (unlikely(rt_rsp < rt_limit(p)) && rt_later(p, type_##M, v)) return;
#define FAR_ENC(M, v) if (RT_LOW(p)) { rt_far_give(p, enc_##M, v); return; }
#define FAR_DEC(M) if (RT_LOW(p)) return rt_far_take(p, dec_##M);

// ---- Calls from C ----
//
// C that a process called can call back, which goes on in the same process on another large stack. The part of the worker's
// stack that C is on is kept meanwhile.

struct called { struct called *prev; void (*who)(void *); clo *f; };
__attribute__((visibility("hidden"))) void rt_call_in(void *stack, void (*f)(void *), void *arg, Proc *p);
__asm__(
    ".text\n.globl rt_call_in\n.hidden rt_call_in\n.type rt_call_in,@function\nrt_call_in:\n"
    "push %rbp\nmov %rsp,%rbp\npush %r15\nmov %rcx,%r15\nmov %rdi,%rsp\nmov %rdx,%rdi\ncall *%rsi\n"
    "mov -8(%rbp),%r15\nmov %rbp,%rsp\npop %rbp\nret\n"
    ".size rt_call_in,.-rt_call_in\n");
static __attribute__((noreturn, cold)) void rt_wrong_call(const char *why) {
  fflush(stdout);
  fprintf(stderr, "%s\n", why);
  _exit(1);
}
static clo *rt_called(void (*who)(void *)) {
  if (tl_worker && tl_worker->in_proc) for (struct called *c = tl_worker->called; c; c = c->prev) if (c->who == who) return c->f;
  rt_wrong_call("C called a function after the call that it was given to had ended, or from another thread: use an `export function` for that");
}
static void rt_drop_big(Worker *w, Proc *p);
static NOINLINE void rt_call_back(void (*run)(void *), void *arg) {
  Worker *w = tl_worker;
  Proc *p = tl_proc;
  struct nest n = {w->nest, rt_rsp - 256, p->real_limit, p->big, p->on_big, p->deep};
  struct called *called = w->called;
  w->nest = &n;
  p->big = 0;
  rt_use_big(p);
  rt_call_in(rt_big_base(p) + STACK_SIZE, run, arg, p);
  rt_drop_big(w, p);
  p->big = n.big;
  p->on_big = n.on_big;
  p->deep = n.deep;
  w->called = called;
  w->nest = n.prev;
  rt_set_limit(p, n.limit);
}
static void rt_unnest(Proc *p) {
  Worker *w = p->w;
  uint32_t big = p->big;
  bool deep = p->deep;
  for (struct nest *n = w->nest; n; n = n->prev) {
    if (!n->big) continue;
    p->big = n->big;
    p->deep = n->deep;
    rt_drop_big(w, p);
  }
  p->big = big;
  p->deep = deep;
  w->nest = NULL;
  w->called = NULL;
}

// ---- Memory of one process ----

static __attribute__((noinline)) void *rt_refill(Proc *p, size_t n) {
  size_t size = p->chunks ? p->chunks->size * 2 : 512;
  if (size > 65536) size = 65536;
  if (size < n + sizeof(Chunk)) size = 1024;
  Chunk *c = rt_block(p->w, size);
  c->next = p->chunks;
  c->size = size;
  p->chunks = c;
  p->bump = (char *)(c + 1) + n;
  p->bump_end = (char *)c + size;
  return c + 1;
}
// A few of these blocks are kept when they are freed, because the kernel fills new ones with zeros, which takes as long
// as using them.
#define KEEP_BLOCKS 6
#define KEEP_BYTES ((size_t)64 << 20)
static pthread_mutex_t keep_lock = PTHREAD_MUTEX_INITIALIZER;
static Big *kept[KEEP_BLOCKS];
static size_t kept_bytes;
static Big *rt_keep_get(size_t n) {
  Big *b = NULL;
  int at = -1;
  pthread_mutex_lock(&keep_lock);
  for (int i = 0; i < KEEP_BLOCKS; i++) {
    if (kept[i] && kept[i]->mapped >= n && kept[i]->mapped / 4 <= n && (at < 0 || kept[i]->mapped < kept[at]->mapped)) at = i;
  }
  if (at >= 0) { b = kept[at]; kept[at] = NULL; kept_bytes -= b->mapped; }
  pthread_mutex_unlock(&keep_lock);
  return b;
}
static bool rt_keep(Big *b) {
  bool done = false;
  pthread_mutex_lock(&keep_lock);
  for (int i = 0; i < KEEP_BLOCKS && !done; i++) {
    if (!kept[i] && kept_bytes + b->mapped <= KEEP_BYTES) { kept[i] = b; kept_bytes += b->mapped; done = true; }
  }
  pthread_mutex_unlock(&keep_lock);
  return done;
}
static void rt_big_link(Proc *p, Big *b) {
  b->prev = NULL;
  b->next = p->bigs;
  if (b->next) b->next->prev = b;
  p->bigs = b;
}
static void rt_big_unlink(Proc *p, Big *b) {
  if (b->prev) b->prev->next = b->next; else p->bigs = b->next;
  if (b->next) b->next->prev = b->prev;
}
static void rt_big_release(Worker *w, Big *b) {
  if (!b->mapped) { rt_release(w, b); return; }
  if (rt_keep(b)) return;
  struct map x = {b, b->mapped};
  rt_sys(w, sys_unmap, &x);
}
static Big *rt_big_new(Proc *p, size_t n, Big *old) {
  if (unlikely(n > (size_t)1 << 46)) rt_oom();
  Big *b;
  n += sizeof(Big);
  if (n < HUGE) {
    b = rt_malloc(p->w, n);
    b->mapped = 0;
  } else {
    n = (n + HUGE - 1) & ~(HUGE - 1);
    if (old && old->mapped >= n) { rt_big_link(p, old); return old; }  // it was made for something larger
    b = rt_keep_get(n);
    if (b) {
      if (old) {
        size_t mapped = b->mapped;
        memcpy(b, old, old->mapped);
        b->mapped = mapped;
        rt_big_release(p->w, old);
      }
    } else {
      struct map x = {old, old ? old->mapped : 0, n};
      rt_sys(p->w, sys_map, &x);
      b = x.m;
      b->mapped = n;
    }
  }
  rt_big_link(p, b);
  return b;
}
static __attribute__((noinline)) void *rt_big(Proc *p, size_t n) { return rt_big_new(p, n, NULL) + 1; }
static inline void *rt_alloc(Proc *p, size_t n) {
  n = n ? (n + 15) & ~(size_t)15 : 16;
#ifdef RT_CHECK
  p->live += n;
#endif
  if (unlikely(n > SMALL)) return rt_big(p, n);
  void *r = p->freelist[n / 16];
  if (likely(r)) { p->freelist[n / 16] = *(Link *)r; return r; }
  if (unlikely((size_t)(p->bump_end - p->bump) < n)) return rt_refill(p, n);
  r = p->bump;
  p->bump += n;
  return r;
}
static inline void rt_free(Proc *p, void *m, size_t n) {
  n = n ? (n + 15) & ~(size_t)15 : 16;
#ifdef RT_CHECK
  p->live -= n;
  memset(m, 0xdd, n);
#endif
  if (unlikely(n > SMALL)) {
    Big *b = (Big *)m - 1;
    rt_big_unlink(p, b);
    rt_big_release(p->w, b);
    return;
  }
  *(Link *)m = p->freelist[n / 16];
  p->freelist[n / 16] = m;
}
// A larger block with the same content. The old one is gone.
static NOINLINE void *rt_grow(Proc *p, void *m, size_t used, size_t had, size_t n) {
  if (had > SMALL && ((Big *)m - 1)->mapped && n > had) {
    Big *b = (Big *)m - 1;
#ifdef RT_CHECK
    p->live += ((n + 15) & ~(size_t)15) - ((had + 15) & ~(size_t)15);
#endif
    rt_big_unlink(p, b);
    return rt_big_new(p, (n + 15) & ~(size_t)15, b) + 1;
  }
  void *new = rt_alloc(p, n);
  if (had) { memcpy(new, m, used); rt_free(p, m, had); }
  return new;
}
static inline size_t rt_size(int64_t count, size_t each) {
  size_t n;
  if (unlikely(__builtin_mul_overflow((size_t)count, each, &n))) rt_oom();
  return n;
}

// ---- Arithmetic ----

static inline int64_t rt_add(Proc *p, int l, int64_t a, int64_t b) {
  int64_t r;
  if (unlikely(__builtin_add_overflow(a, b, &r))) PANIC(p, l, "integer overflow");
  return r;
}
static inline int64_t rt_sub(Proc *p, int l, int64_t a, int64_t b) {
  int64_t r;
  if (unlikely(__builtin_sub_overflow(a, b, &r))) PANIC(p, l, "integer overflow");
  return r;
}
static inline int64_t rt_mul(Proc *p, int l, int64_t a, int64_t b) {
  int64_t r;
  if (unlikely(__builtin_mul_overflow(a, b, &r))) PANIC(p, l, "integer overflow");
  return r;
}
static inline int64_t rt_div(Proc *p, int l, int64_t a, int64_t b) {
  if (unlikely(b == 0)) PANIC(p, l, "division by zero");
  if (unlikely(b == -1)) return rt_sub(p, l, 0, a);
  return a / b;
}
static inline int64_t rt_mod(Proc *p, int l, int64_t a, int64_t b) {
  if (unlikely(b == 0)) PANIC(p, l, "division by zero");
  return b == -1 ? 0 : a % b;
}
static inline int64_t rt_shl(Proc *p, int l, int64_t a, int64_t b) {
  if (unlikely((uint64_t)b > 63)) PANIC(p, l, "a shift has to be between 0 and 63");
  return (int64_t)((uint64_t)a << b);
}
static inline int64_t rt_shr(Proc *p, int l, int64_t a, int64_t b) {
  if (unlikely((uint64_t)b > 63)) PANIC(p, l, "a shift has to be between 0 and 63");
  return a >> b;
}
// The same for u64.
static inline uint64_t rt_uadd(Proc *p, int l, uint64_t a, uint64_t b) {
  uint64_t r;
  if (unlikely(__builtin_add_overflow(a, b, &r))) PANIC(p, l, "integer overflow");
  return r;
}
static inline uint64_t rt_usub(Proc *p, int l, uint64_t a, uint64_t b) {
  if (unlikely(a < b)) PANIC(p, l, "integer overflow: a u64 is never below 0");
  return a - b;
}
static inline uint64_t rt_umul(Proc *p, int l, uint64_t a, uint64_t b) {
  uint64_t r;
  if (unlikely(__builtin_mul_overflow(a, b, &r))) PANIC(p, l, "integer overflow");
  return r;
}
static inline uint64_t rt_udiv(Proc *p, int l, uint64_t a, uint64_t b) {
  if (unlikely(b == 0)) PANIC(p, l, "division by zero");
  return a / b;
}
static inline uint64_t rt_umod(Proc *p, int l, uint64_t a, uint64_t b) {
  if (unlikely(b == 0)) PANIC(p, l, "division by zero");
  return a % b;
}
static inline uint64_t rt_ushl(Proc *p, int l, uint64_t a, int64_t b) {
  if (unlikely((uint64_t)b > 63)) PANIC(p, l, "a shift has to be between 0 and 63");
  return a << b;
}
static inline uint64_t rt_ushr(Proc *p, int l, uint64_t a, int64_t b) {
  if (unlikely((uint64_t)b > 63)) PANIC(p, l, "a shift has to be between 0 and 63");
  return a >> b;
}
static inline double rt_fdiv(Proc *p, int l, double a, double b) {
  if (unlikely(b == 0)) PANIC(p, l, "division by zero");
  return a / b;
}
static inline int64_t rt_intval(Proc *p, int l, double d) {
  if (unlikely(!(d >= -9223372036854775808.0 && d < 9223372036854775808.0))) PANIC(p, l, "this float does not fit in an int");
  return (int64_t)d;
}

// ---- Messages ----

static void rt_put(Proc *p, const void *d, size_t n) {
  Msg *m = p->out;
  if (unlikely(!m || m->cap - m->len < n)) {
    size_t len = m ? m->len : 0, size = m ? (sizeof(Msg) + m->cap) * 2 : 64;
    while (size - sizeof(Msg) - len < n) size *= 2;
    Msg *big = rt_block(p->w, size);
    big->len = len;
    big->cap = size - sizeof(Msg);
    if (m) { memcpy(big->data, m->data, len); rt_free_msg(p->w, m); }
    p->out = m = big;
  }
  memcpy(m->data + m->len, d, n);
  m->len += n;
}
static inline void rt_get(Proc *p, void *d, size_t n) {
  memcpy(d, p->in->data + p->in_at, n);
  p->in_at += n;
}
static Msg *rt_take_out(Proc *p) {
  if (!p->out) rt_put(p, "", 0);
  Msg *m = p->out;
  p->out = NULL;
  m->next = NULL;
  return m;
}
static void rt_done_in(Proc *p) { rt_free_msg(p->w, p->in); p->in = NULL; }

#define SCALAR(M, T)                                                                     \
  static inline void ret_##M(T v) {}                                                     \
  static inline void rel_##M(Proc *p, T v) {}                                            \
  static inline void enc_##M(Proc *p, T v) { rt_put(p, &v, sizeof v); }                  \
  static inline T dec_##M(Proc *p) { T v; rt_get(p, &v, sizeof v); return v; }             \
  static inline bool eq_##M(Proc *p, T a, T b) { return a == b; }
SCALAR(int, int64_t)
SCALAR(float, double)
SCALAR(bool, bool)
SCALAR(pid, uint64_t)
SCALAR(u8, uint8_t)
SCALAR(u16, uint16_t)
SCALAR(u32, uint32_t)
SCALAR(u64, uint64_t)
SCALAR(i8, int8_t)
SCALAR(i16, int16_t)
SCALAR(i32, int32_t)
SCALAR(f32, float)

// ---- Functions as values ----

struct clo { int64_t rc; const struct clo_type *vt; };  // followed by the variables it took along
struct clo_type { void *call; void (*free)(Proc *, void *); void (*enc)(Proc *, void *); void *(*dec)(Proc *); };
enum { type_clo };
static inline void ret_clo(clo *c) { c->rc++; }
static void rel_clo(Proc *p, clo *c) { if (--c->rc) return; FAR_REL(clo, c) c->vt->free(p, c); }
static void enc_clo(Proc *p, clo *c) { FAR_ENC(clo, c) rt_put(p, &c->vt, sizeof c->vt); c->vt->enc(p, c); }
static clo *dec_clo(Proc *p) { FAR_DEC(clo) const struct clo_type *vt; rt_get(p, &vt, sizeof vt); return vt->dec(p); }
static bool eq_clo(Proc *p, clo *a, clo *b) { return a == b; }

// ---- Pointers from C ----
//
// A process that ends drops its whole heap at once, so those that have to be freed are also in a list of the process.

typedef struct Handle Handle;
struct Handle { int64_t rc; void *c; void (*drop)(void *); Handle *next, **at; };
static Handle *rt_handle(Proc *p, void *c, void (*drop)(void *)) {
  Handle *h = rt_alloc(p, sizeof *h);
  *h = (Handle){1, c, drop, NULL, NULL};
  if (drop) {
    h->next = p->handles;
    h->at = &p->handles;
    if (h->next) h->next->at = &h->next;
    p->handles = h;
  }
  return h;
}
static NOINLINE void rt_handle_free(Proc *p, Handle *h) {
  if (h->drop) {
    *h->at = h->next;
    if (h->next) h->next->at = h->at;
    rt_sys(p->w, h->drop, h->c);
  }
  rt_free(p, h, sizeof *h);
}

// ---- Strings ----

typedef struct Str { int64_t rc, len, cap; char d[]; } Str;  // rc is -1 for a literal, which is never freed

static Str *rt_str(Proc *p, int64_t len) {
  int64_t cap = (int64_t)((sizeof(Str) + len + 15) & ~(size_t)15) - (int64_t)sizeof(Str);
  Str *s = rt_alloc(p, sizeof(Str) + cap);
  s->rc = 1;
  s->len = len;
  s->cap = cap;
  return s;
}
static Str *rt_str_of(Proc *p, const char *d, int64_t n) {
  Str *s = rt_str(p, n);
  memcpy(s->d, d, n);
  return s;
}
static inline void ret_string(Str *s) { if (s->rc > 0) s->rc++; }
static inline void rel_string(Proc *p, Str *s) { if (s->rc > 0 && --s->rc == 0) rt_free(p, s, sizeof(Str) + s->cap); }
static void enc_string(Proc *p, Str *s) { rt_put(p, &s->len, 8); rt_put(p, s->d, s->len); }
static Str *dec_string(Proc *p) {
  int64_t n;
  rt_get(p, &n, 8);
  Str *s = rt_str(p, n);
  rt_get(p, s->d, n);
  return s;
}
static inline bool rt_str_eq(Str *a, Str *b) { return a == b || (a->len == b->len && !memcmp(a->d, b->d, a->len)); }
static inline bool eq_string(Proc *p, Str *a, Str *b) { return rt_str_eq(a, b); }
// A string for C, which ends with a zero. The caller releases it.
static Str *rt_for_c(Proc *p, Str *s) {
  if (memchr(s->d, 0, s->len)) PANIC(p, 1, "a string with a zero byte in it was given to a C function, for which it would end there");
  if (s->rc < 0) return s;  // literals have a zero at their end
  if (s->len < s->cap) { s->d[s->len] = 0; s->rc++; return s; }
  Str *n = rt_str(p, s->len + 1);
  memcpy(n->d, s->d, s->len);
  n->d[s->len] = 0;
  return n;
}
static Str *rt_from_c(Proc *p, const char *s) {
  if (!s) PANIC(p, 1, "C gave NULL for a string, but the function was declared without a `?` in front of it");
  return rt_str_of(p, s, strlen(s));
}
static char *rt_to_c(Proc *p, Str *s) {
  if (memchr(s->d, 0, s->len)) PANIC(p, 1, "a string with a zero byte in it was given to C, for which it would end there");
  char *c = rt_malloc(p->w, s->len + 1);
  memcpy(c, s->d, s->len);
  c[s->len] = 0;
  return c;
}
static NOINLINE int rt_str_cmp_all(Str *a, Str *b) {
  int c = memcmp(a->d, b->d, a->len < b->len ? a->len : b->len);
  return c ? c : (a->len > b->len) - (a->len < b->len);
}
// Most texts differ in the first character already, and many are only one.
static inline int rt_str_cmp(Str *a, Str *b) {
  if (likely(a->len && b->len)) {
    int c = (unsigned char)a->d[0] - (unsigned char)b->d[0];
    if (c || (a->len == 1 && b->len == 1)) return c;
  }
  return rt_str_cmp_all(a, b);
}

// The strings of one byte, so that `$s[0]` needs no memory. They are filled in before anything runs.
static struct { int64_t rc, len, cap; char d[8]; } rt_chars[256];
static void rt_chars_init(void) {
  for (int i = 0; i < 256; i++) { rt_chars[i].rc = -1; rt_chars[i].len = rt_chars[i].cap = 1; rt_chars[i].d[0] = (char)i; }
}
static inline Str *rt_char(unsigned char c) { return (Str *)&rt_chars[c]; }
// The place of a character, counted from the end if it is negative.
static inline int64_t rt_char_at(Str *s, int64_t i) { return i < 0 ? i + s->len : i; }
static NOINLINE __attribute__((cold, noreturn)) void rt_panic_char(Proc *p, int line) { PANIC(p, line, "the string has no character at this place"); }

// ---- Sorting ----

// Lets others run in between. Nothing takes long without one.
#define SORT_PART 16384
// Numbers are sorted digit by digit, from the last to the first, where a digit is a byte. Bytes that are the same in all
// of them are skipped. Floats have the order -INF, negative, -0.0, 0.0, positive, INF, NAN.
static inline uint64_t sort_key(uint64_t v, bool is_float) {
  if (!is_float) return v ^ (uint64_t)1 << 63;
  if ((v & INT64_MAX) > (uint64_t)0x7ff << 52) v = (uint64_t)0x7ff8 << 48;
  return v ^ ((uint64_t)((int64_t)v >> 63) | (uint64_t)1 << 63);
}
static inline uint64_t sort_value(uint64_t k, bool is_float) {
  return k ^ (is_float ? ((k >> 63) - 1) | (uint64_t)1 << 63 : (uint64_t)1 << 63);
}
// Numbers that are too many for a second copy are first put into 256 parts by one digit, in place: each is swapped with the
// one at its own place until all are where they belong ("American flag sort"). The parts then fit into the cache.
#define SORT_ROOM 65536
struct sort_part { int64_t from, n; int shift; };
static NOINLINE void sort_split(Proc *p, uint64_t *a, int64_t n, int shift, int64_t *next, int64_t *end) {
  memset(end, 0, 256 * 8);
  for (int64_t i = 0; i < n;) {
    for (int64_t to = n - i < SORT_PART ? n : i + SORT_PART; i < to; i++) end[a[i] >> shift & 255]++;
    RT_TICK(p);
  }
  for (int64_t i = 0, sum = 0; i < 256; i++) { next[i] = sum; sum += end[i]; end[i] = sum; }
  int64_t moved = 0;
  for (uint64_t part = 0; part < 256; part++) {
    while (next[part] < end[part]) {
      uint64_t v = a[next[part]], digit;
      while ((digit = v >> shift & 255) != part) {
        uint64_t *to = &a[next[digit]++], other = *to;
        *to = v;
        v = other;
        if (unlikely(!(++moved & (SORT_PART - 1)))) RT_TICK(p);
      }
      a[next[part]++] = v;
      if (unlikely(!(++moved & (SORT_PART - 1)))) RT_TICK(p);
    }
  }
}
static NOINLINE void sort_small(uint64_t *a, int64_t n) {
  for (int64_t i = 1; i < n; i++) {
    uint64_t k = a[i];
    int64_t j = i;
    for (; j > 0 && a[j - 1] > k; j--) a[j] = a[j - 1];
    a[j] = k;
  }
}
// Digits from the last to the first, up to `top`, with `dst` as room for all of them.
static NOINLINE void sort_room(Proc *p, uint64_t *out, uint64_t *dst, int64_t *at, int64_t n, uint64_t differ, int top) {
  uint64_t *src = out;
  for (int shift = 0; shift <= top; shift += 8) {
    if (!(differ >> shift & 255)) continue;
    memset(at, 0, 256 * 8);
    for (int64_t i = 0; i < n;) {
      for (int64_t end = n - i < SORT_PART ? n : i + SORT_PART; i < end; i++) at[src[i] >> shift & 255]++;
      RT_TICK(p);
    }
    for (int64_t i = 0, sum = 0; i < 256; i++) { int64_t c = at[i]; at[i] = sum; sum += c; }
    for (int64_t i = 0; i < n;) {
      for (int64_t end = n - i < SORT_PART ? n : i + SORT_PART; i < end; i++) dst[at[src[i] >> shift & 255]++] = src[i];
      RT_TICK(p);
    }
    uint64_t *t = src; src = dst; dst = t;
  }
  if (src != out) memcpy(out, src, n * 8);
}
static NOINLINE void sort_numbers(Proc *p, const void *from, void *to, int64_t n, bool is_float) {
  const uint64_t *a = from;
  uint64_t *out = to, all = 0;
  bool sorted = true;
  for (int64_t i = 0; i < n;) {
    int64_t end = n - i < SORT_PART ? n : i + SORT_PART;
    for (; i < end; i++) {
      uint64_t k = sort_key(a[i], is_float);
      out[i] = k;
      all |= k ^ out[0];
      sorted &= i == 0 || out[i - 1] <= k;
    }
    RT_TICK(p);
  }
  if (!sorted && n <= 48) sort_small(out, n);
  else if (!sorted) {
    int64_t room = n < SORT_ROOM ? n : SORT_ROOM;
    uint64_t *spare = rt_alloc(p, room * 8);
    int64_t *at = rt_alloc(p, 512 * 8);
    if (n <= SORT_ROOM) sort_room(p, out, spare, at, n, all, 56);
    else {
      // The part that was added last is split first, so there are never more than 255 for each of the 8 digits.
      enum { PARTS = 8 * 256 };
      struct sort_part *todo = rt_alloc(p, PARTS * sizeof *todo);
      int64_t left = 0;
      todo[left++] = (struct sort_part){0, n, 56};
      while (left) {
        struct sort_part t = todo[--left];
        while (t.shift >= 0 && !(all >> t.shift & 255)) t.shift -= 8;
        if (t.shift < 0) continue;
        if (t.n <= 48) sort_small(out + t.from, t.n);
        else if (t.n <= SORT_ROOM) sort_room(p, out + t.from, spare, at, t.n, all, t.shift);
        else {
          sort_split(p, out + t.from, t.n, t.shift, at, at + 256);
          for (int64_t i = 0, from = 0; i < 256; i++) {
            int64_t end = at[256 + i];
            if (end - from > 1) todo[left++] = (struct sort_part){t.from + from, end - from, t.shift - 8};
            from = end;
          }
        }
      }
      rt_free(p, todo, PARTS * sizeof *todo);
    }
    rt_free(p, at, 512 * 8);
    rt_free(p, spare, room * 8);
  }
  for (int64_t i = 0; i < n;) {
    for (int64_t end = n - i < SORT_PART ? n : i + SORT_PART; i < end; i++) out[i] = sort_value(out[i], is_float);
    RT_TICK(p);
  }
}
// Strings are merged, together with their first 8 bytes, which are enough to order most of them.
typedef struct { uint64_t start; Str *s; } SortStr;
static inline bool sort_after(SortStr a, SortStr b) { return a.start != b.start ? a.start > b.start : rt_str_cmp(a.s, b.s) > 0; }
static NOINLINE void sort_strings(Proc *p, Str **from, Str **to, int64_t n) {
  size_t size = n * sizeof(SortStr);
  SortStr *src = rt_alloc(p, size), *dst = rt_alloc(p, size);
  for (int64_t i = 0; i < n; i++) {
    uint64_t k = 0;
    memcpy(&k, from[i]->d, from[i]->len < 8 ? from[i]->len : 8);
    src[i] = (SortStr){__builtin_bswap64(k), from[i]};
    if (i % 1024 == 0) RT_TICK(p);
  }
  for (int64_t start = 0; start < n; start += 8) {
    int64_t end = n - start < 8 ? n : start + 8;
    for (int64_t i = start + 1; i < end; i++) {
      SortStr v = src[i];
      int64_t j = i;
      for (; j > start && sort_after(src[j - 1], v); j--) src[j] = src[j - 1];
      src[j] = v;
    }
    if (start % 1024 == 0) RT_TICK(p);
  }
  for (int64_t width = 8; width < n; width *= 2) {
    for (int64_t start = 0; start < n; start += 2 * width) {
      int64_t mid = n - start < width ? n : start + width, end = n - mid < width ? n : mid + width, a = start, b = mid, k = start;
      if (mid < end && sort_after(src[mid - 1], src[mid])) {
        while (a < mid && b < end) {
          bool second = sort_after(src[a], src[b]);
          dst[k++] = second ? src[b] : src[a];
          b += second;
          a += !second;
          if (k % 1024 == 0) RT_TICK(p);
        }
      }
      while (a < mid) { dst[k++] = src[a++]; if (k % 1024 == 0) RT_TICK(p); }
      while (b < end) { dst[k++] = src[b++]; if (k % 1024 == 0) RT_TICK(p); }
      RT_TICK(p);
    }
    SortStr *t = src; src = dst; dst = t;
  }
  for (int64_t i = 0; i < n; i++) { to[i] = src[i].s; if (from != to && to[i]->rc > 0) to[i]->rc++; }
  rt_free(p, src, size);
  rt_free(p, dst, size);
}
// The places of keys in their order. Those of keys that are the same stay in theirs.
typedef struct __attribute__((packed)) { uint64_t start; uint32_t i; } SortAt;
static inline __attribute__((always_inline)) void sort_places(Proc *p, SortAt *src, SortAt *dst, int64_t *out, int64_t n, Str **strings) {
#define AFTER(a, b) ((a).start != (b).start ? (a).start > (b).start : strings && rt_str_cmp(strings[(a).i], strings[(b).i]) > 0)
  for (int64_t start = 0; start < n; start += 8) {
    int64_t end = n - start < 8 ? n : start + 8;
    for (int64_t i = start + 1; i < end; i++) {
      SortAt v = src[i];
      int64_t j = i;
      for (; j > start && AFTER(src[j - 1], v); j--) src[j] = src[j - 1];
      src[j] = v;
    }
    if (start % 1024 == 0) RT_TICK(p);
  }
  for (int64_t width = 8; width < n; width *= 2) {
    for (int64_t start = 0; start < n; start += 2 * width) {
      int64_t mid = n - start < width ? n : start + width, end = n - mid < width ? n : mid + width, a = start, b = mid, k = start;
      if (mid < end && AFTER(src[mid - 1], src[mid])) {
        while (a < mid && b < end) {
          bool second = AFTER(src[a], src[b]);
          dst[k++] = second ? src[b] : src[a];
          b += second;
          a += !second;
          if (k % 1024 == 0) RT_TICK(p);
        }
      }
      while (a < mid) { dst[k++] = src[a++]; if (k % 1024 == 0) RT_TICK(p); }
      while (b < end) { dst[k++] = src[b++]; if (k % 1024 == 0) RT_TICK(p); }
      RT_TICK(p);
    }
    SortAt *t = src; src = dst; dst = t;
  }
#undef AFTER
  for (int64_t i = 0; i < n; i++) { out[i] = src[i].i; if (i % 1024 == 0) RT_TICK(p); }
}
// The same with the digits of the keys, where a digit is a byte, if that takes few rounds. For keys without strings.
static bool sort_digits(Proc *p, SortAt *src, SortAt *dst, int64_t *out, int64_t n, uint64_t differ) {
  int rounds = 0;
  for (int shift = 0; shift < 64; shift += 8) rounds += (differ >> shift & 255) != 0;
  if (n < 1024 || rounds > 4) return false;
  int64_t *at = rt_alloc(p, 256 * 8);
  for (int shift = 0; shift < 64; shift += 8) {
    if (!(differ >> shift & 255)) continue;
    memset(at, 0, 256 * 8);
    for (int64_t i = 0; i < n;) {
      for (int64_t end = n - i < SORT_PART ? n : i + SORT_PART; i < end; i++) at[src[i].start >> shift & 255]++;
      RT_TICK(p);
    }
    for (int64_t i = 0, sum = 0; i < 256; i++) { int64_t c = at[i]; at[i] = sum; sum += c; }
    for (int64_t i = 0; i < n;) {
      for (int64_t end = n - i < SORT_PART ? n : i + SORT_PART; i < end; i++) dst[at[src[i].start >> shift & 255]++] = src[i];
      RT_TICK(p);
    }
    SortAt *t = src; src = dst; dst = t;
  }
  rt_free(p, at, 256 * 8);
  for (int64_t i = 0; i < n; i++) { out[i] = src[i].i; if (i % 1024 == 0) RT_TICK(p); }
  return true;
}
static NOINLINE void sort_order(Proc *p, const void *keys, int64_t *out, int64_t n, bool strings, bool is_float) {
  if (!n) return;
  if (n > UINT32_MAX) rt_oom();
  size_t size = n * sizeof(SortAt);
  SortAt *a = rt_alloc(p, size), *b = rt_alloc(p, size);
  uint64_t differ = 0;
  bool small = strings;  // with up to 7 bytes, all of a string and its length fit in the number
  for (int64_t i = 0; i < n && small; i++) { small = ((Str **)keys)[i]->len < 8; if (i % 1024 == 0) RT_TICK(p); }
  for (int64_t i = 0; i < n; i++) {
    uint64_t k = 0;
    if (strings) {
      Str *s = ((Str **)keys)[i];
      memcpy(&k, s->d, s->len < 8 ? s->len : 8);
      k = __builtin_bswap64(k) | (small ? s->len : 0);
    } else k = sort_key(((const uint64_t *)keys)[i], is_float);
    a[i] = (SortAt){k, i};
    differ |= k ^ a[0].start;
    if (i % 1024 == 0) RT_TICK(p);
  }
  if (strings && !small) sort_places(p, a, b, out, n, (Str **)keys);
  else if (!sort_digits(p, a, b, out, n, differ)) sort_places(p, a, b, out, n, NULL);
  rt_free(p, a, size);
  rt_free(p, b, size);
}
static Str *rt_concat(Proc *p, int n, Str **s) {
  int64_t len = 0;
  for (int i = 0; i < n; i++) len += s[i]->len;
  Str *r = rt_str(p, len);
  char *d = r->d;
  for (int i = 0; i < n; i++) { memcpy(d, s[i]->d, s[i]->len); d += s[i]->len; }
  return r;
}
static Str *rt_append(Proc *p, Str *a, Str *b) {
  int64_t len = a->len + b->len;
  if (a->rc != 1 || a->cap < len) {
    Str *n = rt_str(p, len < 32 ? 32 : len * 2);
    memcpy(n->d, a->d, a->len);
    n->len = a->len;
    rel_string(p, a);
    a = n;
  }
  memcpy(a->d + a->len, b->d, b->len);
  a->len = len;
  return a;
}
struct digits { int64_t rc, len, cap; char d[24]; };
static const struct { int64_t rc, len, cap; char d[8]; } str_true = {-1, 4, 4, "true"}, str_false = {-1, 5, 5, "false"};
static const char two_digits[] =
    "0001020304050607080910111213141516171819202122232425262728293031323334353637383940414243444546474849"
    "5051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";
typedef struct { char c[2]; } two;
static inline char *rt_digits(char *s, int64_t v) {  // from the end to the front
  uint64_t u = v < 0 ? 0 - (uint64_t)v : (uint64_t)v;
  while (u >= 100) { s -= 2; *(two *)s = ((const two *)two_digits)[u % 100]; u /= 100; }
  if (u >= 10) { s -= 2; *(two *)s = ((const two *)two_digits)[u]; } else *--s = '0' + u;
  if (v < 0) *--s = '-';
  return s;
}
static void str_digits(struct digits *t, int64_t v) {
  char b[48], *s = rt_digits(b + 24, v);
  t->rc = -1;
  t->len = t->cap = b + 24 - s;
  memcpy(t->d, s, 24);  // always as much, which needs no call
}
static Str *str_int(Proc *p, int64_t v) {
  char b[24], *e = b + 24, *s = e;
  s = rt_digits(e, v);
  return rt_str_of(p, s, e - s);
}
static __attribute__((noreturn, noinline, cold)) void rt_panic_index(Proc *p, int line, int64_t i, int64_t len) {
  Str *parts[] = {rt_str_of(p, "index ", 6), str_int(p, i), rt_str_of(p, " is outside an array of ", 24), str_int(p, len)};
  Str *s = rt_concat(p, 4, parts);
  rt_panic(p, line, s->d, s->len);
}
struct text { double v; char b[40]; int n; };
static void sys_f32(void *a) {
  struct text *t = a;
  for (int prec = 6; prec <= 9; prec++) {
    t->n = snprintf(t->b, sizeof t->b, "%.*g", prec, t->v);
    if (strtof(t->b, NULL) == (float)t->v || t->v != t->v) break;
  }
}
static Str *str_f32(Proc *p, float v) {
  struct text t = {v};
  rt_sys(p->w, sys_f32, &t);
  return rt_str_of(p, t.b, t.n);
}
static Str *str_u64(Proc *p, uint64_t v) {
  char b[24], *s = b + 24;
  do *--s = '0' + v % 10; while (v /= 10);
  return rt_str_of(p, s, b + 24 - s);
}
// `n` in 65 bits, so that both a u64 and an int can be shown.
static __attribute__((noreturn, noinline, cold)) void rt_panic_fit(Proc *p, int line, __int128 n, const char *type) {
  Str *parts[] = {n < 0 ? str_int(p, n) : str_u64(p, n), rt_str_of(p, " does not fit in ", 17), rt_str_of(p, type, strlen(type))};
  Str *s = rt_concat(p, 3, parts);
  rt_panic(p, line, s->d, s->len);
}
static void sys_float(void *a) {
  struct text *t = a;
  for (int prec = 15; prec <= 17; prec++) {  // the shortest text that reads back as the same number
    t->n = snprintf(t->b, sizeof t->b, "%.*g", prec, t->v);
    if (strtod(t->b, NULL) == t->v || t->v != t->v) break;
  }
}
static Str *str_float(Proc *p, double v) {
  struct text t = {v};
  rt_sys(p->w, sys_float, &t);
  return rt_str_of(p, t.b, t.n);
}
static Str *str_bool(Proc *p, bool v) { return v ? rt_str_of(p, "true", 4) : rt_str_of(p, "false", 5); }
static Str *str_pid(Proc *p, uint64_t v) {
  Str *parts[] = {rt_str_of(p, "#", 1), str_int(p, (uint32_t)v), rt_str_of(p, ".", 1), str_int(p, v >> 32)};
  Str *s = rt_concat(p, 4, parts);
  for (int i = 0; i < 4; i++) rel_string(p, parts[i]);
  return s;
}
static Str *rt_substr(Proc *p, Str *s, int64_t from, int64_t n) {  // like PHP: negatives count from the end
  int64_t len = s->len;
  if (from < 0) from = from < -len ? 0 : len + from;
  if (from > len) from = len;
  int64_t end = n < 0 ? (n < -len ? 0 : len + n) : (n > len - from ? len : from + n);
  return rt_str_of(p, s->d + from, end > from ? end - from : 0);
}
struct find { const char *d; size_t n; Str *t; char *at; };
static void sys_find(void *a) { struct find *f = a; f->at = memmem(f->d, f->n, f->t->d, f->t->len); }
static char *rt_find(Proc *p, const char *d, size_t n, Str *t) {
  struct find f = {d, n, t};
  rt_sys(p->w, sys_find, &f);
  return f.at;
}
static int64_t rt_find_at(Proc *p, Str *s, Str *t, int64_t from) {
  if (from < 0 || from > s->len) return -1;
  char *at = rt_find(p, s->d + from, s->len - from, t);
  return at ? at - s->d : -1;
}
static int64_t rt_ord(Proc *p, int l, Str *s, int64_t i) {
  if (unlikely((uint64_t)i >= (uint64_t)s->len)) rt_panic_index(p, l, i, s->len);
  return (unsigned char)s->d[i];
}
static Str *rt_chr(Proc *p, int l, int64_t v) {
  if (unlikely((uint64_t)v > 255)) PANIC(p, l, "chr() needs a byte, from 0 to 255");
  return rt_char(v);
}
struct number { Str *s; double v; bool ok; };
static void sys_parse_float(void *a) {
  struct number *n = a;
  char b[64];
  bool digit = false;
  if (!n->s->len || n->s->len >= (int64_t)sizeof b) return;
  for (int64_t i = 0; i < n->s->len; i++) {
    char c = b[i] = n->s->d[i];
    if (c >= '0' && c <= '9') digit = true;
    else if (c != '-' && c != '+' && c != '.' && c != 'e' && c != 'E') return;
  }
  b[n->s->len] = 0;
  char *end;
  n->v = strtod(b, &end);
  n->ok = digit && !*end && isfinite(n->v);
}
static bool rt_parse_float(Proc *p, Str *s, double *out) {
  struct number n = {s};
  rt_sys(p->w, sys_parse_float, &n);
  *out = n.v;
  return n.ok;
}
static void sys_random(void *a) { if (getrandom(a, 8, 0) != 8) { perror("getrandom"); _exit(1); } }
static int64_t rt_random(Proc *p, int l, int64_t from, int64_t to) {
  if (from > to) PANIC(p, l, "random_int() needs the lowest number first");
  uint64_t v, n = (uint64_t)to - (uint64_t)from + 1;
  // Numbers from the uneven end are thrown away, so that all are equally likely.
  do rt_sys(p->w, sys_random, &v); while (n && v < -n % n);
  return (int64_t)((uint64_t)from + (n ? v % n : v));
}
static void sys_time(void *a) { *(int64_t *)a = time(NULL); }
static int64_t rt_unix_time(Proc *p) { int64_t t; rt_sys(p->w, sys_time, &t); return t; }
static Str *rt_repeat(Proc *p, int l, Str *s, int64_t n) {
  int64_t len;
  if (n < 0) PANIC(p, l, "str_repeat() needs a count of 0 or more");
  if (__builtin_mul_overflow(s->len, n, &len)) rt_oom();
  Str *r = rt_str(p, len);
  for (int64_t i = 0; s->len && i < n; i++) memcpy(r->d + i * s->len, s->d, s->len);
  return r;
}
static Str *rt_case(Proc *p, Str *s, char from, char to) {
  Str *r = rt_str_of(p, s->d, s->len);
  for (int64_t i = 0; i < r->len; i++) if (r->d[i] >= from && r->d[i] <= to) r->d[i] ^= 32;
  return r;
}
static bool rt_parse_int(Str *s, int64_t *out) {
  int64_t i = s->len && (s->d[0] == '-' || s->d[0] == '+'), v = 0;
  if (i == s->len) return false;
  for (; i < s->len; i++) {
    if (s->d[i] < '0' || s->d[i] > '9' || __builtin_mul_overflow(v, 10, &v)) return false;
    if (__builtin_sub_overflow(v, s->d[i] - '0', &v)) return false;
  }
  if (s->d[0] != '-' && __builtin_sub_overflow(0, v, &v)) return false;
  *out = v;
  return true;
}

// ---- Hashing: SipHash-1-3 with a random key, so that nobody can choose keys that collide ----

#define ROTL(x, b) ((x) << (b) | (x) >> (64 - (b)))
#define SIP                                                                                   \
  v0 += v1, v1 = ROTL(v1, 13), v1 ^= v0, v0 = ROTL(v0, 32), v2 += v3, v3 = ROTL(v3, 16),      \
  v3 ^= v2, v0 += v3, v3 = ROTL(v3, 21), v3 ^= v0, v2 += v1, v1 = ROTL(v1, 17), v1 ^= v2, v2 = ROTL(v2, 32);
static uint64_t rt_hash(const char *d, size_t n) {
  uint64_t v0 = hash_seed[0] ^ 0x736f6d6570736575ULL, v1 = hash_seed[1] ^ 0x646f72616e646f6dULL;
  uint64_t v2 = hash_seed[0] ^ 0x6c7967656e657261ULL, v3 = hash_seed[1] ^ 0x7465646279746573ULL, m;
  size_t left = n;
  for (; left >= 8; left -= 8, d += 8) { memcpy(&m, d, 8); v3 ^= m; SIP v0 ^= m; }
  m = (uint64_t)n << 56;
  for (size_t i = 0; i < left; i++) m |= (uint64_t)(unsigned char)d[i] << (8 * i);
  v3 ^= m; SIP v0 ^= m;
  v2 ^= 0xff; SIP SIP SIP
  return v0 ^ v1 ^ v2 ^ v3;
}
static inline uint32_t hash_string(Str *s) { return rt_hash(s->d, s->len); }
// Numbers are mixed with the same key by two long multiplications, which is much shorter for so few bytes.
static inline uint32_t hash_int(int64_t v) {
  unsigned __int128 m = (unsigned __int128)((uint64_t)v ^ hash_seed[0]) * (hash_seed[1] | 1);
  m = (unsigned __int128)((uint64_t)m ^ (uint64_t)(m >> 64) ^ hash_seed[1]) * (hash_seed[0] | 1);
  return (uint64_t)m ^ (uint64_t)(m >> 64);
}
static inline bool same_string(Str *a, Str *b) { return rt_str_eq(a, b); }
static inline bool same_int(int64_t a, int64_t b) { return a == b; }

// ---- Timers: a heap of the processes that wait with a time limit ----

static pthread_mutex_t timer_lock = PTHREAD_MUTEX_INITIALIZER;
static Proc **timers;
static int ntimers, timers_cap;
static _Atomic int64_t next_deadline = INT64_MAX;

static void timer_set(int i, Proc *p) { timers[i] = p; p->timer_at = i + 1; }
static void timer_fix(int i, Proc *p) {
  while (i > 0 && timers[(i - 1) / 2]->deadline > p->deadline) { timer_set(i, timers[(i - 1) / 2]); i = (i - 1) / 2; }
  for (;;) {
    int c = 2 * i + 1;
    if (c >= ntimers) break;
    if (c + 1 < ntimers && timers[c + 1]->deadline < timers[c]->deadline) c++;
    if (timers[c]->deadline >= p->deadline) break;
    timer_set(i, timers[c]);
    i = c;
  }
  timer_set(i, p);
}
static void timer_drop(Proc *p) {  // needs timer_lock
  if (!p->timer_at) return;
  int i = p->timer_at - 1;
  p->timer_at = 0;
  Proc *last = timers[--ntimers];
  if (last != p) timer_fix(i, last);
  atomic_store(&next_deadline, ntimers ? timers[0]->deadline : INT64_MAX);
}
static void timer_add(Proc *p) {
  pthread_mutex_lock(&timer_lock);
  if (ntimers == timers_cap) {
    timers_cap = timers_cap ? timers_cap * 2 : 64;
    timers = realloc(timers, timers_cap * sizeof *timers);
    if (!timers) rt_oom();
  }
  ntimers++;
  timer_fix(ntimers - 1, p);
  atomic_store(&next_deadline, timers[0]->deadline);
  pthread_mutex_unlock(&timer_lock);
}

// ---- Scheduler: every worker thread has a queue, and takes from the others when its own is empty ----

// A worker without work first looks around for a moment (it is "searching"), and then sleeps. Whoever adds work
// wakes a sleeper only if nobody is searching, since a searcher will find it. For that to be safe, a searcher
// that gives up looks at every queue once more after it stopped counting as one. All of these are sequentially
// consistent: either the searcher sees the new work, or the one who added it sees no searcher.
static pthread_mutex_t idle_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t idle_cond;
static _Atomic int idle;       // workers that sleep, changed under idle_lock
static _Atomic int searching;
static int wakeups;            // sleepers that were called but did not get up yet, under idle_lock

static __attribute__((noinline)) void rt_wake_one(void) {
  int none = 0;
  if (!atomic_compare_exchange_strong(&searching, &none, 1)) return;
  pthread_mutex_lock(&idle_lock);
  bool call = atomic_load(&idle) > wakeups;
  if (call) { wakeups++; pthread_cond_signal(&idle_cond); }  // it takes over our count in `searching`
  pthread_mutex_unlock(&idle_lock);
  if (!call) atomic_fetch_sub(&searching, 1);
}
static inline void rt_wake(void) {
  if (atomic_load(&idle) > 0 && atomic_load(&searching) == 0) rt_wake_one();
}
static inline void rt_call_help(Worker *w) {
  if (!atomic_load_explicit(&w->help, memory_order_relaxed)) atomic_store(&w->help, true);
  rt_wake();
}
static bool rt_any_work(void) {
  if (atomic_load(&io_worker->len) > 0) return true;
  for (int i = 0; i < nworkers; i++) if (atomic_load(&workers[i].help) && atomic_load(&workers[i].len) > 0) return true;
  return false;
}
static void rt_ready(Worker *w, Proc *p) {
  pthread_mutex_lock(&w->lock);
  p->qnext = NULL;
  if (w->tail) w->tail->qnext = p; else w->head = p;
  w->tail = p;
  atomic_fetch_add(&w->len, 1);
  pthread_mutex_unlock(&w->lock);
}
static Proc *rt_pop(Worker *w) {
  if (!atomic_load_explicit(&w->len, memory_order_relaxed)) return NULL;
  pthread_mutex_lock(&w->lock);
  Proc *p = w->head;
  if (p) {
    w->head = p->qnext;
    if (!w->head) w->tail = NULL;
    atomic_fetch_sub(&w->len, 1);
  }
  pthread_mutex_unlock(&w->lock);
  return p;
}
static Proc *rt_steal(Worker *w) {
  Proc *io = rt_pop(io_worker);
  if (io) return io;
  int me = w - workers;
  for (int k = 1; k < nworkers; k++) {
    Worker *v = &workers[(me + k) % nworkers];
    if (!atomic_load_explicit(&v->help, memory_order_relaxed) || !atomic_load_explicit(&v->len, memory_order_relaxed)) continue;
    pthread_mutex_lock(&v->lock);
    int n = (atomic_load(&v->len) + 1) / 2;
    Proc *first = v->head, *last = first;
    if (n) {
      for (int i = 1; i < n; i++) last = last->qnext;
      v->head = last->qnext;
      if (!v->head) v->tail = NULL;
      last->qnext = NULL;
      atomic_fetch_sub(&v->len, n);
      atomic_store(&v->help, false);  // it asks again if this was not enough
    }
    pthread_mutex_unlock(&v->lock);
    if (!n) continue;
    if (n > 1) {
      pthread_mutex_lock(&w->lock);
      if (w->tail) w->tail->qnext = first->qnext; else w->head = first->qnext;
      w->tail = last;
      atomic_fetch_add(&w->len, n - 1);
      pthread_mutex_unlock(&w->lock);
    }
    return first;
  }
  return NULL;
}
static void rt_fire(Worker *w) {
  while (atomic_load_explicit(&next_deadline, memory_order_relaxed) != INT64_MAX) {
    int64_t now = rt_clock();
    if (atomic_load(&next_deadline) > now) return;
    pthread_mutex_lock(&timer_lock);
    Proc *p = ntimers && timers[0]->deadline <= now ? timers[0] : NULL;
    uint64_t id = 0;
    if (p) { id = p->wait_id; timer_drop(p); }
    pthread_mutex_unlock(&timer_lock);
    if (!p) return;
    pthread_mutex_lock(&p->lock);
    bool go = p->state != RUNNING && p->wait_id == id;
    if (go) { p->state = RUNNING; p->timed_out = true; }
    pthread_mutex_unlock(&p->lock);
    if (go) rt_ready(w, p);
  }
}
// Sleeps until there may be work. The worker counts as searching when it returns.
static pthread_cond_t monitor_cond;

static void rt_idle(void) {
  pthread_mutex_lock(&idle_lock);
  atomic_fetch_add(&idle, 1);
  for (;;) {
    if (wakeups) { wakeups--; break; }
    int64_t next = atomic_load(&next_deadline);
    if (rt_any_work() || (next != INT64_MAX && next <= rt_clock())) { atomic_fetch_add(&searching, 1); break; }
    if (next == INT64_MAX) {
      if (atomic_load(&idle) == nworkers && !rt_hosted) {
        fflush(stdout);
        fprintf(stderr, "deadlock: every process is waiting for a message\n");
        _exit(1);
      }
      pthread_cond_wait(&idle_cond, &idle_lock);
    } else {
      struct timespec t = {next / 1000000000, next % 1000000000};
      pthread_cond_timedwait(&idle_cond, &idle_lock, &t);
    }
  }
  if (atomic_fetch_sub(&idle, 1) == nworkers) pthread_cond_signal(&monitor_cond);
  pthread_mutex_unlock(&idle_lock);
}
// Another process to run. Goes to sleep when there is none.
//
// Adding to a queue wakes nobody and lets nobody take from it, since most processes do little, and handing those to another core costs more
// than running them. A worker calls for help when it has run BACKLOG of them and there are still more, and the
// monitor thread does it for a worker that has been in the same process for a while.
static Proc *rt_next(Worker *w) {
  rt_fire(w);
  Proc *p;
  // What waited for the network gets every second turn.
  if (unlikely(atomic_load_explicit(&io_worker->len, memory_order_relaxed)) && (w->io_turn = !w->io_turn) && (p = rt_pop(io_worker))) return p;
  p = w->next;
  if (p) {
    __atomic_store_n(&w->next, NULL, __ATOMIC_RELAXED);
    // Not for ever, or two processes that keep waking each other could hold the worker while others wait.
    if (++w->in_a_row < 64) return p;
    rt_ready(w, p);
  }
  w->in_a_row = 0;
  p = rt_pop(w);
  if (p) {
    if (!atomic_load_explicit(&w->len, memory_order_relaxed)) {
      w->row = 0;
      if (atomic_load_explicit(&w->help, memory_order_relaxed)) atomic_store(&w->help, false);
    }
    else if (++w->row >= BACKLOG) { w->row = 0; rt_call_help(w); }
    return p;
  }
  bool look = atomic_fetch_add(&searching, 1) < (nworkers + 1) / 2;  // no use in all of them spinning
  for (;;) {
    for (int round = 0; look && !p && round < 30; round++) {
      p = rt_steal(w);
      for (int i = 0; !p && i < 40; i++) __builtin_ia32_pause();
    }
    if (p) {
      // The last one to stop searching calls the next, if there is more to do.
      if (atomic_fetch_sub(&searching, 1) == 1 && rt_any_work()) rt_wake();
      return p;
    }
    atomic_fetch_sub(&searching, 1);
    rt_idle();
    look = true;
    rt_fire(w);
    p = rt_pop(w);
  }
}

// ---- Processes ----

struct echo { int n; Str **s; };
static void sys_echo(void *a) {
  struct echo *e = a;
  flockfile(stdout);
  for (int i = 0; i < e->n; i++) fwrite_unlocked(e->s[i]->d, 1, e->s[i]->len, stdout);
  funlockfile(stdout);
}
// Before something that can block this worker, so that it keeps nothing that only it could run.
static void rt_hand_over(Worker *w) {
  if (w->next) { rt_ready(w, w->next); __atomic_store_n(&w->next, NULL, __ATOMIC_RELAXED); }
}
static NOINLINE void rt_echo(Proc *p, int n, Str **s) {
  Worker *w = p->w;
  rt_hand_over(w);
  struct echo e = {n, s};
  rt_sys(w, sys_echo, &e);
}

static pthread_mutex_t slot_lock = PTHREAD_MUTEX_INITIALIZER;
static uint32_t *free_slots;
static uint32_t nfree, nused;
static uint32_t *free_bigs;
static uint32_t nfree_bigs, nused_bigs;

static uint32_t rt_big_stack(Worker *w) {
  if (w->nbigs) return w->bigs[--w->nbigs];
  pthread_mutex_lock(&slot_lock);
  uint32_t i = nfree_bigs ? free_bigs[--nfree_bigs] : nused_bigs++;  // there are as many as processes
  pthread_mutex_unlock(&slot_lock);
  return i;
}
static void rt_drop_big(Worker *w, Proc *p) {
  if (p->deep) madvise(rt_big_base(p), STACK_SIZE - STACK_KEEP, MADV_DONTNEED);
  if (w->nbigs < SLOT_BATCH) {
    w->bigs[w->nbigs++] = p->big - 1;
  } else {
    pthread_mutex_lock(&slot_lock);
    free_bigs[nfree_bigs++] = p->big - 1;
    pthread_mutex_unlock(&slot_lock);
  }
  p->big = 0;
}

static __attribute__((noinline)) void rt_start(void) {
  Proc *p = tl_proc;
  p->entry(p);
#ifdef RT_CHECK
  if (p->live) { fprintf(stderr, "LEAK: %s kept %ld bytes\n", p->name, (long)p->live); _exit(3); }
#endif
  rt_leave(p, DO_EXIT);
}
// Most of the time that it takes to start a process goes into getting memory for it from the kernel, page by page. So
// when there are many, a thread of its own gets it before it is needed: at most as much as is in use, and never more
// than for MEM_AHEAD processes.
#define MEM_AHEAD 2048
#define MEM_STEP 512
static pthread_mutex_t mem_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t mem_cond = PTHREAD_COND_INITIALIZER;
static uint32_t mem_next, mem_want;  // under mem_lock
static void sys_mem_wake(void *a) {
  uint32_t used = *(uint32_t *)a, want = used + (used < MEM_AHEAD ? used : MEM_AHEAD);
  pthread_mutex_lock(&mem_lock);
  if (mem_next < used) mem_next = used;
  __atomic_store_n(&mem_want, want < MAX_PROCS ? want : MAX_PROCS, __ATOMIC_RELAXED);
  if (mem_want >= mem_next + MEM_STEP) pthread_cond_broadcast(&mem_cond);
  pthread_mutex_unlock(&mem_lock);
}
static void *rt_mem_thread(void *arg) {
  pthread_mutex_lock(&mem_lock);
  for (;;) {
    if (mem_want < mem_next + MEM_STEP) { pthread_cond_wait(&mem_cond, &mem_lock); continue; }
    size_t i = mem_next;
    mem_next += MEM_STEP;
    pthread_mutex_unlock(&mem_lock);
    // It is only a hint: what is missing comes when it is touched.
    char *m = small_stacks + i * SMALL_STACK, *q = (char *)((uintptr_t)&procs[i] & ~(uintptr_t)4095);
    bool ok = !madvise(m, MEM_STEP * SMALL_STACK, MADV_POPULATE_WRITE);
    ok = !madvise(q, (char *)&procs[i + MEM_STEP] - q, MADV_POPULATE_WRITE) && ok;
    if (!ok) return arg;  // an old kernel, or no memory left
    pthread_mutex_lock(&mem_lock);
  }
}
static bool rt_more_slots(Worker *w) {
  uint32_t used = 0;
  pthread_mutex_lock(&slot_lock);
  while (w->nslots < SLOT_BATCH && nfree) w->slots[w->nslots++] = free_slots[--nfree];
  if (!w->nslots) {
    uint32_t n = MAX_PROCS - nused < SLOT_BATCH ? MAX_PROCS - nused : SLOT_BATCH;
    for (uint32_t i = n; i > 0; i--) w->slots[w->nslots++] = nused + i - 1;  // so that the lowest goes first
    nused += n;
    used = nused;
  }
  pthread_mutex_unlock(&slot_lock);
  if (used >= MEM_STEP && used % MEM_STEP < SLOT_BATCH) rt_sys(w, sys_mem_wake, &used);
  return w->nslots > 0;
}
static Proc *rt_new(Worker *w, void (*entry)(Proc *), const char *name, Msg *args, bool big, int64_t max) {
  if (!w->nslots && !rt_more_slots(w)) return NULL;
  uint32_t i = w->slots[--w->nslots];
  Proc *p = &procs[i];
  char *base = small_stacks + (size_t)i * SMALL_STACK;
  void **top = (void **)(base + SMALL_STACK);
  p->w = w;
  p->at = 0;
  __atomic_store_n(&p->killed, false, __ATOMIC_RELAXED);
  p->deep = p->on_big = false;
  if (big) {
    rt_use_big(p);
    top = (void **)(rt_big_base(p) + STACK_SIZE);
  } else {
    rt_set_limit(p, base + SMALL_RESERVE);
  }
#ifdef RT_CHECK
  *(uint64_t *)base = 0x5afe5afe5afe5afe;
#endif
  *--top = NULL;
  *--top = (void *)rt_start;
  for (int k = 0; k < 5; k++) *--top = NULL;
  *--top = p;  // compiled functions find their process in r15
  p->sp = top;
  FIBER_NEW(p);
  p->entry = entry;
  p->name = name;
  p->in = args;
  p->in_at = 0;
  p->crashed = false;
  p->why = NULL;
  p->later = NULL;
  pthread_mutex_lock(&p->lock);
  p->gen++;
  p->alive = true;
  p->state = RUNNING;
  p->timed_out = false;
  p->count = 0;
  p->max = max;
  pthread_mutex_unlock(&p->lock);
  return p;
}
static void rt_link(Proc *p, uint64_t pid);
static NOINLINE uint64_t rt_spawn(Proc *me, int line, void (*entry)(Proc *), const char *name, int64_t max, bool link) {
  Proc *p = rt_new(me->w, entry, name, rt_take_out(me), FAR_ALL, max);
  if (!p) PANIC(me, line, "too many processes (the limit is about a million)");
  uint64_t pid = rt_self(p);  // before it can run and end
  if (link) rt_link(me, pid);
  rt_ready(me->w, p);
  return pid;
}
static NOINLINE void rt_deliver(Worker *w, uint64_t pid, Msg *m) {
  Proc *p = &procs[(uint32_t)pid];
  bool wake = false;
  pthread_mutex_lock(&p->lock);
  if (!p->alive || p->gen != pid >> 32) {  // it has ended: the message goes nowhere, as in Erlang
    pthread_mutex_unlock(&p->lock);
    rt_free_msg(w, m);
    return;
  }
  if (p->tail) p->tail->next = m; else __atomic_store_n(&p->head, m, __ATOMIC_RELAXED);
  p->tail = m;
  p->count++;
  if (p->state == WAITING) { p->state = RUNNING; wake = true; }
  pthread_mutex_unlock(&p->lock);
  if (!wake) return;
  if (w->next) rt_ready(w, p); else __atomic_store_n(&w->next, p, __ATOMIC_RELAXED);
}
static void rt_sleep(Proc *p, int line, int64_t ms);
// Waits until the mailbox has room. The message stays in p->out for so long.
static NOINLINE void rt_wait_for_room(Proc *p, int line, uint64_t pid) {
  Proc *t = &procs[(uint32_t)pid];
  for (;;) {
    pthread_mutex_lock(&t->lock);
    bool full = t->alive && t->gen == pid >> 32 && t->max && t->count >= t->max;
    pthread_mutex_unlock(&t->lock);
    if (!full) return;
    if (t == p) PANIC(p, line, "the mailbox of this process is full, and only it can empty it");
    rt_sleep(p, line, 1);
  }
}
static NOINLINE void rt_send(Proc *p, int line, uint64_t pid) {
  if (unlikely(__atomic_load_n(&procs[(uint32_t)pid].max, __ATOMIC_RELAXED))) rt_wait_for_room(p, line, pid);
  rt_deliver(p->w, pid, rt_take_out(p));
  RT_TICK(p);
}

// Asks a process to end. It does so when it is next looked at: at once if it waits, or at its next check.
static void rt_kill(Worker *w, uint64_t pid) {
  Proc *t = &procs[(uint32_t)pid];
  bool wake = false;
  pthread_mutex_lock(&t->lock);
  if (t->alive && t->gen == pid >> 32) {
    __atomic_store_n(&t->killed, true, __ATOMIC_SEQ_CST);
    __atomic_store_n(&t->stack_limit, PREEMPT, __ATOMIC_SEQ_CST);
    wake = t->state != RUNNING;
    t->state = RUNNING;
  }
  pthread_mutex_unlock(&t->lock);
  if (wake) rt_ready(w, t);
}
static NOINLINE void rt_leave_killed(Proc *p) {
  pthread_mutex_lock(&timer_lock);
  timer_drop(p);
  pthread_mutex_unlock(&timer_lock);
  p->crashed = true;
  rt_leave(p, DO_EXIT);
}
// When `pid` ends, `to` gets a message or ends too. False if it has ended already.
static bool rt_when_ends(Proc *p, uint64_t pid, uint64_t to, Msg *m, int what) {
  Proc *t = &procs[(uint32_t)pid];
  Monitor *n = rt_malloc(p->w, sizeof *n);
  pthread_mutex_lock(&t->lock);
  bool alive = t->alive && t->gen == pid >> 32;
  if (alive) {
    *n = (Monitor){t->monitors, to, m, what};
    t->monitors = n;
  }
  pthread_mutex_unlock(&t->lock);
  if (!alive) rt_release(p->w, n);
  return alive;
}
static NOINLINE void rt_monitor(Proc *p, uint64_t pid) {
  Msg *m = rt_take_out(p);
  if (!rt_when_ends(p, pid, rt_self(p), m, END_TELL)) rt_deliver(p->w, rt_self(p), m);
}
// Ends `to` together with `pid`. Ties to processes that are gone are cleared out on the way.
static NOINLINE void rt_tie(Proc *p, uint64_t pid, uint64_t to, int what) {
  Proc *t = &procs[(uint32_t)pid];
  Monitor *gone = NULL;
  pthread_mutex_lock(&t->lock);
  for (Monitor **at = &t->monitors; *at;) {
    Monitor *m = *at;
    Proc *o = &procs[(uint32_t)m->to];
    // Read without its lock: a process that has ended does not come back with the same number.
    if (m->what != END_TELL && m->what < END_HOST && __atomic_load_n(&o->gen, __ATOMIC_RELAXED) != m->to >> 32) { *at = m->next; m->next = gone; gone = m; }
    else at = &m->next;
  }
  pthread_mutex_unlock(&t->lock);
  while (gone) { Monitor *n = gone->next; rt_release(p->w, gone); gone = n; }
  if (!rt_when_ends(p, pid, to, NULL, what) && what == END_ALWAYS) rt_kill(p->w, to);
}
static NOINLINE void rt_link(Proc *p, uint64_t pid) {
  Proc *t = &procs[(uint32_t)pid];
  rt_tie(p, rt_self(p), pid, END_CRASH);
  if (rt_when_ends(p, pid, rt_self(p), NULL, END_CRASH)) return;
  pthread_mutex_lock(&t->lock);
  bool crashed = !t->alive && t->gen == pid >> 32 && t->crashed;
  pthread_mutex_unlock(&t->lock);
  if (crashed) { rt_kill(p->w, rt_self(p)); RT_TICK(p); }
}

// Questions: the answer has a place of its own, so it does not get between the messages. Each question has a
// number, and an answer to an older one is thrown away.
static NOINLINE int64_t rt_ask(Proc *p) {
  pthread_mutex_lock(&p->lock);
  int64_t id = ++p->ask;
  Msg *old = p->answer;
  p->answer = NULL;
  pthread_mutex_unlock(&p->lock);
  rt_free_msg(p->w, old);
  return id;
}
static NOINLINE void rt_give(Worker *w, uint64_t pid, int64_t id, Msg *m) {
  Proc *t = &procs[(uint32_t)pid];
  bool wake = false;
  pthread_mutex_lock(&t->lock);
  if (t->alive && t->gen == pid >> 32 && t->ask == id && !t->answer) {
    t->answer = m;
    m = NULL;
    wake = t->state == ASKING;
    if (wake) t->state = RUNNING;
  }
  pthread_mutex_unlock(&t->lock);
  if (m && w == io_worker) free(m); else rt_free_msg(w, m);
  if (wake) rt_ready(w, t);
}
static NOINLINE void rt_reply(Proc *p, uint64_t pid, int64_t id) { rt_give(p->w, pid, id, rt_take_out(p)); }
static void sock_close_all(Worker *w, Proc *p);
static Msg *rt_note(size_t n);

// Eight numbers that the C compiler puts into as many registers as the processor needs for them.
typedef double rt_v8 __attribute__((vector_size(64), aligned(8), may_alias));

// ---- async and await ----
//
// As Task in Elixir: `async` starts a process, and only the process that did so can wait for the result. Each has a place
// in a table of the one that started it, where the result is put. A task that crashes makes the one that waits for
// it crash, and tasks that are still running end together with the process that started them.
static void rt_wait_until(Proc *p, int line, int64_t ms);
static NOINLINE bool rt_answer_by(Proc *p, int64_t id);
enum { TASK_NONE, TASK_RUNS, TASK_MADE, TASK_FAILED };
struct task { int64_t ref; uint64_t pid; Msg *made; int64_t ask; int state, next; };
struct tasks { int n, cap, spare; int64_t made; struct task at[]; };  // changed by its owner only, or under its lock
#define TASK_BITS 20  // of a reference: the place. The others are a number that never comes again

static struct task *rt_task_at(struct tasks *t, int64_t ref) {
  int64_t i = ref & ((1 << TASK_BITS) - 1);
  return t && i < t->n && t->at[i].ref == ref && t->at[i].state != TASK_NONE ? &t->at[i] : NULL;
}
static void rt_task_set(Worker *w, uint64_t owner, int64_t ref, Msg *made, int state) {
  Proc *p = &procs[(uint32_t)owner];
  int64_t ask = 0;
  pthread_mutex_lock(&p->lock);
  struct task *t = p->alive && p->gen == owner >> 32 ? rt_task_at(p->tasks, ref) : NULL;
  if (t && t->state == TASK_RUNS) {
    t->made = made;
    t->state = state;
    ask = t->ask;
    made = NULL;
  }
  pthread_mutex_unlock(&p->lock);
  rt_free_msg(w, made);
  if (ask) rt_give(w, owner, ask, rt_note(0));
}
static NOINLINE void rt_task_made(Proc *p, uint64_t owner, int64_t ref) { rt_task_set(p->w, owner, ref, rt_take_out(p), TASK_MADE); }
static NOINLINE int64_t rt_async(Proc *p, int line, void (*entry)(Proc *), clo *f) {
  struct tasks *t = p->tasks;
  if (!t || (t->spare < 0 && t->n == t->cap)) {
    int cap = t ? t->cap * 2 : 4;
    if (cap > 1 << TASK_BITS) PANIC(p, line, "too many tasks that nobody waited for");
    struct tasks *more = rt_malloc(p->w, sizeof *more + cap * sizeof *more->at);
    pthread_mutex_lock(&p->lock);
    if (t) memcpy(more, t, sizeof *t + t->n * sizeof *t->at);
    else *more = (struct tasks){.spare = -1};
    more->cap = cap;
    p->tasks = more;
    pthread_mutex_unlock(&p->lock);
    if (t) rt_release(p->w, t);
    t = more;
  }
  int i = t->spare >= 0 ? t->spare : t->n;
  int64_t ref = ++t->made << TASK_BITS | i;
  enc_int(p, rt_self(p));
  enc_int(p, ref);
  enc_clo(p, f);
  Msg *args = rt_take_out(p);
  Proc *c = rt_new(p->w, entry, "async", args, FAR_ALL, 0);
  if (!c) { rt_free_msg(p->w, args); PANIC(p, line, "too many processes (the limit is about a million)"); }
  Monitor *m = rt_malloc(p->w, sizeof *m);
  *m = (Monitor){NULL, rt_self(p), (Msg *)(intptr_t)ref, END_TASK};
  c->monitors = m;
  pthread_mutex_lock(&p->lock);
  if (i == t->n) t->n++; else t->spare = t->at[i].next;
  t->at[i] = (struct task){.ref = ref, .pid = rt_self(c), .state = TASK_RUNS};
  pthread_mutex_unlock(&p->lock);
  rt_ready(p->w, c);
  rt_call_help(p->w);  // so that others do it at the same time
  return ref;
}
static struct task *rt_task(Proc *p, int line, uint64_t owner, int64_t ref) {
  if (owner != rt_self(p)) PANIC(p, line, "only the process that called `async` can wait for this");
  struct task *t = rt_task_at(p->tasks, ref);
  if (!t) PANIC(p, line, "the result of this was taken already, or it was cancelled");
  return t;
}
static Msg *rt_task_free(Proc *p, struct task *t) {
  pthread_mutex_lock(&p->lock);
  Msg *made = t->made;
  *t = (struct task){.state = TASK_NONE, .next = p->tasks->spare};
  p->tasks->spare = t - p->tasks->at;
  pthread_mutex_unlock(&p->lock);
  return made;
}
// The result is what the process reads next. False if it did not come in time.
static NOINLINE bool rt_await(Proc *p, int line, uint64_t owner, int64_t ref, bool timed, int64_t ms) {
  struct task *t = rt_task(p, line, owner, ref);
  if (timed) rt_wait_until(p, line, ms); else p->deadline = INT64_MAX;
  int64_t ask = rt_ask(p);
  pthread_mutex_lock(&p->lock);
  int state = t->state;
  if (state == TASK_RUNS) t->ask = ask;
  pthread_mutex_unlock(&p->lock);
  if (state == TASK_RUNS) {
    if (rt_answer_by(p, ask)) rt_done_in(p);
    pthread_mutex_lock(&p->lock);
    t->ask = 0;
    state = t->state;
    pthread_mutex_unlock(&p->lock);
    if (state == TASK_RUNS) return false;
  }
  Msg *made = rt_task_free(p, t);
  if (state == TASK_FAILED) PANIC(p, line, "what was started with `async` crashed");
  p->in = made;
  p->in_at = 0;
  return true;
}
static NOINLINE bool rt_task_done(Proc *p, int line, uint64_t owner, int64_t ref) {
  struct task *t = rt_task(p, line, owner, ref);
  pthread_mutex_lock(&p->lock);
  bool done = t->state != TASK_RUNS;
  pthread_mutex_unlock(&p->lock);
  return done;
}
static NOINLINE void rt_task_cancel(Proc *p, int line, uint64_t owner, int64_t ref) {
  if (owner != rt_self(p)) PANIC(p, line, "only the process that called `async` can cancel this");
  struct task *t = rt_task_at(p->tasks, ref);
  if (!t) return;
  uint64_t pid = t->pid;
  rt_free_msg(p->w, rt_task_free(p, t));
  rt_kill(p->w, pid);  // nothing happens if it has ended
}
// The process that they belong to has ended.
static void rt_tasks_end(Worker *w, struct tasks *t) {
  if (!t) return;
  for (int i = 0; i < t->n; i++) {
    if (t->at[i].state == TASK_RUNS) rt_kill(w, t->at[i].pid);
    rt_free_msg(w, t->at[i].made);
  }
  free(t);
}

// ---- One job for several processors ----
//
// The process that calls parallel_map() waits, and so nothing changes its values. That is why the processes that do the
// work can read them where they are, without counting, and why numbers go right into the array for the results. It is not
// even ended before all of them are gone.
struct parallel {
  const void *in;
  int64_t from;  // or the first of the numbers, if there is no array
  void *out;
  Msg **made;  // for each block, if the results are more than plain numbers
  int64_t n, step;
  void (*work)(Proc *, struct parallel *);
  uint64_t parent;
  int64_t ask;
  _Atomic int64_t next;
  _Atomic int left;
  _Atomic bool failed;
};
static void part_ended(Worker *w, Proc *p, struct parallel *x) {
  if (p->crashed) { atomic_store(&x->failed, true); atomic_store(&x->next, x->n); }  // no use in starting more
  uint64_t parent = x->parent;
  int64_t ask = x->ask;
  if (atomic_fetch_sub(&x->left, 1) == 1) rt_give(w, parent, ask, rt_note(0));
}
static void part_entry(Proc *p) {
  struct parallel *x;
  rt_get(p, &x, sizeof x);
  x->work(p, x);
}
static struct parallel rt_parts(int64_t n) {
  int64_t step = n / ((int64_t)nworkers * 16);
  return (struct parallel){.n = n, .step = step ? step : 1};
}
static inline int64_t rt_blocks(struct parallel *x) { return (x->n + x->step - 1) / x->step; }
// A copy of a value of the parent.
static inline Msg *rt_part_in(Proc *p) { p->in = rt_take_out(p); p->in_at = 0; return p->in; }
struct part_start { Proc *p; Msg *m; Monitor *mon; };
static NOINLINE void rt_parallel(Proc *p, int line, struct parallel *x, clo *f) {
  int64_t blocks = rt_blocks(x);
  int n = blocks < nworkers ? blocks : nworkers;
  uint64_t *pids = rt_alloc(p, n * sizeof *pids);
  // Writing out the function can be where this process finds that it was killed, so that comes before there is any other
  // that reads its memory. From the first of those on, nothing here may leave until all of them have ended.
  rt_put(p, &x, sizeof x);
  enc_clo(p, f);
  Msg *args = rt_take_out(p);
  x->parent = rt_self(p);
  x->ask = rt_ask(p);
  atomic_store(&x->left, n);
  for (int i = 0; i < n; i++) {
    Msg *copy = rt_block(p->w, sizeof(Msg) + args->cap);
    memcpy(copy, args, sizeof(Msg) + args->len);
    Proc *c = rt_new(p->w, part_entry, "parallel_map", copy, true, 0);
    if (!c) rt_free_msg(p->w, copy);
    pids[i] = 0;
    if (!c) {  // the others do it, and if there are none it fails
      if (atomic_fetch_sub(&x->left, 1) == 1) PANIC(p, line, "too many processes (the limit is about a million)");
      continue;
    }
    Monitor *m = rt_malloc(p->w, sizeof *m);
    *m = (Monitor){NULL, 0, (Msg *)x, END_PART};
    c->monitors = m;
    pids[i] = rt_self(c);
    rt_ready(io_worker, c);  // where everybody looks
  }
  rt_wake();
  rt_free_msg(p->w, args);
  bool told = false;
  Msg *done;
  for (;;) {
    pthread_mutex_lock(&p->lock);
    done = p->answer;
    p->answer = NULL;
    pthread_mutex_unlock(&p->lock);
    if (done) break;
    if (!told && __atomic_load_n(&p->killed, __ATOMIC_ACQUIRE)) {
      told = true;
      atomic_store(&x->next, x->n);
      for (int i = 0; i < n; i++) if (pids[i]) rt_kill(p->w, pids[i]);
    }
    p->deadline = INT64_MAX;
    p->action = DO_ASK;
    if (unlikely(p->w->nest)) rt_nested(p, DO_ASK);
    FIBER_TO(p->w->fiber);
    rt_switch(&p->sp, p->w->sp);  // unlike rt_leave() this comes back in any case
  }
  rt_free_msg(p->w, done);
  rt_free(p, pids, n * sizeof *pids);
  if (atomic_load(&x->failed) || __atomic_load_n(&p->killed, __ATOMIC_ACQUIRE)) {
    if (x->made) for (int64_t i = 0; i < blocks; i++) rt_free_msg(p->w, x->made[i]);
    RT_TICK(p);
    PANIC(p, line, "a part of parallel_map() crashed");
  }
}

// A thread of C that waits for the process which does its call.
struct host { pthread_mutex_t lock; pthread_cond_t cond; bool done; void (*run)(void *); void *arg; };
static __thread char host_error[256];
static __thread bool host_failed;
struct host_end { struct host h; bool failed; char *error; };
static void host_ended(Proc *p, struct host_end *x) {
  pthread_mutex_lock(&x->h.lock);
  x->failed = p->crashed;
  if (p->crashed) {
    size_t n = !p->why ? 0 : p->why_len < 255 ? p->why_len : 255;
    if (n) memcpy(x->error, p->why, n);
    x->error[n] = 0;
    if (!p->why) strcpy(x->error, "the process was ended");
  }
  x->h.done = true;
  pthread_cond_signal(&x->h.cond);
  pthread_mutex_unlock(&x->h.lock);
}
static void rt_end(Worker *w, Proc *p) {
  if (rt_index(p) == 0) { fflush(stdout); _exit(1); }  // main was ended by another process
  pthread_mutex_lock(&p->lock);
  p->alive = false;
  Msg *m = p->head;
  Monitor *mon = p->monitors;
  struct tasks *tasks = p->tasks;
  p->tasks = NULL;
  p->head = p->tail = NULL;
  p->monitors = NULL;
  pthread_mutex_unlock(&p->lock);
  rt_tasks_end(w, tasks);
  while (m) { Msg *n = m->next; rt_free_msg(w, m); m = n; }
  while (p->inbox) { Msg *n = p->inbox->next; rt_free_msg(w, p->inbox); p->inbox = n; }
  while (mon) {
    Monitor *n = mon->next;
    if (mon->what == END_PART) part_ended(w, p, (struct parallel *)mon->msg);
    else if (mon->what == END_TASK) { if (p->crashed) rt_task_set(w, mon->to, (intptr_t)mon->msg, NULL, TASK_FAILED); }
    else if (mon->what == END_HOST) host_ended(p, (struct host_end *)mon->msg);
    else if (mon->what == END_TELL) rt_deliver(w, mon->to, mon->msg);
    else if (mon->what == END_ALWAYS || p->crashed) rt_kill(w, mon->to);
    free(mon);
    mon = n;
  }
  rt_free_msg(w, p->answer);
  p->answer = NULL;
  rt_free_msg(w, p->in);
  rt_free_msg(w, p->out);
  p->in = p->out = NULL;
  while (p->handles) { Handle *h = p->handles; p->handles = h->next; h->drop(h->c); }  // the last one first
  while (p->bigs) { Big *n = p->bigs->next; rt_big_release(w, p->bigs); p->bigs = n; }
  if (p->chunks) {
    while (p->chunks) { Chunk *n = p->chunks->next; rt_unblock(w, p->chunks, p->chunks->size); p->chunks = n; }
    memset(p->freelist, 0, sizeof p->freelist);
    p->bump = p->bump_end = NULL;
  }
  p->live = 0;
#ifdef RT_CHECK
  if (!FAR_ALL && *(uint64_t *)(small_stacks + (size_t)rt_index(p) * SMALL_STACK) != 0x5afe5afe5afe5afe) {
    fprintf(stderr, "LEAK: %s overran its small stack\n", p->name);
    _exit(3);
  }
#endif
  if (__atomic_load_n(&p->socks, __ATOMIC_RELAXED)) sock_close_all(w, p);
  if (p->big) rt_drop_big(w, p);
  if (w->nslots == SLOT_BATCH * 2) {  // give the ones that were used longest ago to the others
    pthread_mutex_lock(&slot_lock);
    memcpy(free_slots + nfree, w->slots, SLOT_BATCH * sizeof *w->slots);
    nfree += SLOT_BATCH;
    pthread_mutex_unlock(&slot_lock);
    w->nslots = SLOT_BATCH;
    memcpy(w->slots, w->slots + SLOT_BATCH, SLOT_BATCH * sizeof *w->slots);
  }
  w->slots[w->nslots++] = rt_index(p);
}
static void rt_wait_until(Proc *p, int line, int64_t ms) {
  int64_t ns;
  if (ms < 0) PANIC(p, line, "a time to wait cannot be negative");
  p->deadline = __builtin_mul_overflow(ms, 1000000, &ns) || __builtin_add_overflow(ns, rt_now(p), &ns) ? INT64_MAX - 1 : ns;
}
static void rt_sleep(Proc *p, int line, int64_t ms) {
  rt_wait_until(p, line, ms);
  rt_leave(p, DO_SLEEP);
  p->timed_out = false;  // or the next receive would think that it is late
}
// Makes the next message p->in. False if none came in time; ms is -1 to wait for ever.
static NOINLINE bool rt_receive(Proc *p, int line, bool limit, int64_t ms) {
  if (limit) rt_wait_until(p, line, ms); else p->deadline = INT64_MAX;
  RT_TICK(p);
  for (;;) {
    bool late = false;
    if (!p->inbox && (limit || __atomic_load_n(&p->head, __ATOMIC_RELAXED))) {  // take everything that came at once, so that most messages need no lock
      pthread_mutex_lock(&p->lock);
      p->inbox = p->head;
      p->head = p->tail = NULL;
      p->count = 0;
      late = p->timed_out;
      p->timed_out = false;
      pthread_mutex_unlock(&p->lock);
    }
    Msg *m = p->inbox;
    if (m) { p->inbox = m->next; p->in = m; p->in_at = 0; return true; }
    if (late || (limit && ms == 0)) return false;
    rt_leave(p, DO_WAIT);
    if (limit) { pthread_mutex_lock(&timer_lock); timer_drop(p); pthread_mutex_unlock(&timer_lock); }
  }
}
// Makes the answer p->in. False if none came in time.
static NOINLINE bool rt_answer_by(Proc *p, int64_t id) {  // p->deadline
  for (;;) {
    pthread_mutex_lock(&p->lock);
    Msg *m = p->answer;
    p->answer = NULL;
    bool late = p->timed_out;
    p->timed_out = false;
    if (m || late) p->ask++;  // no more answers to this one
    pthread_mutex_unlock(&p->lock);
    pthread_mutex_lock(&timer_lock);
    timer_drop(p);
    pthread_mutex_unlock(&timer_lock);
    if (m) { p->in = m; p->in_at = 0; return true; }
    if (late) return false;
    rt_leave(p, DO_ASK);
  }
}
static bool rt_answer(Proc *p, int line, int64_t id, int64_t ms) { rt_wait_until(p, line, ms); return rt_answer_by(p, id); }

// ---- Files. Only the standard library calls these, and it needs a permission from its caller for it. ----

static int rt_argc;
static char **rt_argv;

enum { FS_READ, FS_WRITE, FS_APPEND, FS_LIST, FS_DELETE, FS_MKDIR, FS_KIND, FS_RENAME };
struct fs { int op; Str *roots, *path, *data; int err; char *out; size_t n; };

static bool fs_name_ok(const char *d, size_t n) { return n && n < 4096 && !memchr(d, 0, n); }
static int fs_beneath(int dir, const char *path, int flags, int mode) {
  struct open_how how = {.flags = flags | O_CLOEXEC, .mode = mode, .resolve = RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS};
  int fd;
  do fd = syscall(SYS_openat2, dir, path, &how, sizeof how); while (fd < 0 && errno == EAGAIN);
  return fd;
}
// Opens something within the directories that the permission is limited to. Each of those is looked up beneath the
// one before, so neither `..` nor a link leads out.
static int fs_open(struct fs *f, const char *path, int flags, int mode) {
  const char *r = f->roots->d, *end = r + f->roots->len;
  int dir = AT_FDCWD;
  while (r < end) {  // each ends in a zero byte
    int next = dir == AT_FDCWD ? open(r, O_PATH | O_DIRECTORY | O_CLOEXEC) : fs_beneath(dir, r, O_PATH | O_DIRECTORY, 0);
    if (dir != AT_FDCWD) { int e = errno; close(dir); errno = e; }
    if (next < 0) return -1;
    dir = next;
    r += strlen(r) + 1;
  }
  if (dir == AT_FDCWD) return open(path, flags | O_CLOEXEC, mode);
  int fd = fs_beneath(dir, path, flags, mode);
  int e = errno;
  close(dir);
  errno = e;
  return fd;
}
// Splits off the last name of a path, and opens the directory it is in.
static int fs_parent(struct fs *f, Str *s, char *name) {
  char path[4096];
  if (!fs_name_ok(s->d, s->len)) { errno = EINVAL; return -1; }
  memcpy(path, s->d, s->len);
  size_t n = s->len;
  while (n > 1 && path[n - 1] == '/') n--;
  path[n] = 0;
  char *slash = strrchr(path, '/');
  char *base = slash ? slash + 1 : path;
  if (!*base || !strcmp(base, ".") || !strcmp(base, "..") || strlen(base) > 255) { errno = EINVAL; return -1; }
  strcpy(name, base);
  if (slash == path) slash[1] = 0; else if (slash) *slash = 0;
  return fs_open(f, slash ? path : ".", O_PATH | O_DIRECTORY, 0);
}
static bool fs_add(struct fs *f, size_t *cap, const char *d, size_t n) {
  if (f->n + n > *cap) {
    size_t c = *cap ? *cap * 2 : 1024;
    while (c < f->n + n) c *= 2;
    char *b = realloc(f->out, c);
    if (!b) rt_oom();
    f->out = b;
    *cap = c;
  }
  if (d) memcpy(f->out + f->n, d, n);
  return true;
}
static void fs_run(struct fs *f) {
  char path[4096], name[256], other[256];
  size_t cap = 0;
  if (!fs_name_ok(f->path->d, f->path->len)) { errno = EINVAL; goto bad; }
  memcpy(path, f->path->d, f->path->len);
  path[f->path->len] = 0;
  int fd = -1;
  switch (f->op) {
    case FS_READ: case FS_WRITE: case FS_APPEND: {
      fd = f->op == FS_READ ? fs_open(f, path, O_RDONLY | O_NONBLOCK | O_NOCTTY, 0)
                            : fs_open(f, path, O_WRONLY | O_CREAT | O_NONBLOCK | O_NOCTTY | (f->op == FS_APPEND ? O_APPEND : 0), 0666);
      struct stat st;
      if (fd < 0) goto bad;
      if (fstat(fd, &st)) goto bad_close;
      if (!S_ISREG(st.st_mode)) { errno = S_ISDIR(st.st_mode) ? EISDIR : EINVAL; goto bad_close; }
      if (f->op == FS_READ) {
        for (;;) {
          fs_add(f, &cap, NULL, f->n ? 65536 : (size_t)st.st_size + 1);
          ssize_t n = read(fd, f->out + f->n, cap - f->n);
          if (n < 0 && errno == EINTR) continue;
          if (n < 0) goto bad_close;
          if (!n) break;
          f->n += n;
        }
      } else {
        if (f->op == FS_WRITE && ftruncate(fd, 0)) goto bad_close;
        for (int64_t at = 0; at < f->data->len;) {
          ssize_t n = write(fd, f->data->d + at, f->data->len - at);
          if (n < 0 && errno == EINTR) continue;
          if (n < 0) goto bad_close;
          at += n;
        }
      }
      if (close(fd)) goto bad;
      return;
    }
    case FS_LIST: {
      fd = fs_open(f, path, O_RDONLY | O_DIRECTORY, 0);
      DIR *d = fd < 0 ? NULL : fdopendir(fd);
      if (!d) { if (fd >= 0) goto bad_close; goto bad; }
      for (struct dirent *e; (e = readdir(d));) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        size_t n = strlen(e->d_name);
        fs_add(f, &cap, e->d_name, n);
        f->n += n;
        fs_add(f, &cap, "/", 1);
        f->n++;
      }
      closedir(d);
      return;
    }
    case FS_KIND: {
      struct stat st;
      fd = fs_open(f, path, O_PATH, 0);
      if (fd < 0) goto bad;
      if (fstat(fd, &st)) goto bad_close;
      fs_add(f, &cap, S_ISDIR(st.st_mode) ? "d" : "f", 1);
      f->n = 1;
      close(fd);
      return;
    }
    default: {
      fd = fs_parent(f, f->path, name);
      if (fd < 0) goto bad;
      int r;
      if (f->op == FS_MKDIR) r = mkdirat(fd, name, 0777);
      else if (f->op == FS_DELETE) {
        r = unlinkat(fd, name, 0);
        if (r && errno == EISDIR) r = unlinkat(fd, name, AT_REMOVEDIR);
      } else {
        int to = fs_parent(f, f->data, other);
        r = to < 0 ? -1 : renameat(fd, name, to, other);
        if (to >= 0) { int e = errno; close(to); errno = e; }
      }
      if (r) goto bad_close;
      close(fd);
      return;
    }
  }
bad_close:;
  int e = errno;
  close(fd);
  errno = e;
bad:
  f->err = errno ? errno : EIO;
  free(f->out);
  f->out = NULL;
  f->n = 0;
}
static void sys_fs(void *a) { fs_run(a); }
static void rt_errno(Proc *p, int e) {
  p->err = e == EXDEV ? "outside of what this permission allows" : strerrordesc_np(e);
  if (!p->err) p->err = "unknown error";
}
static Str *rt_take_text(Proc *p, char *d, size_t n) {
  Str *s = rt_str_of(p, d ? d : "", n);
  rt_release(p->w, d);
  return s;
}
static NOINLINE Str *rt_fs(Proc *p, int64_t op, Str *roots, Str *path, Str *data) {
  struct fs f = {op, roots, path, data};
  rt_sys(p->w, sys_fs, &f);
  if (f.err) { rt_errno(p, f.err); return NULL; }
  return rt_take_text(p, f.out, f.n);
}
static void sys_stderr(void *a) {
  Str *s = a;
  for (int64_t at = 0; at < s->len;) {
    ssize_t n = write(2, s->d + at, s->len - at);
    if (n < 0 && errno != EINTR) return;
    if (n > 0) at += n;
  }
}
static NOINLINE void rt_stderr(Proc *p, Str *s) { rt_hand_over(p->w); rt_sys(p->w, sys_stderr, s); }
static Str *rt_error(Proc *p) { return rt_str_of(p, p->err ? p->err : "", p->err ? strlen(p->err) : 0); }
static Str *rt_arg(Proc *p, int64_t i) {
  if (i < 0 || i >= rt_argc - 1) return NULL;
  return rt_str_of(p, rt_argv[i + 1], strlen(rt_argv[i + 1]));
}
struct env { Str *name; const char *v; };
static void sys_env(void *a) {
  struct env *e = a;
  char b[256];
  if (e->name->len >= (int64_t)sizeof b) return;
  memcpy(b, e->name->d, e->name->len);
  b[e->name->len] = 0;
  e->v = getenv(b);
}
static Str *rt_env(Proc *p, Str *name) {
  struct env e = {name};
  rt_sys(p->w, sys_env, &e);
  return e.v ? rt_str_of(p, e.v, strlen(e.v)) : NULL;
}

// ---- Network ----

// Sockets never block a worker. A process that has to wait for one sleeps like one that asked a question, and the
// thread that watches the sockets answers it. A socket has one owner, and is closed when that ends.
#define MAX_SOCKS (1 << 20)
#define NO_SOCK UINT32_MAX
typedef struct Sock {
  pthread_mutex_t lock;
  int fd;
  bool open, added;
  uint32_t gen;
  struct { uint64_t pid; int64_t ask; } wait[2];  // to read, to write; no one if `ask` is 0
  // Protected by `own_lock`, which is taken before `lock`.
  uint64_t owner;
  uint32_t next, prev;  // in the list of the owner
} Sock;
static Sock *socks;
static uint32_t nsocks, free_sock = NO_SOCK;
static pthread_mutex_t own_lock = PTHREAD_MUTEX_INITIALIZER;
static int epoll_fd = -1;
static pthread_once_t net_once = PTHREAD_ONCE_INIT;

static Sock *sock_get(uint64_t id) {
  if ((uint32_t)id >= MAX_SOCKS) return NULL;
  Sock *s = &socks[(uint32_t)id];
  pthread_mutex_lock(&s->lock);
  if (s->open && s->gen == id >> 32) return s;
  pthread_mutex_unlock(&s->lock);
  return NULL;
}
static Msg *rt_note(size_t n) {  // of the size of a small block, since it is freed as one
  Msg *m = malloc(n + sizeof(Msg) <= 64 ? 64 : 512);
  if (!m) rt_oom();
  m->next = NULL;
  m->len = 0;
  m->cap = (n + sizeof(Msg) <= 64 ? 64 : 512) - sizeof(Msg);
  return m;
}
static void sock_arm(Sock *s, uint64_t id, int *err) {
  struct epoll_event e = {.events = EPOLLONESHOT | (s->wait[0].ask ? EPOLLIN | EPOLLRDHUP : 0) | (s->wait[1].ask ? EPOLLOUT : 0), .data.u64 = id};
  if (epoll_ctl(epoll_fd, s->added ? EPOLL_CTL_MOD : EPOLL_CTL_ADD, s->fd, &e)) *err = errno; else s->added = true;
}
static void *rt_net_thread(void *arg) {
  static struct epoll_event ev[256];
  for (;;) {
    int n = epoll_wait(epoll_fd, ev, 256, -1);
    for (int i = 0; i < n; i++) {
      Sock *s = sock_get(ev[i].data.u64);
      if (!s) continue;
      uint32_t e = ev[i].events, end = EPOLLHUP | EPOLLERR;
      __typeof__(s->wait[0]) up[2] = {{0}};
      int err = 0;
      if (e & (EPOLLIN | EPOLLRDHUP | end)) { up[0] = s->wait[0]; s->wait[0].ask = 0; }
      if (e & (EPOLLOUT | end)) { up[1] = s->wait[1]; s->wait[1].ask = 0; }
      if (s->wait[0].ask || s->wait[1].ask) sock_arm(s, ev[i].data.u64, &err);
      pthread_mutex_unlock(&s->lock);
      for (int k = 0; k < 2; k++) if (up[k].ask) rt_give(io_worker, up[k].pid, up[k].ask, rt_note(0));
    }
    if (n > 0) rt_wake();
  }
  return arg;
}
static void net_start(void) {
  socks = rt_reserve(MAX_SOCKS * sizeof(Sock), true);
  epoll_fd = epoll_create1(EPOLL_CLOEXEC);
  pthread_t t;
  if (epoll_fd < 0 || pthread_create(&t, NULL, rt_net_thread, NULL)) { fprintf(stderr, "could not start the network\n"); _exit(1); }
}
static void own_unlink(Sock *s) {
  Proc *o = &procs[(uint32_t)s->owner];
  if (s->prev != NO_SOCK) socks[s->prev].next = s->next; else __atomic_store_n(&o->socks, s->next == NO_SOCK ? 0 : s->next + 1, __ATOMIC_RELAXED);
  if (s->next != NO_SOCK) socks[s->next].prev = s->prev;
}
static void own_link(Sock *s, uint64_t pid) {
  Proc *o = &procs[(uint32_t)pid];
  uint32_t i = s - socks;
  s->owner = pid;
  s->prev = NO_SOCK;
  s->next = o->socks ? o->socks - 1 : NO_SOCK;
  if (s->next != NO_SOCK) socks[s->next].prev = i;
  __atomic_store_n(&o->socks, i + 1, __ATOMIC_RELAXED);
}
// Takes over `fd`. 0 if there are too many.
static uint64_t sock_new(uint64_t owner, int fd) {
  pthread_once(&net_once, net_start);
  pthread_mutex_lock(&own_lock);
  uint32_t i = free_sock;
  if (i != NO_SOCK) free_sock = socks[i].next;
  else if (nsocks < MAX_SOCKS) i = nsocks++;
  if (i == NO_SOCK) { pthread_mutex_unlock(&own_lock); close(fd); return 0; }
  Sock *s = &socks[i];
  pthread_mutex_lock(&s->lock);
  s->fd = fd;
  s->open = true;
  s->added = false;
  s->gen = (s->gen + 1) & 0x7fffffff;
  if (!s->gen) s->gen = 1;
  s->wait[0].ask = s->wait[1].ask = 0;
  own_link(s, owner);
  uint64_t id = (uint64_t)s->gen << 32 | i;
  pthread_mutex_unlock(&s->lock);
  pthread_mutex_unlock(&own_lock);
  return id;
}
static bool sock_close(Worker *w, uint64_t id) {
  if (!socks) return false;
  pthread_mutex_lock(&own_lock);
  Sock *s = sock_get(id);
  if (!s) { pthread_mutex_unlock(&own_lock); return false; }
  __typeof__(s->wait[0]) up[2] = {s->wait[0], s->wait[1]};
  s->open = false;
  own_unlink(s);
  close(s->fd);
  pthread_mutex_unlock(&s->lock);
  s->next = free_sock;
  free_sock = s - socks;
  pthread_mutex_unlock(&own_lock);
  for (int k = 0; k < 2; k++) if (up[k].ask) rt_give(w, up[k].pid, up[k].ask, rt_note(0));  // they find it closed
  return true;
}
static void sock_close_all(Worker *w, Proc *p) {  // of a process that has ended
  for (;;) {
    pthread_mutex_lock(&own_lock);
    uint64_t id = p->socks ? (uint64_t)socks[p->socks - 1].gen << 32 | (p->socks - 1) : 0;
    pthread_mutex_unlock(&own_lock);
    if (!id) return;
    sock_close(w, id);
  }
}

struct net { Worker *w; uint64_t id, pid; int dir; int64_t ask; int err; Str *s; int64_t n; char *out; uint64_t made; };
static void sys_close_net(void *a) { struct net *x = a; sock_close(x->w, x->id); }
static void sys_arm(void *a) {
  struct net *x = a;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  __typeof__(s->wait[0]) *q = &s->wait[x->dir];
  // Whoever waits there may have ended.
  if (q->ask && q->pid != x->pid && __atomic_load_n(&procs[(uint32_t)q->pid].gen, __ATOMIC_RELAXED) == q->pid >> 32) x->err = EBUSY;
  else {
    q->pid = x->pid;
    q->ask = x->ask;
    sock_arm(s, x->id, &x->err);
    if (x->err) q->ask = 0;
  }
  pthread_mutex_unlock(&s->lock);
}
static void sys_disarm(void *a) {
  struct net *x = a;
  Sock *s = sock_get(x->id);
  if (!s) return;
  if (s->wait[x->dir].pid == x->pid && s->wait[x->dir].ask == x->ask) s->wait[x->dir].ask = 0;
  pthread_mutex_unlock(&s->lock);
}
// Waits until the socket can be used. Gives an error number, or 0.
static NOINLINE int sock_wait(Proc *p, int line, uint64_t id, int dir) {
  struct net x = {p->w, id, rt_self(p), dir, rt_ask(p)};
  rt_sys(p->w, sys_arm, &x);
  if (x.err) return x.err;
  if (rt_answer_by(p, x.ask)) { rt_done_in(p); return 0; }
  rt_sys(p->w, sys_disarm, &x);
  return ETIMEDOUT;
}
// Runs `f` until it does not have to wait any more. `ms` is for all of it.
static NOINLINE bool sock_do(Proc *p, int line, int64_t ms, struct net *x, void (*f)(void *)) {
  if (socks) {
    rt_wait_until(p, line, ms);
    int64_t deadline = p->deadline;
    for (;;) {
      x->err = 0;
      x->w = p->w;
      rt_sys(p->w, f, x);
      if (x->err != EAGAIN) break;
      p->deadline = deadline;
      x->err = sock_wait(p, line, x->id, x->dir);
      if (x->err) break;
    }
    RT_TICK(p);
  } else x->err = EBADF;
  if (!x->err) return true;
  if (x->err == EBADF) p->err = "the socket is closed"; else if (x->err == EBUSY) p->err = "another process is waiting for this socket"; else rt_errno(p, x->err);
  return false;
}
static void sys_recv(void *a) {
  struct net *x = a;
  static __thread char b[65536];
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  ssize_t n;
  do n = recv(s->fd, b, x->n < (int64_t)sizeof b ? x->n : (int64_t)sizeof b, 0); while (n < 0 && errno == EINTR);
  if (n < 0) x->err = errno;
  pthread_mutex_unlock(&s->lock);
  if (n < 0) return;  // `x->n` still says how much to read
  if (!n) { x->n = 0; return; }
  x->out = malloc(n);
  if (!x->out) rt_oom();
  memcpy(x->out, b, n);
  x->n = n;
}
static NOINLINE Str *rt_recv(Proc *p, int line, int64_t id, int64_t max, int64_t ms) {
  if (max < 1) PANIC(p, line, "a read needs room for at least one byte");
  struct net x = {.id = id, .n = max};
  return sock_do(p, line, ms, &x, sys_recv) ? rt_take_text(p, x.out, x.n) : NULL;
}
static void sys_send(void *a) {
  struct net *x = a;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  while (x->n < x->s->len) {
    ssize_t n = send(s->fd, x->s->d + x->n, x->s->len - x->n, MSG_NOSIGNAL);
    if (n < 0 && errno == EINTR) continue;
    if (n < 0) { x->err = errno; break; }
    x->n += n;
  }
  pthread_mutex_unlock(&s->lock);
}
static NOINLINE bool rt_send_all(Proc *p, int line, int64_t id, Str *s, int64_t ms) {
  struct net x = {.id = id, .dir = 1, .s = s};
  return sock_do(p, line, ms, &x, sys_send);
}
static void sys_accept(void *a) {
  struct net *x = a;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  int fd;
  do fd = accept4(s->fd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC); while (fd < 0 && (errno == EINTR || errno == ECONNABORTED));
  if (fd < 0) x->err = errno;
  pthread_mutex_unlock(&s->lock);
  if (fd < 0) return;
  setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &(int){1}, sizeof(int));
  x->made = sock_new(x->pid, fd);
  if (!x->made) x->err = EMFILE;
}
static NOINLINE int64_t rt_accept(Proc *p, int line, int64_t id, int64_t ms) {
  struct net x = {.id = id, .pid = rt_self(p)};
  return sock_do(p, line, ms, &x, sys_accept) ? (int64_t)x.made : 0;
}
struct lookup { uint64_t pid; int64_t ask; char port[8]; int err; struct sockaddr_storage at; socklen_t len; char host[256]; };
static bool look_up(struct lookup *l, int flags) {
  struct addrinfo h = {.ai_socktype = SOCK_STREAM, .ai_flags = flags | AI_NUMERICSERV}, *r = NULL;
  l->err = getaddrinfo(*l->host ? l->host : NULL, l->port, &h, &r);
  if (l->err) return false;
  memcpy(&l->at, r->ai_addr, r->ai_addrlen);
  l->len = r->ai_addrlen;
  freeaddrinfo(r);
  return true;
}
struct listen { Proc *p; Str *host; int64_t port; uint64_t id; int err; };
static void sys_listen(void *a) {
  struct listen *x = a;
  struct lookup l = {0};
  int fd = -1;
  if (x->host->len >= (int64_t)sizeof l.host || x->port < 0 || x->port > 65535) { x->err = EINVAL; return; }
  memcpy(l.host, x->host->d, x->host->len);
  snprintf(l.port, sizeof l.port, "%d", (int)x->port);
  if (!look_up(&l, AI_PASSIVE | AI_NUMERICHOST)) { x->err = EADDRNOTAVAIL; return; }
  fd = socket(l.at.ss_family, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
  if (fd >= 0) setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &(int){1}, sizeof(int));
  if (fd < 0 || bind(fd, (struct sockaddr *)&l.at, l.len) || listen(fd, 1024)) {
    x->err = errno;
    if (fd >= 0) close(fd);
    return;
  }
  x->id = sock_new(rt_self(x->p), fd);
  if (!x->id) x->err = EMFILE;
}
static NOINLINE int64_t rt_listen(Proc *p, Str *host, int64_t port) {
  struct listen x = {p, host, port};
  rt_sys(p->w, sys_listen, &x);
  if (x.err) rt_errno(p, x.err);
  return x.id;
}
// Looking up a name can take seconds, so it gets a thread for so long.
static void *lookup_thread(void *a) {
  struct lookup *l = a;
  look_up(l, 0);
  Msg *m = rt_note(sizeof l->at + 16);
  memcpy(m->data, &l->err, 4);
  memcpy(m->data + 4, &l->len, 4);
  memcpy(m->data + 8, &l->at, sizeof l->at);
  m->len = 8 + sizeof l->at;
  rt_give(io_worker, l->pid, l->ask, m);
  rt_wake();
  free(l);
  return NULL;
}
struct connect { Proc *p; Str *host; int64_t port, ask; int err; uint64_t id; struct sockaddr_storage at; int fail; socklen_t len; };
static void sys_lookup(void *a) {
  struct connect *x = a;
  struct lookup *l = calloc(1, sizeof *l);
  if (!l) rt_oom();
  l->pid = rt_self(x->p);
  l->ask = x->ask;
  if (!x->host->len || x->host->len >= (int64_t)sizeof l->host || x->port < 1 || x->port > 65535 || memchr(x->host->d, 0, x->host->len)) { x->err = EINVAL; free(l); return; }
  memcpy(l->host, x->host->d, x->host->len);
  snprintf(l->port, sizeof l->port, "%d", (int)x->port);
  pthread_attr_t at;
  pthread_t t;
  pthread_attr_init(&at);
  pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
  pthread_attr_setstacksize(&at, 256 * 1024);
  if (pthread_create(&t, &at, lookup_thread, l)) { x->err = EAGAIN; free(l); }
  pthread_attr_destroy(&at);
}
static void sys_connect(void *a) {
  struct connect *x = a;
  int fd = socket(x->at.ss_family, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
  if (fd < 0) { x->err = errno; return; }
  setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &(int){1}, sizeof(int));
  if (connect(fd, (struct sockaddr *)&x->at, x->len) && errno != EINPROGRESS) { x->err = errno; close(fd); return; }
  x->id = sock_new(rt_self(x->p), fd);
  if (!x->id) x->err = EMFILE;
}
static void sys_connected(void *a) {
  struct net *x = a;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  struct pollfd f = {s->fd, POLLOUT};
  socklen_t n = sizeof x->err;
  if (poll(&f, 1, 0) < 1) x->err = EAGAIN; else getsockopt(s->fd, SOL_SOCKET, SO_ERROR, &x->err, &n);
  pthread_mutex_unlock(&s->lock);
}
static void sys_gai(void *a) { struct connect *x = a; x->p->err = gai_strerror(x->fail); }
static NOINLINE int64_t rt_connect(Proc *p, int line, Str *host, int64_t port, int64_t ms) {
  struct connect x = {.p = p, .host = host, .port = port, .ask = rt_ask(p)};
  rt_wait_until(p, line, ms);
  rt_sys(p->w, sys_lookup, &x);
  if (x.err) { rt_errno(p, x.err); return 0; }
  if (!rt_answer_by(p, x.ask)) { rt_errno(p, ETIMEDOUT); return 0; }
  rt_get(p, &x.fail, 4);
  rt_get(p, &x.len, 4);
  rt_get(p, &x.at, sizeof x.at);
  rt_done_in(p);
  if (x.fail) { rt_sys(p->w, sys_gai, &x); return 0; }
  rt_sys(p->w, sys_connect, &x);
  if (x.err) { rt_errno(p, x.err); return 0; }
  struct net y = {.id = x.id, .dir = 1};
  if (sock_do(p, line, ms, &y, sys_connected)) return x.id;
  y.w = p->w;
  rt_sys(p->w, sys_close_net, &y);
  return 0;
}
static void sys_take(void *a) {
  struct net *x = a;
  pthread_mutex_lock(&own_lock);
  Sock *s = socks ? sock_get(x->id) : NULL;
  if (s) { own_unlink(s); own_link(s, x->pid); pthread_mutex_unlock(&s->lock); x->made = 1; }
  pthread_mutex_unlock(&own_lock);
}
static NOINLINE bool rt_take(Proc *p, int64_t id) {
  struct net x = {.id = id, .pid = rt_self(p)};
  rt_sys(p->w, sys_take, &x);
  return x.made;
}
static NOINLINE void rt_close(Proc *p, int64_t id) {
  struct net x = {.w = p->w, .id = id};
  rt_sys(p->w, sys_close_net, &x);
}
static void sys_port(void *a) {
  struct net *x = a;
  Sock *s = socks ? sock_get(x->id) : NULL;
  if (!s) return;
  struct sockaddr_storage at;
  socklen_t n = sizeof at;
  if (!getsockname(s->fd, (struct sockaddr *)&at, &n)) x->n = ntohs(at.ss_family == AF_INET6 ? ((struct sockaddr_in6 *)&at)->sin6_port : ((struct sockaddr_in *)&at)->sin_port);
  pthread_mutex_unlock(&s->lock);
}
static NOINLINE int64_t rt_port(Proc *p, int64_t id) {
  struct net x = {.id = id};
  rt_sys(p->w, sys_port, &x);
  return x.n;
}

// Open files are in the same table as sockets, so that they have an owner and are closed when it ends.
struct file { Proc *p; Str *roots, *path, *data; bool edit; uint64_t id; int64_t at, n; int err; char *out; };
static void sys_open(void *a) {
  struct file *x = a;
  char path[4096];
  struct fs f = {.roots = x->roots};
  struct stat st;
  if (!fs_name_ok(x->path->d, x->path->len)) { x->err = EINVAL; return; }
  memcpy(path, x->path->d, x->path->len);
  path[x->path->len] = 0;
  int fd = fs_open(&f, path, (x->edit ? O_RDWR | O_CREAT : O_RDONLY) | O_NONBLOCK | O_NOCTTY, x->edit ? 0666 : 0);
  if (fd < 0) { x->err = errno; return; }
  if (fstat(fd, &st)) x->err = errno; else if (!S_ISREG(st.st_mode)) x->err = S_ISDIR(st.st_mode) ? EISDIR : EINVAL;
  if (x->err) { close(fd); return; }
  x->id = sock_new(rt_self(x->p), fd);
  if (!x->id) x->err = EMFILE;
}
static NOINLINE int64_t rt_open(Proc *p, Str *roots, Str *path, bool edit) {
  struct file x = {.p = p, .roots = roots, .path = path, .edit = edit};
  rt_sys(p->w, sys_open, &x);
  if (x.err) rt_errno(p, x.err);
  return x.id;
}
static void sys_read_at(void *a) {
  struct file *x = a;
  struct stat st;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  int64_t want = x->n;
  x->n = 0;
  // No more room than there is to read, whatever was asked for.
  if (fstat(s->fd, &st)) x->err = errno;
  else if (x->at < st.st_size) {
    if (want > st.st_size - x->at) want = st.st_size - x->at;
    x->out = malloc(want ? want : 1);
    if (!x->out) rt_oom();
    while (x->n < want) {
      ssize_t n = pread(s->fd, x->out + x->n, want - x->n, x->at + x->n);
      if (n < 0 && errno == EINTR) continue;
      if (n < 0) x->err = errno;
      if (n <= 0) break;
      x->n += n;
    }
  }
  pthread_mutex_unlock(&s->lock);
}
static bool file_failed(Proc *p, struct file *x) {
  if (!x->err) return false;
  if (x->err == EBADF) p->err = "the file is closed, or only open for reading"; else rt_errno(p, x->err);
  return true;
}
static NOINLINE Str *rt_read_at(Proc *p, int line, int64_t id, int64_t at, int64_t n) {
  if (at < 0 || n < 0) PANIC(p, line, "a position and a length in a file cannot be negative");
  struct file x = {.id = id, .at = at, .n = n};
  rt_hand_over(p->w);
  rt_sys(p->w, sys_read_at, &x);
  if (x.err) rt_release(p->w, x.out);
  return file_failed(p, &x) ? NULL : rt_take_text(p, x.out, x.n);
}
static void sys_write_at(void *a) {
  struct file *x = a;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  for (int64_t done = 0; done < x->data->len;) {
    ssize_t n = pwrite(s->fd, x->data->d + done, x->data->len - done, x->at + done);
    if (n < 0 && errno == EINTR) continue;
    if (n < 0) { x->err = errno; break; }
    done += n;
  }
  pthread_mutex_unlock(&s->lock);
}
static NOINLINE bool rt_write_at(Proc *p, int line, int64_t id, int64_t at, Str *data) {
  if (at < 0) PANIC(p, line, "a position in a file cannot be negative");
  struct file x = {.id = id, .at = at, .data = data};
  rt_hand_over(p->w);
  rt_sys(p->w, sys_write_at, &x);
  return !file_failed(p, &x);
}
// 0: its size, 1: make it `n` long, 2: wait until the disk has it. -1 if that failed.
static void sys_file(void *a) {
  struct file *x = a;
  struct stat st;
  Sock *s = sock_get(x->id);
  if (!s) { x->err = EBADF; return; }
  int r = x->at == 0 ? fstat(s->fd, &st) : x->at == 1 ? ftruncate(s->fd, x->n) : fsync(s->fd);
  if (r) x->err = x->at == 1 && errno == EINVAL ? EBADF : errno; else x->n = x->at ? 0 : st.st_size;
  pthread_mutex_unlock(&s->lock);
}
static NOINLINE int64_t rt_file(Proc *p, int line, int64_t id, int64_t op, int64_t n) {
  if (n < 0) PANIC(p, line, "the size of a file cannot be negative");
  struct file x = {.id = id, .at = op, .n = n};
  rt_hand_over(p->w);
  rt_sys(p->w, sys_file, &x);
  return file_failed(p, &x) ? -1 : x.n;
}

// ---- Other programs ----

// Each gets a thread that feeds it, reads what it writes, and tells the process that waits once it has ended.
struct child { uint64_t pid; int64_t ask, deadline; char **argv; char *input; size_t ninput; };
struct output { char *d; size_t n, cap; };
static void child_free(struct child *c) {
  for (char **a = c->argv; a && *a; a++) free(*a);
  free(c->argv);
  free(c->input);
  free(c);
}
static bool child_read(int *fd, struct output *o) {
  if (o->cap - o->n < 65536) {
    o->cap = o->cap ? o->cap * 2 : 131072;
    o->d = realloc(o->d, o->cap);
    if (!o->d) rt_oom();
  }
  ssize_t n = read(*fd, o->d + o->n, o->cap - o->n);
  if (n > 0) o->n += n;
  if (n > 0 || (n < 0 && (errno == EINTR || errno == EAGAIN))) return true;
  close(*fd);
  *fd = -1;
  return false;
}
static int child_run(struct child *c, int *status, struct output *out) {
  extern char **environ;
  int fd[3][2] = {{-1, -1}, {-1, -1}, {-1, -1}}, err = 0;
  for (int i = 0; i < 3 && !err; i++) if (pipe2(fd[i], O_CLOEXEC)) err = errno;
  pid_t pid = 0;
  if (!err) {
    posix_spawn_file_actions_t f;
    posix_spawnattr_t a;
    sigset_t none, all;
    sigemptyset(&none);
    sigfillset(&all);
    posix_spawn_file_actions_init(&f);
    posix_spawnattr_init(&a);
    for (int i = 0; i < 3; i++) {
      // One that has the number already would keep its mark to be closed.
      int from = fd[i][i ? 1 : 0];
      posix_spawn_file_actions_adddup2(&f, from, i);
    }
    posix_spawnattr_setsigmask(&a, &none);
    posix_spawnattr_setsigdefault(&a, &all);
    posix_spawnattr_setflags(&a, POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF);
    err = posix_spawnp(&pid, c->argv[0], &f, &a, c->argv, environ);
    posix_spawn_file_actions_destroy(&f);
    posix_spawnattr_destroy(&a);
  }
  for (int i = 0; i < 3; i++) { int k = i ? 1 : 0; if (fd[i][k] >= 0) close(fd[i][k]); }
  int in = fd[0][1], from[2] = {fd[1][0], fd[2][0]};
  if (in >= 0) fcntl(in, F_SETFL, O_NONBLOCK);
  size_t sent = 0;
  bool ended = false;
  while (!err) {
    if (in >= 0 && sent == c->ninput) { close(in); in = -1; }
    // What it has started itself can keep these open, so its end is looked for as well.
    if (!ended && waitpid(pid, status, WNOHANG) == pid) ended = true;
    if (from[0] < 0 && from[1] < 0 && ended) break;
    struct pollfd q[3] = {{in, POLLOUT}, {from[0], POLLIN}, {from[1], POLLIN}};
    bool closed = from[0] < 0 && from[1] < 0;
    int n = poll(q, 3, closed ? 1 : ended ? 0 : 20);
    if (ended && n <= 0) break;
    if (n > 0 && in >= 0 && q[0].revents) {
      ssize_t n = write(in, c->input + sent, c->ninput - sent);
      if (n > 0) sent += n; else if (errno != EAGAIN && errno != EINTR) sent = c->ninput;  // it does not want more
    }
    for (int i = 0; n > 0 && i < 2; i++) if (from[i] >= 0 && q[i + 1].revents) child_read(&from[i], &out[i]);
    Proc *p = &procs[(uint32_t)c->pid];
    pthread_mutex_lock(&p->lock);
    bool gone = !p->alive || p->gen != c->pid >> 32;
    pthread_mutex_unlock(&p->lock);
    if (gone || rt_clock() >= c->deadline) err = ETIMEDOUT;
  }
  if (err && pid && !ended) { kill(pid, SIGKILL); while (waitpid(pid, status, 0) < 0 && errno == EINTR) {} }
  if (in >= 0) close(in);
  for (int i = 0; i < 2; i++) if (from[i] >= 0) close(from[i]);
  return err;
}
static void *child_thread(void *a) {
  struct child *c = a;
  struct output out[2] = {{0}};
  int status = 0;
  sigset_t s;
  sigemptyset(&s);
  sigaddset(&s, SIGPIPE);  // when it does not read its input
  pthread_sigmask(SIG_BLOCK, &s, NULL);
  int err = child_run(c, &status, out);
  int code = WIFSIGNALED(status) ? 128 + WTERMSIG(status) : WEXITSTATUS(status);
  size_t n = 16 + out[0].n + out[1].n, size = n + sizeof(Msg) <= 512 ? 512 : n + sizeof(Msg);
  Msg *m = malloc(size);
  if (!m) rt_oom();
  m->next = NULL;
  m->len = n;
  m->cap = size - sizeof(Msg);
  memcpy(m->data, &err, 4);
  memcpy(m->data + 4, &code, 4);
  memcpy(m->data + 8, &out[0].n, 8);
  if (out[0].n) memcpy(m->data + 16, out[0].d, out[0].n);
  if (out[1].n) memcpy(m->data + 16 + out[0].n, out[1].d, out[1].n);
  free(out[0].d);
  free(out[1].d);
  rt_give(io_worker, c->pid, c->ask, m);
  rt_wake();
  child_free(c);
  return NULL;
}
struct run { Proc *p; Str *name, *args, *input; int64_t ask, deadline; int err; };
static bool rt_thread(void *(*f)(void *), void *arg) {
  pthread_attr_t at;
  pthread_t t;
  pthread_attr_init(&at);
  pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
  pthread_attr_setstacksize(&at, 256 * 1024);
  bool ok = !pthread_create(&t, &at, f, arg);
  pthread_attr_destroy(&at);
  return ok;
}
static void sys_run(void *a) {
  struct run *x = a;
  if (!x->name->len || memchr(x->name->d, 0, x->name->len)) { x->err = EINVAL; return; }
  fflush(stdout);
  struct child *c = calloc(1, sizeof *c);
  size_t n = 1;
  for (int64_t i = 0; i < x->args->len; i++) n += !x->args->d[i];
  if (c) { c->argv = calloc(n + 1, sizeof *c->argv); c->input = malloc(x->input->len + 1); }
  if (!c || !c->argv || !c->input) rt_oom();
  *c = (struct child){rt_self(x->p), x->ask, x->deadline, c->argv, c->input, x->input->len};
  memcpy(c->input, x->input->d, x->input->len);
  c->argv[0] = strndup(x->name->d, x->name->len);
  const char *s = x->args->d;
  for (size_t i = 1; i < n; i++) { c->argv[i] = strdup(s); s += strlen(s) + 1; }
  for (size_t i = 0; i < n; i++) if (!c->argv[i]) rt_oom();
  if (!rt_thread(child_thread, c)) { x->err = EAGAIN; child_free(c); }
}
// Each argument ends in a zero byte. Gives "code length", a line break, and then both outputs.
static NOINLINE Str *rt_run(Proc *p, int line, Str *name, Str *args, Str *input, int64_t ms) {
  rt_wait_until(p, line, ms);
  struct run x = {p, name, args, input, rt_ask(p), p->deadline};
  rt_sys(p->w, sys_run, &x);
  if (x.err) { rt_errno(p, x.err); return NULL; }
  p->deadline = INT64_MAX - 1;  // the thread looks at the time
  rt_answer_by(p, x.ask);
  int err, code;
  int64_t n;
  rt_get(p, &err, 4);
  rt_get(p, &code, 4);
  rt_get(p, &n, 8);
  Str *r = NULL;
  if (err == ETIMEDOUT) p->err = "it did not end in time";
  else if (err) rt_errno(p, err);
  else {
    // By hand, since a small stack is too small for snprintf.
    char head[32];
    int at = sizeof head;
    head[--at] = '\n';
    do head[--at] = '0' + n % 10; while (n /= 10);
    head[--at] = ' ';
    do head[--at] = '0' + code % 10; while (code /= 10);
    int64_t rest = p->in->len - 16, h = sizeof head - at;
    r = rt_str(p, h + rest);
    memcpy(r->d, head + at, h);
    rt_get(p, r->d + h, rest);
  }
  rt_done_in(p);
  return r;
}

// ---- Signals ----

// The workers block these, so that one never has to run on the small stack of a process. They come to the thread of the
// monitor, which only takes note of them, and a thread of their own then wakes who waits for them.
static const int sig_all[] = {SIGINT, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2, SIGWINCH};
static _Atomic uint64_t sig_got;
static sem_t sig_sem;
static pthread_mutex_t sig_lock = PTHREAD_MUTEX_INITIALIZER;
struct sig_wait { struct sig_wait *next; uint64_t pid, mask; int64_t ask; };
static struct sig_wait *sig_waits;
static uint64_t sig_caught, sig_kept;  // which are not left to the system any more, and which nobody has got yet
static void sig_block(int how) {
  sigset_t s;
  sigemptyset(&s);
  for (size_t i = 0; i < sizeof sig_all / sizeof *sig_all; i++) sigaddset(&s, sig_all[i]);
  pthread_sigmask(how, &s, NULL);
}
static void sig_handler(int s) {
  int e = errno;
  atomic_fetch_or(&sig_got, (uint64_t)1 << s);
  sem_post(&sig_sem);
  errno = e;
}
// Gives what came to those that wait for it. Needs sig_lock.
static void sig_share(Worker *w) {
  uint64_t taken = 0;
  for (struct sig_wait **at = &sig_waits; *at;) {
    struct sig_wait *x = *at;
    Proc *t = &procs[(uint32_t)x->pid];
    pthread_mutex_lock(&t->lock);
    bool there = t->alive && t->gen == x->pid >> 32 && t->ask == x->ask;
    pthread_mutex_unlock(&t->lock);
    uint64_t hit = x->mask & sig_kept;
    if (there && !hit) { at = &x->next; continue; }
    if (there) {
      hit &= -hit;
      taken |= hit;
      Msg *m = rt_note(8);
      memcpy(m->data, &hit, 8);
      m->len = 8;
      rt_give(w, x->pid, x->ask, m);
    }
    *at = x->next;
    free(x);
  }
  sig_kept &= ~taken;
}
static void *sig_thread(void *arg) {
  for (;;) {
    while (sem_wait(&sig_sem)) {}
    pthread_mutex_lock(&sig_lock);
    sig_kept |= atomic_exchange(&sig_got, 0);
    sig_share(io_worker);
    pthread_mutex_unlock(&sig_lock);
    rt_wake();
  }
  return arg;
}
static void sys_signal(void *a) {
  struct sig_wait *x = a, *n = malloc(sizeof *n);
  if (!n) rt_oom();
  pthread_mutex_lock(&sig_lock);
  if (!sig_caught) { sem_init(&sig_sem, 0, 0); if (!rt_thread(sig_thread, NULL)) rt_oom(); }
  for (int s = 1; s < 64; s++) {
    if (!(x->mask & ~sig_caught & (uint64_t)1 << s)) continue;
    struct sigaction h = {.sa_handler = sig_handler, .sa_flags = SA_RESTART};
    sigaction(s, &h, NULL);
  }
  sig_caught |= x->mask;
  *n = *x;
  n->next = sig_waits;
  sig_waits = n;
  sig_share(x->next ? (Worker *)x->next : NULL);
  pthread_mutex_unlock(&sig_lock);
}
static NOINLINE int64_t rt_signal(Proc *p, int64_t mask) {
  struct sig_wait x = {(void *)p->w, rt_self(p), mask, rt_ask(p)};
  rt_sys(p->w, sys_signal, &x);
  p->deadline = INT64_MAX - 1;
  rt_answer_by(p, x.ask);
  int64_t got;
  rt_get(p, &got, 8);
  rt_done_in(p);
  return __builtin_ctzll(got);
}

// Lines from the input of the program. What was read too much stays here for the next call.
static pthread_mutex_t input_lock = PTHREAD_MUTEX_INITIALIZER;
static char *input;
static size_t input_at, input_len, input_cap;
static bool input_end;
static uint64_t input_sock;
struct line { uint64_t pid; char *out; size_t n; int state; };  // 0: wait, 1: a line, 2: the end
static void sys_line(void *a) {
  struct line *x = a;
  pthread_mutex_lock(&input_lock);
  if (!input_sock) input_sock = sock_new(0, dup(0));  // belongs to main, so it stays
  for (;;) {
    char *from = input + input_at, *nl = input_len > input_at ? memchr(from, '\n', input_len - input_at) : NULL;
    if (nl || (input_end && input_len > input_at)) {
      x->n = nl ? (size_t)(nl - from) : input_len - input_at;
      x->out = malloc(x->n + 1);
      if (!x->out) rt_oom();
      memcpy(x->out, from, x->n);
      input_at += x->n + (nl != NULL);
      x->state = 1;
      break;
    }
    if (input_end) { x->state = 2; break; }
    struct pollfd f = {0, POLLIN};
    if (poll(&f, 1, 0) < 1) break;
    if (input_at) { memmove(input, input + input_at, input_len - input_at); input_len -= input_at; input_at = 0; }
    if (input_cap - input_len < 65536) {
      input_cap = input_cap ? input_cap * 2 : 131072;
      input = realloc(input, input_cap);
      if (!input) rt_oom();
    }
    ssize_t n = read(0, input + input_len, 65536);
    if (n > 0) input_len += n; else if (!n || errno != EINTR) input_end = true;
  }
  pthread_mutex_unlock(&input_lock);
}
static NOINLINE Str *rt_line(Proc *p, int line) {
  for (;;) {
    struct line x = {rt_self(p)};
    rt_sys(p->w, sys_line, &x);
    if (x.state == 1) return rt_take_text(p, x.out, x.n);
    if (x.state == 2) return NULL;
    p->deadline = INT64_MAX - 1;
    int e = sock_wait(p, line, input_sock, 0);
    if (e == EBUSY) PANIC(p, line, "another process is waiting for the input already");
  }
}

static void *rt_worker(void *arg) {
  Worker *w = arg;
  tl_worker = w;
  FIBER_SELF(w);
  for (;;) {
    Proc *p = rt_next(w);
    p->w = w;
    tl_proc = p;
    w->in_proc = true;
    atomic_store_explicit(&w->cur, p, memory_order_relaxed);
    atomic_store_explicit(&w->switches, atomic_load_explicit(&w->switches, memory_order_relaxed) + 1, memory_order_release);
    FIBER_TO(p->fiber);
    rt_switch(&w->sp, p->sp);
    w->in_proc = false;
    // The process is off its stack now, so it is safe to let another worker have it.
    switch (p->action) {
      case DO_YIELD:
        rt_ready(w, p);
        break;
      case DO_PANIC: p->crashed = true; rt_report(p);  // fall through
      case DO_EXIT: rt_end(w, p); break;
      case DO_WAIT:
      case DO_ASK:
      case DO_SLEEP: {
        pthread_mutex_lock(&p->lock);
        bool again = (p->action == DO_WAIT && p->head) || (p->action == DO_ASK && p->answer) || p->killed;
        if (!again) {
          p->wait_id++;
          if (p->deadline != INT64_MAX) timer_add(p);
          p->state = p->action == DO_WAIT ? WAITING : p->action == DO_ASK ? ASKING : SLEEPING;
        }
        pthread_mutex_unlock(&p->lock);
        if (again) rt_ready(w, p);
      }
    }
  }
  return NULL;
}
// Looks after the workers from a thread of its own: finds the ones that have been in the same process for a while
// although others wait. It first lets the other workers take those, and after a millisecond ends the turn.
static void *rt_monitor_thread(void *arg) {
  static uint64_t seen[256];
  static int same[256];
  if (!arg) sig_block(SIG_UNBLOCK);
  long pause = 250000;
  bool helper = false;
  for (;;) {
    struct timespec t = {0, pause};
    nanosleep(&t, NULL);
    if (unlikely(!helper && __atomic_load_n(&mem_want, __ATOMIC_RELAXED))) {
      pthread_t t;
      helper = true;
      if (!arg) sig_block(SIG_BLOCK);
      if (!pthread_create(&t, NULL, rt_mem_thread, NULL)) pthread_detach(t);
      if (!arg) sig_block(SIG_UNBLOCK);
    }
    if (atomic_load(&idle) == nworkers) {
      pthread_mutex_lock(&idle_lock);
      while (atomic_load(&idle) == nworkers) pthread_cond_wait(&monitor_cond, &idle_lock);
      pthread_mutex_unlock(&idle_lock);
      pause = 250000;
      continue;
    }
    bool waiting = false;
    // Timers and the network are looked after between two processes, so those count as waiting too.
    bool due = atomic_load(&next_deadline) <= rt_clock() || atomic_load(&io_worker->len) > 0;
    for (int i = 0; i < nworkers; i++) {
      Worker *w = &workers[i];
      uint64_t n = atomic_load_explicit(&w->switches, memory_order_acquire);
      if (n != seen[i]) { seen[i] = n; same[i] = 0; continue; }
      bool queue = atomic_load(&w->len) > 0;
      if (!queue && !due && !__atomic_load_n(&w->next, __ATOMIC_RELAXED)) { same[i] = 0; continue; }
      waiting = true;
      if (queue) rt_call_help(w);
      else if (due) rt_wake();  // a call of C does not end its turn, while the other workers sleep
      Proc *p = atomic_load_explicit(&w->cur, memory_order_relaxed);
      if (++same[i] >= 4 && p) __atomic_store_n(&p->stack_limit, PREEMPT, __ATOMIC_SEQ_CST);  // at worst a turn is lost
    }
    pause = waiting ? 250000 : pause < 2000000 ? pause + 50000 : pause;
  }
  return arg;
}
// Ends the program, with all of its processes.
static void sys_exit(void *a) { fflush(stdout); _exit(*(int *)a); }
static NOINLINE __attribute__((cold, noreturn)) void rt_exit(Proc *p, int line, int64_t code) {
  if (code < 0 || code > 255) PANIC(p, line, "exit() needs a number from 0 to 255");
  int c = code;
  rt_sys(p->w, sys_exit, &c);
  __builtin_unreachable();
}
static void rt_init(void) {
  rt_chars_init();
  if (getrandom(hash_seed, sizeof hash_seed, 0) != sizeof hash_seed) { perror("getrandom"); _exit(1); }
  procs = rt_reserve(MAX_PROCS * sizeof(Proc), true);
  small_stacks = rt_reserve((size_t)MAX_PROCS * SMALL_STACK, true);
  stacks = rt_reserve((size_t)MAX_PROCS * STACK_SIZE, false);
  free_slots = rt_reserve(MAX_PROCS * sizeof *free_slots, false);
  free_bigs = rt_reserve(MAX_PROCS * sizeof *free_bigs, false);
  const char *n = getenv("SKEIN_WORKERS");
  nworkers = n ? atoi(n) : (int)sysconf(_SC_NPROCESSORS_ONLN);
  if (nworkers < 1) nworkers = 1;
  if (nworkers > 256) nworkers = 256;
  workers = aligned_alloc(64, (nworkers + 1) * sizeof(Worker));
  if (!workers) rt_oom();
  memset(workers, 0, (nworkers + 1) * sizeof(Worker));
  io_worker = &workers[nworkers];
  pthread_condattr_t a;
  pthread_condattr_init(&a);
  pthread_condattr_setclock(&a, CLOCK_MONOTONIC);
  pthread_cond_init(&idle_cond, &a);
  pthread_cond_init(&monitor_cond, NULL);
}
static _Atomic bool rt_running;
static void rt_main(int argc, char **argv, void (*entry)(Proc *)) {
  // Freed memory is used again, instead of going back to the kernel and coming from there every time.
  mallopt(M_MMAP_THRESHOLD, 32 << 20);
  mallopt(M_TRIM_THRESHOLD, 64 << 20);
  rt_argc = argc;
  rt_argv = argv;
  rt_init();
  rt_running = true;
  sig_block(SIG_BLOCK);
  rt_ready(&workers[0], rt_new(&workers[0], entry, "main", NULL, true, 0));
  for (int i = 0; i < nworkers; i++) {
    pthread_t t;
    if (pthread_create(&t, NULL, i ? rt_worker : rt_monitor_thread, i ? &workers[i] : NULL)) { fprintf(stderr, "could not start a thread\n"); _exit(1); }
  }
  rt_worker(&workers[0]);
}

// In a library there is no main, so the first call starts the threads. All signals are left to the program around it.
static pthread_once_t host_once = PTHREAD_ONCE_INIT;
static void rt_library(void) {
  if (rt_running) return;
  rt_init();
  nused = 1;  // the first process would be main, with which everything ends
  sigset_t all, old;
  sigfillset(&all);
  pthread_sigmask(SIG_SETMASK, &all, &old);
  for (int i = -1; i < nworkers; i++) {
    pthread_t t;
    if (pthread_create(&t, NULL, i < 0 ? rt_monitor_thread : rt_worker, i < 0 ? workers : &workers[i])) rt_wrong_call("could not start a thread");
    pthread_detach(t);
  }
  pthread_sigmask(SIG_SETMASK, &old, NULL);
}
static void host_entry(Proc *p) {
  struct host *h;
  rt_get(p, &h, sizeof h);
  rt_done_in(p);
  rt_call_in(rt_rsp - 256, h->run, h->arg, p);
}
// A call of an exported function. From within a process it is part of that. From any other thread it becomes a process, for
// whose end the thread waits.
static void rt_enter(void (*run)(void *), void *arg, const char *name) {
  if (tl_worker) {
    if (!tl_worker->in_proc) rt_wrong_call("what frees a value from C cannot call an `export function`");
    rt_call_back(run, arg);
    return;
  }
  pthread_once(&host_once, rt_library);
  static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
  struct host_end x = {{PTHREAD_MUTEX_INITIALIZER, PTHREAD_COND_INITIALIZER, false, run, arg}, false, host_error};
  Monitor *n = malloc(sizeof *n);
  Msg *m = rt_note(8);
  struct host *h = &x.h;
  if (!n) rt_oom();
  memcpy(m->data, &h, sizeof h);
  m->len = sizeof h;
  pthread_mutex_lock(&lock);
  Proc *p = rt_new(io_worker, host_entry, name, m, true, 0);
  pthread_mutex_unlock(&lock);
  if (!p) {
    free(n);
    free(m);
    host_failed = true;
    strcpy(host_error, "too many processes");
    return;
  }
  *n = (Monitor){NULL, 0, (Msg *)&x, END_HOST};
  p->monitors = n;
  rt_ready(io_worker, p);
  rt_wake();
  pthread_mutex_lock(&h->lock);
  while (!h->done) pthread_cond_wait(&h->cond, &h->lock);
  pthread_mutex_unlock(&h->lock);
  host_failed = x.failed;
}
#ifdef SKEIN_ERROR
__attribute__((visibility("default"))) const char *SKEIN_ERROR(void) { return host_failed ? host_error : NULL; }
#endif
