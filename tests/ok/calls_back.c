// C that calls functions of the program, during a call and also later, from threads of its own.
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
int64_t square(int64_t x);
char *shout(const char *s, _Bool twice);
char *maybe(const char *s);
int32_t slow(int32_t ms);
uint8_t shift(uint8_t a, float f);
void note(const char *s);
int64_t total(void);
int64_t each(const int64_t *d, int64_t n, int64_t (*f)(int64_t)) { int64_t s = 0; for (int64_t i = 0; i < n; i++) s += f(i + (d ? d[i] : 0)); return s; }
int32_t words(const char *s, _Bool (*f)(const char *, int32_t)) {
  char b[64]; int32_t n = 0; snprintf(b, sizeof b, "%s", s);
  for (char *save, *w = strtok_r(b, " ", &save); w; w = strtok_r(NULL, " ", &save)) if (!f(w, n++)) break;
  return n;
}
int64_t twice(int64_t (*f)(int64_t), int64_t (*g)(int64_t)) { return f(1) * 100 + g(2); }
double direct(void) {
  char *a = shout("hey", 1), *b = maybe("x"), *c = maybe(NULL);
  double r = square(7) + strlen(a) + strlen(b) + (c == NULL) + shift(3, 0.5f);
  free(a); free(b);
  return r;
}
static void *run(void *a) { int64_t s = 0; for (int i = 0; i < 200; i++) s += square(i); s += slow(5); note("t"); *(int64_t *)a = s; return NULL; }
int64_t threads(int32_t n) {
  pthread_t t[16]; int64_t r[16], s = 0;
  for (int i = 0; i < n; i++) pthread_create(&t[i], NULL, run, &r[i]);
  for (int i = 0; i < n; i++) { pthread_join(t[i], NULL); s += r[i]; }
  return s;
}
