#define _GNU_SOURCE

#include <dlfcn.h>
#include <errno.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>

/*
 * Linux linker `--wrap` shim for the 12 PipeWire symbols shadowed by static
 * `libwebrtc.a` (`pipewire_stubs.o`).
 *
 * `libwebrtc.a` (bundled inside `libwebrtc_sys.rlib`) defines hidden strong
 * stubs for these 12 `pw_*` functions whose backing function pointers in `.bss`
 * start as NULL. Because `rustc` passes `.rlib` archives before `-lpipewire-0.3`,
 * calls from `pipewire-sys` resolve to WebRTC's uninitialized stubs and crash
 * with SIGSEGV at address 0x0.
 *
 * Wrapping these 12 symbols redirects callers to `__wrap_<sym>`, which resolves
 * the real symbol directly from `libpipewire-0.3.so.0` via `dlopen`/`dlsym` and
 * caches the function pointer in an atomic slot.
 */

static void *rudis_pw_handle(void) {
    static _Atomic(void *) cached = NULL;
    void *handle = atomic_load_explicit(&cached, memory_order_acquire);
    if (handle != NULL) {
        return handle;
    }

    handle = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_NOLOAD | RTLD_LOCAL);
    if (handle == NULL) {
        handle = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_LOCAL);
    }
    if (handle == NULL) {
        return NULL;
    }

    void *expected = NULL;
    if (!atomic_compare_exchange_strong_explicit(
            &cached, &expected, handle, memory_order_acq_rel, memory_order_acquire)) {
        /* Another thread initialized `cached` first; release our duplicate ref. */
        dlclose(handle);
        return expected;
    }
    return handle;
}

static void *rudis_pw_resolve(_Atomic(void *) *slot, const char *name) {
    void *fn = atomic_load_explicit(slot, memory_order_acquire);
    if (fn != NULL) {
        return fn;
    }

    void *handle = rudis_pw_handle();
    if (handle == NULL) {
        return NULL;
    }

    fn = dlsym(handle, name);
    if (fn != NULL) {
        atomic_store_explicit(slot, fn, memory_order_release);
    }
    return fn;
}

void __wrap_pw_init(int *argc, char ***argv) {
    typedef void (*fn_t)(int *, char ***);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_init");
    if (fn != NULL) {
        fn(argc, argv);
    }
}

void *__wrap_pw_context_new(void *main_loop, void *props, size_t user_data_size) {
    typedef void *(*fn_t)(void *, void *, size_t);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_context_new");
    if (fn == NULL) {
        errno = ENOSYS;
        return NULL;
    }
    return fn(main_loop, props, user_data_size);
}

void __wrap_pw_context_destroy(void *context) {
    typedef void (*fn_t)(void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_context_destroy");
    if (fn != NULL) {
        fn(context);
    }
}

void *__wrap_pw_context_connect_fd(
    void *context,
    int fd,
    void *properties,
    size_t user_data_size
) {
    typedef void *(*fn_t)(void *, int, void *, size_t);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_context_connect_fd");
    if (fn == NULL) {
        errno = ENOSYS;
        return NULL;
    }
    return fn(context, fd, properties, user_data_size);
}

int __wrap_pw_core_disconnect(void *core) {
    typedef int (*fn_t)(void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_core_disconnect");
    if (fn == NULL) {
        return -ENOSYS;
    }
    return fn(core);
}

void *__wrap_pw_stream_new(void *core, const char *name, void *props) {
    typedef void *(*fn_t)(void *, const char *, void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_new");
    if (fn == NULL) {
        errno = ENOSYS;
        return NULL;
    }
    return fn(core, name, props);
}

void __wrap_pw_stream_destroy(void *stream) {
    typedef void (*fn_t)(void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_destroy");
    if (fn != NULL) {
        fn(stream);
    }
}

int __wrap_pw_stream_connect(
    void *stream,
    int direction,
    uint32_t target_id,
    int flags,
    const void **params,
    uint32_t n_params
) {
    typedef int (*fn_t)(void *, int, uint32_t, int, const void **, uint32_t);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_connect");
    if (fn == NULL) {
        return -ENOSYS;
    }
    return fn(stream, direction, target_id, flags, params, n_params);
}

void __wrap_pw_stream_add_listener(
    void *stream,
    void *listener,
    const void *events,
    void *data
) {
    typedef void (*fn_t)(void *, void *, const void *, void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_add_listener");
    if (fn != NULL) {
        fn(stream, listener, events, data);
    }
}

int __wrap_pw_stream_update_params(
    void *stream,
    const void **params,
    uint32_t n_params
) {
    typedef int (*fn_t)(void *, const void **, uint32_t);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_update_params");
    if (fn == NULL) {
        return -ENOSYS;
    }
    return fn(stream, params, n_params);
}

void *__wrap_pw_stream_dequeue_buffer(void *stream) {
    typedef void *(*fn_t)(void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_dequeue_buffer");
    if (fn == NULL) {
        return NULL;
    }
    return fn(stream);
}

int __wrap_pw_stream_queue_buffer(void *stream, void *buffer) {
    typedef int (*fn_t)(void *, void *);
    static _Atomic(void *) slot = NULL;
    fn_t fn = (fn_t)rudis_pw_resolve(&slot, "pw_stream_queue_buffer");
    if (fn == NULL) {
        return -ENOSYS;
    }
    return fn(stream, buffer);
}
