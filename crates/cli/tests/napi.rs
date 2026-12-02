//! Node-API end to end: a C addon built against `crates/napi/include` with the system C
//! compiler, loaded through `require`, `process.dlopen` and `import` (which Bun refuses), exercising functions
//! and classes, wraps and finalizers, references, exceptions, strings, numbers, `BigInt`s,
//! buffers, promises settled from async work, thread-safe functions called from another
//! thread, the libuv loop, type tags, instance data and cleanup hooks. Each script runs in
//! the interpreter, the baseline tier, the tracing JIT (hot loops through the C calls) and
//! under `--gc-verify`.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

const ADDON: &str = r#"
#include <node_api.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <uv.h>

#define CHECK(call) do { napi_status s_ = (call); if (s_ != napi_ok) { \
    const napi_extended_error_info* info_; napi_get_last_error_info(env, &info_); \
    char m_[256]; snprintf(m_, sizeof m_, "%s failed: %d %s", #call, s_, info_->error_message ? info_->error_message : ""); \
    napi_throw_error(env, "CHECK", m_); return NULL; } } while (0)

static napi_value args1(napi_env env, napi_callback_info info, napi_value* out) {
    size_t argc = 1;
    napi_value self;
    napi_get_cb_info(env, info, &argc, out, &self, NULL);
    return self;
}

static napi_value add(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2];
    CHECK(napi_get_cb_info(env, info, &argc, argv, NULL, NULL));
    double a, b;
    CHECK(napi_get_value_double(env, argv[0], &a));
    CHECK(napi_get_value_double(env, argv[1], &b));
    napi_value result;
    CHECK(napi_create_double(env, a + b, &result));
    return result;
}

static napi_value nested_handles(napi_env env, napi_callback_info info) {
    napi_value fn, receiver, inner, escaped, discarded;
    args1(env, info, &fn);
    CHECK(napi_get_global(env, &receiver));
    napi_escapable_handle_scope scope;
    CHECK(napi_open_escapable_handle_scope(env, &scope));
    // Force a chunk rollover. The escaped object lives in the parent mark,
    // even after the child closes and a nested call collects.
    for (int i = 0; i < 1200; ++i) CHECK(napi_create_object(env, &inner));
    CHECK(napi_set_named_property(env, inner, "saved", fn));
    CHECK(napi_escape_handle(env, scope, inner, &escaped));
    CHECK(napi_close_escapable_handle_scope(env, scope));
    CHECK(napi_call_function(env, receiver, fn, 0, NULL, &discarded));
    return escaped;
}

static napi_value this_and_target(napi_env env, napi_callback_info info) {
    napi_value self, target, result, is_new;
    CHECK(napi_get_cb_info(env, info, NULL, NULL, &self, NULL));
    CHECK(napi_get_new_target(env, info, &target));
    CHECK(napi_get_boolean(env, target != NULL, &is_new));
    if (target != NULL) {
        CHECK(napi_set_named_property(env, self, "constructed", is_new));
        return NULL;
    }
    CHECK(napi_create_object(env, &result));
    CHECK(napi_set_named_property(env, result, "isNew", is_new));
    CHECK(napi_set_named_property(env, result, "self", self ? self : result));
    return result;
}

static napi_value throw_error(napi_env env, napi_callback_info info) {
    napi_throw_range_error(env, "E_CODE", "bad range");
    return NULL;
}

static napi_value call_catching(napi_env env, napi_callback_info info) {
    napi_value fn, global, result, exception, message;
    args1(env, info, &fn);
    CHECK(napi_get_global(env, &global));
    napi_status status = napi_call_function(env, global, fn, 0, NULL, &result);
    bool pending;
    CHECK(napi_is_exception_pending(env, &pending));
    if (status != napi_pending_exception || !pending) {
        napi_throw_error(env, NULL, "expected a pending exception");
        return NULL;
    }
    CHECK(napi_get_and_clear_last_exception(env, &exception));
    CHECK(napi_get_named_property(env, exception, "message", &message));
    return message;
}

static napi_value strings(napi_env env, napi_callback_info info) {
    napi_value arg, out, utf16, latin1;
    args1(env, info, &arg);
    char buf[64];
    size_t len;
    CHECK(napi_get_value_string_utf8(env, arg, NULL, 0, &len));
    if (len != 7) { napi_throw_error(env, NULL, "utf8 length"); return NULL; }
    CHECK(napi_get_value_string_utf8(env, arg, buf, 4, &len));
    if (len != 3 || strcmp(buf, "h\xc3\xa9") != 0) { napi_throw_error(env, NULL, "utf8 truncation must keep whole characters"); return NULL; }
    char16_t units[16];
    CHECK(napi_get_value_string_utf16(env, arg, units, 4, &len));
    if (len != 3 || units[2] != 0xd83d || units[3] != 0) { napi_throw_error(env, NULL, "partial UTF-16 surrogate"); return NULL; }
    CHECK(napi_get_value_string_latin1(env, arg, buf, 5, &len));
    if (len != 4 || (unsigned char)buf[2] != 0x3d || buf[3] != 0 || buf[4] != 0) { napi_throw_error(env, NULL, "low bytes of UTF-16"); return NULL; }
    CHECK(napi_get_value_string_utf16(env, arg, units, 16, &len));
    CHECK(napi_create_string_utf16(env, units, len, &utf16));
    CHECK(napi_create_string_latin1(env, "caf\xe9", NAPI_AUTO_LENGTH, &latin1));
    CHECK(napi_create_array_with_length(env, 2, &out));
    CHECK(napi_set_element(env, out, 0, utf16));
    CHECK(napi_set_element(env, out, 1, latin1));
    return out;
}

// [argc, this, first argument]: what a call passed, as napi_get_cb_info reports it.
static napi_value arg_info(napi_env env, napi_callback_info info) {
    size_t argc = 4;
    napi_value argv[4], self, out, count;
    CHECK(napi_get_cb_info(env, info, &argc, argv, &self, NULL));
    CHECK(napi_create_array_with_length(env, 3, &out));
    CHECK(napi_create_uint32(env, (uint32_t)argc, &count));
    CHECK(napi_set_element(env, out, 0, count));
    CHECK(napi_set_element(env, out, 1, self));
    CHECK(napi_set_element(env, out, 2, argv[0]));
    return out;
}

// [UTF-8 length, the string read back through a buffer of `size` bytes].
static napi_value utf8_echo(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2], out, length, text;
    CHECK(napi_get_cb_info(env, info, &argc, argv, NULL, NULL));
    uint32_t size;
    CHECK(napi_get_value_uint32(env, argv[1], &size));
    char buf[256];
    memset(buf, 0x7f, sizeof buf);
    size_t total, written;
    CHECK(napi_get_value_string_utf8(env, argv[0], NULL, 0, &total));
    CHECK(napi_get_value_string_utf8(env, argv[0], buf, size, &written));
    if (size != 0 && buf[written] != 0) { napi_throw_error(env, NULL, "utf8 terminator"); return NULL; }
    CHECK(napi_create_uint32(env, (uint32_t)total, &length));
    CHECK(napi_create_string_utf8(env, buf, written, &text));
    CHECK(napi_create_array_with_length(env, 2, &out));
    CHECK(napi_set_element(env, out, 0, length));
    CHECK(napi_set_element(env, out, 1, text));
    return out;
}

static napi_value bigints(napi_env env, napi_callback_info info) {
    napi_value arg, result;
    args1(env, info, &arg);
    int sign;
    size_t count = 4;
    uint64_t words[4];
    CHECK(napi_get_value_bigint_words(env, arg, &sign, &count, words));
    words[0] += 1;
    CHECK(napi_create_bigint_words(env, sign, count, words, &result));
    return result;
}

static napi_value buffers(napi_env env, napi_callback_info info) {
    napi_value arg, out, ab, typed;
    args1(env, info, &arg);
    void* data;
    size_t length;
    napi_value input_buffer;
    napi_typedarray_type type;
    size_t offset, buffer_length, typed_length;
    void* typed_data;
    CHECK(napi_get_typedarray_info(env, arg, &type, &typed_length, &typed_data, &input_buffer, &offset));
    CHECK(napi_get_buffer_info(env, arg, &data, &length));
    void* buffer_data;
    CHECK(napi_get_arraybuffer_info(env, input_buffer, &buffer_data, &buffer_length));
    if (type != napi_uint8_array || buffer_length != 3 || offset != 0 ||
        typed_length != length || typed_data != data || buffer_data != data) {
        napi_throw_error(env, NULL, "typed array backing mismatch");
        return NULL;
    }
    unsigned sum = 0;
    for (size_t i = 0; i < length; i++) sum += ((unsigned char*)data)[i];
    void* copy;
    CHECK(napi_create_buffer_copy(env, length, data, &copy, &out));
    ((unsigned char*)copy)[0] = (unsigned char)sum;
    CHECK(napi_create_arraybuffer(env, 8, &data, &ab));
    ((int32_t*)data)[1] = 77;
    CHECK(napi_create_typedarray(env, napi_int32_array, 2, ab, 0, &typed));
    napi_value pair;
    CHECK(napi_create_array(env, &pair));
    CHECK(napi_set_element(env, pair, 0, out));
    CHECK(napi_set_element(env, pair, 1, typed));
    CHECK(napi_set_element(env, pair, 2, input_buffer));
    return pair;
}

static int finalized = 0;
static void finalize_counter(napi_env env, void* data, void* hint) { finalized++; free(data); }

static napi_value external_buffer(napi_env env, napi_callback_info info) {
    char* bytes = malloc(3);
    memcpy(bytes, "abc", 3);
    napi_value result;
    CHECK(napi_create_external_buffer(env, 3, bytes, finalize_counter, NULL, &result));
    return result;
}

static napi_value finalized_count(napi_env env, napi_callback_info info) {
    napi_value result;
    CHECK(napi_create_int32(env, finalized, &result));
    return result;
}

typedef struct { int value; } Counter;

static napi_value counter_new(napi_env env, napi_callback_info info) {
    napi_value self, arg;
    size_t argc = 1;
    CHECK(napi_get_cb_info(env, info, &argc, &arg, &self, NULL));
    Counter* counter = malloc(sizeof *counter);
    counter->value = 0;
    if (argc > 0) CHECK(napi_get_value_int32(env, arg, &counter->value));
    CHECK(napi_wrap(env, self, counter, finalize_counter, NULL, NULL));
    return self;
}

static Counter* unwrap_counter(napi_env env, napi_callback_info info) {
    napi_value self;
    napi_get_cb_info(env, info, NULL, NULL, &self, NULL);
    void* counter = NULL;
    napi_unwrap(env, self, &counter);
    return counter;
}

static napi_value counter_inc(napi_env env, napi_callback_info info) {
    Counter* counter = unwrap_counter(env, info);
    if (!counter) return NULL;
    counter->value++;
    napi_value result;
    CHECK(napi_create_int32(env, counter->value, &result));
    return result;
}

static napi_value counter_get(napi_env env, napi_callback_info info) {
    Counter* counter = unwrap_counter(env, info);
    if (!counter) return NULL;
    napi_value result;
    CHECK(napi_create_int32(env, counter->value, &result));
    return result;
}

static napi_value counter_set(napi_env env, napi_callback_info info) {
    napi_value arg;
    args1(env, info, &arg);
    Counter* counter = unwrap_counter(env, info);
    if (!counter) return NULL;
    CHECK(napi_get_value_int32(env, arg, &counter->value));
    return NULL;
}

static napi_ref weak_ref = NULL;

static napi_value make_weak(napi_env env, napi_callback_info info) {
    napi_value arg;
    args1(env, info, &arg);
    if (weak_ref) napi_delete_reference(env, weak_ref);
    CHECK(napi_create_reference(env, arg, 0, &weak_ref));
    return NULL;
}

static napi_value weak_alive(napi_env env, napi_callback_info info) {
    napi_value value, result;
    CHECK(napi_get_reference_value(env, weak_ref, &value));
    CHECK(napi_get_boolean(env, value != NULL, &result));
    return result;
}

typedef struct { napi_async_work work; napi_deferred deferred; int input; int output; } Job;

static void job_execute(napi_env env, void* data) {
    Job* job = data;
    job->output = job->input * 2;
}

static void job_complete(napi_env env, napi_status status, void* data) {
    Job* job = data;
    napi_value result;
    napi_create_int32(env, job->output, &result);
    napi_resolve_deferred(env, job->deferred, result);
    napi_delete_async_work(env, job->work);
    free(job);
}

static napi_value double_async(napi_env env, napi_callback_info info) {
    napi_value arg, promise, name;
    args1(env, info, &arg);
    Job* job = malloc(sizeof *job);
    CHECK(napi_get_value_int32(env, arg, &job->input));
    CHECK(napi_create_promise(env, &job->deferred, &promise));
    CHECK(napi_create_string_utf8(env, "double", NAPI_AUTO_LENGTH, &name));
    CHECK(napi_create_async_work(env, NULL, name, job_execute, job_complete, job, &job->work));
    CHECK(napi_queue_async_work(env, job->work));
    return promise;
}

static void tsfn_call(napi_env env, napi_value js_callback, void* context, void* data) {
    if (env == NULL) return;
    napi_value value, undefined;
    napi_create_int32(env, (int)(intptr_t)data, &value);
    napi_get_undefined(env, &undefined);
    napi_call_function(env, undefined, js_callback, 1, &value, NULL);
}

static void* tsfn_thread(void* arg) {
    napi_threadsafe_function tsfn = arg;
    for (intptr_t i = 1; i <= 3; i++) napi_call_threadsafe_function(tsfn, (void*)i, napi_tsfn_blocking);
    napi_release_threadsafe_function(tsfn, napi_tsfn_release);
    return NULL;
}

static napi_value from_thread(napi_env env, napi_callback_info info) {
    napi_value callback, name;
    args1(env, info, &callback);
    napi_threadsafe_function tsfn;
    CHECK(napi_create_string_utf8(env, "thread", NAPI_AUTO_LENGTH, &name));
    CHECK(napi_create_threadsafe_function(env, callback, NULL, name, 0, 1, NULL, NULL, NULL, tsfn_call, &tsfn));
    pthread_t thread;
    pthread_create(&thread, NULL, tsfn_thread, tsfn);
    pthread_detach(thread);
    return NULL;
}

static void* unref_thread(void* arg) {
    napi_threadsafe_function tsfn = arg;
    usleep(20 * 1000);
    napi_call_threadsafe_function(tsfn, (void*)7, napi_tsfn_blocking);
    napi_release_threadsafe_function(tsfn, napi_tsfn_release);
    return NULL;
}

/* An unreferenced thread-safe function (napi-rs's default for event callbacks) called later
   from another thread: only the JS host keeps the program running meanwhile. */
static napi_value unref_from_thread(napi_env env, napi_callback_info info) {
    napi_value callback, name;
    args1(env, info, &callback);
    napi_threadsafe_function tsfn;
    CHECK(napi_create_string_utf8(env, "unref", NAPI_AUTO_LENGTH, &name));
    CHECK(napi_create_threadsafe_function(env, callback, NULL, name, 0, 1, NULL, NULL, NULL, tsfn_call, &tsfn));
    CHECK(napi_unref_threadsafe_function(env, tsfn));
    pthread_t thread;
    pthread_create(&thread, NULL, unref_thread, tsfn);
    pthread_detach(thread);
    return NULL;
}

static napi_ref timer_callback;
static uv_timer_t timer;

static void timer_fired(uv_timer_t* handle) {
    napi_env env = handle->data;
    napi_handle_scope scope;
    napi_open_handle_scope(env, &scope);
    napi_value callback, global;
    napi_get_reference_value(env, timer_callback, &callback);
    napi_get_global(env, &global);
    napi_make_callback(env, NULL, global, callback, 0, NULL, NULL);
    napi_delete_reference(env, timer_callback);
    napi_close_handle_scope(env, scope);
}

static napi_value uv_timeout(napi_env env, napi_callback_info info) {
    napi_value callback;
    args1(env, info, &callback);
    uv_loop_t* loop;
    CHECK(napi_get_uv_event_loop(env, &loop));
    CHECK(napi_create_reference(env, callback, 1, &timer_callback));
    uv_timer_init(loop, &timer);
    timer.data = env;
    uv_timer_start(&timer, timer_fired, 5, 0);
    return NULL;
}

static const napi_type_tag tag_a = {0x1234, 0x5678};
static const napi_type_tag tag_b = {0x1234, 0x9999};

static napi_value tags(napi_env env, napi_callback_info info) {
    napi_value arg, result;
    args1(env, info, &arg);
    bool a, b;
    CHECK(napi_type_tag_object(env, arg, &tag_a));
    CHECK(napi_check_object_type_tag(env, arg, &tag_a, &a));
    CHECK(napi_check_object_type_tag(env, arg, &tag_b, &b));
    CHECK(napi_get_boolean(env, a && !b, &result));
    return result;
}

static napi_value keys(napi_env env, napi_callback_info info) {
    napi_value arg, result;
    args1(env, info, &arg);
    CHECK(napi_get_all_property_names(env, arg, napi_key_own_only, napi_key_enumerable | napi_key_skip_symbols,
                                      napi_key_numbers_to_strings, &result));
    return result;
}

static napi_value get_instance(napi_env env, napi_callback_info info) {
    int* data;
    CHECK(napi_get_instance_data(env, (void**)&data));
    napi_value result;
    CHECK(napi_create_int32(env, *data, &result));
    return result;
}

static void cleanup(void* arg) { printf("cleanup %s\n", (const char*)arg); fflush(stdout); }

static napi_value Init(napi_env env, napi_value exports) {
    napi_property_descriptor counter_props[] = {
        {"inc", NULL, counter_inc, NULL, NULL, NULL, napi_default_method, NULL},
        {"value", NULL, NULL, counter_get, counter_set, NULL, napi_default, NULL},
    };
    napi_value counter;
    CHECK(napi_define_class(env, "Counter", NAPI_AUTO_LENGTH, counter_new, NULL, 2, counter_props, &counter));
    napi_property_descriptor props[] = {
        {"add", NULL, add, NULL, NULL, NULL, napi_enumerable, NULL},
        {"nestedHandles", NULL, nested_handles, NULL, NULL, NULL, napi_enumerable, NULL},
        {"thisAndTarget", NULL, this_and_target, NULL, NULL, NULL, napi_enumerable, NULL},
        {"throwError", NULL, throw_error, NULL, NULL, NULL, napi_enumerable, NULL},
        {"callCatching", NULL, call_catching, NULL, NULL, NULL, napi_enumerable, NULL},
        {"strings", NULL, strings, NULL, NULL, NULL, napi_enumerable, NULL},
        {"argInfo", NULL, arg_info, NULL, NULL, NULL, napi_enumerable, NULL},
        {"utf8Echo", NULL, utf8_echo, NULL, NULL, NULL, napi_enumerable, NULL},
        {"bigints", NULL, bigints, NULL, NULL, NULL, napi_enumerable, NULL},
        {"buffers", NULL, buffers, NULL, NULL, NULL, napi_enumerable, NULL},
        {"externalBuffer", NULL, external_buffer, NULL, NULL, NULL, napi_enumerable, NULL},
        {"finalized", NULL, finalized_count, NULL, NULL, NULL, napi_enumerable, NULL},
        {"makeWeak", NULL, make_weak, NULL, NULL, NULL, napi_enumerable, NULL},
        {"weakAlive", NULL, weak_alive, NULL, NULL, NULL, napi_enumerable, NULL},
        {"doubleAsync", NULL, double_async, NULL, NULL, NULL, napi_enumerable, NULL},
        {"fromThread", NULL, from_thread, NULL, NULL, NULL, napi_enumerable, NULL},
        {"unrefFromThread", NULL, unref_from_thread, NULL, NULL, NULL, napi_enumerable, NULL},
        {"uvTimeout", NULL, uv_timeout, NULL, NULL, NULL, napi_enumerable, NULL},
        {"tags", NULL, tags, NULL, NULL, NULL, napi_enumerable, NULL},
        {"keys", NULL, keys, NULL, NULL, NULL, napi_enumerable, NULL},
        {"instance", NULL, get_instance, NULL, NULL, NULL, napi_enumerable, NULL},
        {"Counter", NULL, NULL, NULL, NULL, counter, napi_enumerable, NULL},
    };
    CHECK(napi_define_properties(env, exports, sizeof props / sizeof props[0], props));
    int* data = malloc(sizeof *data);
    *data = 42;
    CHECK(napi_set_instance_data(env, data, finalize_counter, NULL));
    static int loads = 0;
    if (loads++ == 0) {
        CHECK(napi_add_env_cleanup_hook(env, cleanup, "first"));
        CHECK(napi_add_env_cleanup_hook(env, cleanup, "second"));
    }
    return exports;
}

NAPI_MODULE(NODE_GYP_MODULE_NAME, Init)
"#;

const JS: &str = r#"
"use strict";
function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}
const addon = require("./addon.node");
assert(require("./addon.node") === addon, "require caches the addon");
const viaDlopen = { exports: {} };
process.dlopen(viaDlopen, require("path").join(__dirname, "addon.node"));
assert(typeof viaDlopen.exports.add === "function", "process.dlopen fills module.exports");
assert(Object.keys(addon).includes("add") && !Object.keys(addon).includes("missing"), "enumerable exports");

let total = 0;
for (let i = 0; i < 3000; i++) total = addon.add(total, 1);
assert(total === 3000, "hot calls into C: " + total);

// Receivers and argument counts of every call form, cold and hot (the tiers' direct calls).
const argInfo = addon.argInfo;
const holder = { argInfo };
for (let i = 0; i < 300; i++) {
    let [argc, self, first] = argInfo();
    assert(argc === 0 && self === globalThis && first === undefined, "plain call: global receiver, no arguments");
    [argc, self, first] = argInfo(i, 2, 3, 4, 5, 6);
    assert(argc === 6 && self === globalThis && first === i, "more arguments than the callback reads: " + argc);
    [argc, self] = addon.argInfo(1);
    assert(argc === 1 && self === addon, "method call on the exports");
    [argc, self] = holder.argInfo(1, 2);
    assert(argc === 2 && self === holder, "method call on another object");
    [argc, self] = argInfo.call(holder, "a");
    assert(argc === 1 && self === holder, "call");
    [argc, self] = argInfo.apply(null, [1, 2, 3]);
    assert(argc === 3 && self === globalThis, "apply with a null receiver");
    [argc, self] = Reflect.apply(argInfo, "text", []);
    assert(argc === 0 && self instanceof String && String(self) === "text", "a primitive receiver is boxed");
    [argc, self, first] = argInfo(...[i, i]);
    assert(argc === 2 && first === i, "spread arguments");
}
const echo = (text, size) => addon.utf8Echo(text, size);
const same = (a, b) => a[0] === b[0] && a[1] === b[1];
assert(same(echo("abcdef", 4), [6, "abc"]), "ASCII truncation " + echo("abcdef", 4));
assert(same(echo("abc", 64), [3, "abc"]), "ASCII copy");
assert(same(echo("abc", 0), [3, ""]), "no buffer room");
assert(same(echo("caf\u00e9!", 5), [6, "caf"]), "a two-byte character that does not fit");
assert(same(echo("caf\u00e9!", 6), [6, "caf\u00e9"]), "Latin-1 to UTF-8 " + echo("caf\u00e9!", 6));
assert(same(echo("x\u{1F600}y", 4), [6, "x"]), "an astral character that does not fit");
assert(same(echo("x\u{1F600}y", 64), [6, "x\u{1F600}y"]), "astral");
assert(same(echo("a\ud800b\udc00", 64), [8, "a\ufffdb\ufffd"]), "lone surrogates " + echo("a\ud800b\udc00", 64));
const halves = ["\ud83d", "\ude00"].join("");
assert(same(echo(halves + "\u2014", 64), [7, "\u{1F600}\u2014"]), "a pair of halves is one character");
assert(same(echo("\u2014".repeat(3), 7), [9, "\u2014\u2014"]), "BMP truncation");

const nested = () => { addon.add(1, 2); Bun.gc(true); };
assert(addon.nestedHandles(nested).saved === nested, "parent handle after nested scope/collection");
const plain = addon.thisAndTarget.call("receiver");
assert(plain.isNew === false, "a plain call has no new.target");
const made = new addon.thisAndTarget();
assert(made.constructed === true && made instanceof addon.thisAndTarget, "new passes new.target and this");

try {
    addon.throwError();
    assert(false, "throwError must throw");
} catch (error) {
    assert(error instanceof RangeError && error.message === "bad range" && error.code === "E_CODE", "thrown RangeError " + error);
}
assert(addon.callCatching(() => { throw new Error("from js"); }) === "from js", "exceptions caught in C");
let catches = 0;
for (let i = 0; i < 120; ++i) {
    const message = addon.callCatching(() => { catches++; throw new Error("nested " + i); });
    assert(message === "nested " + i, "hot callback's exception and receiver");
}
assert(catches === 120, "callbacks must not replay");

const [utf16, latin1] = addon.strings("h\u00e9\u{1F600}");
assert(utf16 === "h\u00e9\u{1F600}" && latin1 === "caf\u00e9", "strings " + utf16 + " " + latin1);
assert(addon.bigints(-(2n ** 64n) - 5n) === -(2n ** 64n) - 6n, "BigInt words");

const input = new Uint8Array(3);
input.set([1, 2, 3]);
const [copy, typed, exposed] = addon.buffers(input);
assert(exposed === input.buffer, "Node-API ArrayBuffer identity");
assert(Buffer.isBuffer(copy) && copy[0] === 6 && copy[2] === 3, "buffer copy");
assert(typed instanceof Int32Array && typed[1] === 77, "typed array over a C-written buffer");
assert(addon.externalBuffer().toString() === "abc", "external buffer");

const counter = new addon.Counter(5);
for (let i = 0; i < 2000; i++) counter.inc();
assert(counter.value === 2005, "wrapped class method and getter " + counter.value);
counter.value = 1;
assert(counter.inc() === 2 && counter instanceof addon.Counter, "setter and instanceof");
assert(addon.tags({}) === true, "type tags");
assert(addon.keys({ b: 1, a: 2, 3: 4 }).join() === "3,b,a", "own enumerable keys " + addon.keys({ b: 1, a: 2, 3: 4 }));
assert(addon.instance() === 42, "instance data");

function makeGarbage() {
    for (let i = 0; i < 50; i++) new addon.Counter(i);
    addon.makeWeak({});
    addon.externalBuffer();
}

(async () => {
    assert(await addon.doubleAsync(21) === 42, "promise from async work");
    const fromThread = [];
    await new Promise(resolve => addon.fromThread(value => { fromThread.push(value); if (value === 3) resolve(); }));
    assert(fromThread.join() === "1,2,3", "thread-safe function calls in order " + fromThread);
    // libuv polls an unreferenced handle's events while the host is alive for its own reasons.
    const timer = setTimeout(() => {}, 10000);
    const sleeping = await new Promise(resolve => addon.unrefFromThread(resolve));
    clearTimeout(timer);
    assert(sleeping === 7, "an unreferenced thread-safe function wakes the host " + sleeping);
    // Every poll phase has an immediate waiting; it must not skip this unreferenced handle.
    let keepAlive;
    function repeat() { keepAlive = setImmediate(repeat); }
    repeat();
    const fromUnref = await new Promise(resolve => addon.unrefFromThread(resolve));
    clearImmediate(keepAlive);
    assert(fromUnref === 7, "an unreferenced thread-safe function delivers its call " + fromUnref);
    await new Promise(resolve => addon.uvTimeout(resolve));
    makeGarbage();
    for (let round = 0; round < 20 && (addon.weakAlive() || addon.finalized() < 51); round++) {
        Bun.gc(true);
        await new Promise(resolve => setTimeout(resolve, 1));
    }
    assert(!addon.weakAlive(), "a weak reference is cleared once its object dies");
    assert(addon.finalized() >= 51, "wrap and external buffer finalizers ran: " + addon.finalized());
    const imported = await import("./addon.node");
    assert(imported.default === addon, "import gives the required addon as its default export");
    console.log("ok");
})();
"#;

/// A fresh directory holding the addon and scripts, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Builds `addon.c` in `dir` into `addon.node` with the system C compiler.
fn build_addon(dir: &Path) {
    let include = Path::new(env!("CARGO_MANIFEST_DIR")).join("../napi/include");
    let source = dir.join("addon.c");
    std::fs::write(&source, ADDON).expect("write the addon source");
    let mut command = Command::new(std::env::var_os("CC").unwrap_or_else(|| "cc".into()));
    command
        .args(["-shared", "-fPIC", "-O1", "-g", "-DNODE_GYP_MODULE_NAME=addon", "-I"])
        .arg(&include)
        .arg(&source)
        .arg("-o")
        .arg(dir.join("addon.node"))
        .arg("-lpthread");
    if cfg!(target_os = "macos") {
        command.args(["-undefined", "dynamic_lookup"]);
    }
    let output = command.output().expect("run the C compiler");
    assert!(output.status.success(), "addon build failed:\n{}", String::from_utf8_lossy(&output.stderr));
}

fn run_in_every_tier(dir: &Path, script: &Path) {
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
        &["--jit=off", "--baseline=off", "--gc-verify"][..],
    ] {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(script)
            .current_dir(dir)
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<&str> = stdout.lines().collect();
        assert!(
            output.status.success() && lines == ["ok", "cleanup second", "cleanup first"],
            "x2 {flags:?} {} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            script.display(),
            output.status
        );
    }
}

#[test]
fn node_api_addon() {
    let dir = std::env::temp_dir().join(format!("x2_napi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    build_addon(&scratch.0);
    let js = scratch.0.join("main.js");
    std::fs::write(&js, JS).expect("write the script");
    run_in_every_tier(&scratch.0, &js);
}

#[test]
fn dlopen_errors() {
    let dir = std::env::temp_dir().join(format!("x2_napi_errors_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    std::fs::write(scratch.0.join("bogus.node"), b"not a library").expect("write a bogus addon");
    let script = scratch.0.join("errors.js");
    std::fs::write(
        &script,
        r#"
try {
    require("./bogus.node");
    console.log("loaded?");
} catch (error) {
    console.log(error.code);
}
try {
    process.dlopen({}, "x.node");
} catch (error) {
    console.log(error instanceof TypeError, error.message);
}
console.log("ok");
"#,
    )
    .expect("write the script");
    let output = Command::new(support::x2()).arg(&script).current_dir(&scratch.0).output().expect("run x2");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["ERR_DLOPEN_FAILED", "true dlopen requires an object with an exports property", "ok"],
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
