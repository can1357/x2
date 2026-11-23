#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <unistd.h>

#define ID(T, N) T id_##N(T x) { return x; }
ID(char, char) ID(int8_t, i8) ID(uint8_t, u8) ID(int16_t, i16) ID(uint16_t, u16) ID(int32_t, i32) ID(uint32_t, u32)
ID(int64_t, i64) ID(uint64_t, u64) ID(float, f32) ID(double, f64) ID(bool, bool) ID(void *, ptr) ID(const char *, cstr)
int32_t add_i32(int32_t a, int32_t b) { return a + b; }
double add_f64(double a, double b) { return a + b; }
float add_f32(float a, float b) { return a + b; }
int64_t add_i64(int64_t a, int64_t b) { return a + b; }
static int counter;
void bump(void) { counter++; }
int32_t get_counter(void) { return counter; }
const char *hello(void) { return "hello, world"; }
const char *nullstr(void) { return 0; }
const char *latin1(void) { return "caf\xe9"; }
const char *utf8(void) { return "caf\xc3\xa9 \xf0\x9f\x98\x80"; }
uint64_t str_len(const char *s) { return s ? strlen(s) : 999; }
uint64_t sum_bytes(const uint8_t *p, uint64_t n) { uint64_t s = 0; for (uint64_t i = 0; i < n; i++) s += p[i]; return s; }
void fill_bytes(uint8_t *p, uint64_t n, uint8_t v) { memset(p, v, n); }
void *make_buf(uint64_t n) { uint8_t *p = malloc(n); for (uint64_t i = 0; i < n; i++) p[i] = (uint8_t)i; return p; }
void free_buf(void *p) { free(p); }
static int freed;
void dealloc(void *p, void *ctx) { freed++; free(p); (void)ctx; }
void *dealloc_ptr(void) { return (void *)dealloc; }
int32_t freed_count(void) { return freed; }
int64_t sum12(int32_t a, int64_t b, double c, float d, int8_t e, uint8_t f, int16_t g, uint16_t h, uint32_t i, uint64_t j, bool k, double l) {
  return a + b + (int64_t)c + (int64_t)d + e + f + g + h + i + j + k + (int64_t)l;
}
int32_t call_i32(int32_t (*cb)(int32_t, int32_t), int32_t a, int32_t b) { return cb(a, b); }
double call_f64(double (*cb)(double), double a) { return cb(a); }
void call_void(void (*cb)(void)) { cb(); }
bool call_bool(bool (*cb)(bool), bool a) { return cb(a); }
const char *call_cstr(const char *(*cb)(const char *), const char *s) { return cb(s); }
int64_t call_i64(int64_t (*cb)(int64_t), int64_t a) { return cb(a); }
uint64_t call_u64(uint64_t (*cb)(uint64_t), uint64_t a) { return cb(a); }
void *call_ptr(void *(*cb)(void *), void *a) { return cb(a); }
int32_t call_twice(int32_t (*cb)(int32_t, int32_t)) { int32_t r = cb(1, 2); return r + cb(3, 4); }
static void *thread_main(void *arg) { void (**pp)(int32_t) = arg; usleep(1000); (*pp)(7); return 0; }
static void (*thread_cb)(int32_t);
void call_from_thread(void (*cb)(int32_t)) { pthread_t t; thread_cb = cb; pthread_create(&t, 0, thread_main, &thread_cb); pthread_join(t, 0); }
void call_async(void (*cb)(int32_t), int32_t v) { cb(v); }
static int cb_count;
int32_t call_n(int32_t (*cb)(int32_t), int32_t n) { int32_t s = 0; for (int32_t i = 0; i < n; i++) s += cb(i); return s; }
void store_cb(void (*cb)(int32_t)) { thread_cb = cb; }
void fire_stored(int32_t v) { if (thread_cb) thread_cb(v); }
uint64_t sum_view(const uint8_t *p, uint64_t n) { return sum_bytes(p, n); }
