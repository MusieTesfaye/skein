#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
typedef struct { int n; int64_t sum; } Counter;
static int open_counters;
Counter *counter_new(int start) {
  if (start < 0) return NULL;
  Counter *c = calloc(1, sizeof *c);
  c->n = 0; c->sum = start;
  __atomic_add_fetch(&open_counters, 1, __ATOMIC_SEQ_CST);
  return c;
}
void counter_free(Counter *c) { free(c); __atomic_sub_fetch(&open_counters, 1, __ATOMIC_SEQ_CST); }
int counters_open(void) { return __atomic_load_n(&open_counters, __ATOMIC_SEQ_CST); }
int64_t counter_add(Counter *c, int64_t by) { c->n++; return c->sum += by; }
int is_null(const void *p) { return p == NULL; }
int same(const Counter *a, const Counter *b) { return a == b; }
int8_t small(int8_t a, uint8_t b, int16_t c, uint16_t d, uint32_t e, uint64_t f) { return (int8_t)(a + b + c + d + (int)e + (int)f); }
float half(float x, double y) { return (float)(x * y); }
_Bool flip(_Bool b) { return !b; }
const char *greet(const char *name) { static __thread char b[64]; snprintf(b, sizeof b, "hello %s", name ? name : "nobody"); return b; }
const char *nothing(void) { return NULL; }
uint32_t zeros(const char *d, uint64_t n) { uint32_t z = 0; for (uint64_t i = 0; i < n; i++) z += d[i] == 0; return z; }
int64_t deep(int64_t n) { volatile char pad[512]; pad[0] = (char)n; return n == 0 ? pad[0] : 1 + deep(n - 1); }
int64_t many(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, int64_t g, int64_t h, double i) { return a + b * 2 + c * 3 + d * 4 + e * 5 + f * 6 + g * 7 + h * 8 + (int64_t)i; }
