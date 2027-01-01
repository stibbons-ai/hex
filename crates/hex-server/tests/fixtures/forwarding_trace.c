#define _GNU_SOURCE
#include <fcntl.h>
#include <netdb.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include <unistd.h>

#ifdef __APPLE__
static int trace_getaddrinfo(const char *, const char *, const struct addrinfo *, struct addrinfo **);
static int trace_open(const char *, int, ...);
__attribute__((used, section("__DATA,__interpose")))
static const struct {
    __typeof__(&getaddrinfo) replacement;
    __typeof__(&getaddrinfo) original;
} interpose_getaddrinfo = {trace_getaddrinfo, getaddrinfo};
__attribute__((used, section("__DATA,__interpose")))
static const struct {
    __typeof__(&open) replacement;
    __typeof__(&open) original;
} interpose_open = {trace_open, open};
#define original_open() open
#else
#include <dlfcn.h>
#define trace_getaddrinfo getaddrinfo
#define trace_open open64
static __typeof__(&open64) original_open(void) {
    __typeof__(&open64) original = dlsym(RTLD_NEXT, "open64");
    if (original == NULL) {
        abort();
    }
    return original;
}
#endif

static void trace_line(const char *prefix, const char *name) {
    const char *path = getenv("HEX_TEST_FORWARDING_TRACE");
    if (path == NULL) {
        abort();
    }
    size_t prefix_length = strlen(prefix), length = strlen(name);
    int fd = original_open()(path, O_WRONLY | O_APPEND);
    struct iovec line[] = {{(void *)prefix, prefix_length}, {(void *)name, length}, {"\n", 1}};
    if (fd < 0 || writev(fd, line, 3) != (ssize_t)(prefix_length + length + 1) || close(fd) != 0) {
        abort();
    }
}

__attribute__((constructor))
static void trace_loaded(void) {
    trace_line("", "(forwarding trace loaded)");
}

/* Rust std uses open on Darwin and open64 on glibc. */
int trace_open(const char *path, int flags, ...) {
    size_t length = strlen(path);
    const char suffix[] = "-password";
    if (length >= sizeof(suffix) - 1 && strcmp(path + length - (sizeof(suffix) - 1), suffix) == 0) {
        trace_line("open ", path);
    }
    int has_mode = flags & O_CREAT;
#ifndef __APPLE__
    has_mode |= (flags & O_TMPFILE) == O_TMPFILE;
#endif
    if (has_mode) {
        va_list args;
        va_start(args, flags);
#ifdef __APPLE__
        mode_t mode = va_arg(args, int); /* Darwin's mode_t is promoted. */
#else
        mode_t mode = va_arg(args, mode_t);
#endif
        va_end(args);
        return original_open()(path, flags, mode);
    }
    return original_open()(path, flags);
}

int trace_getaddrinfo(const char *node, const char *service, const struct addrinfo *hints,
                      struct addrinfo **result) {
    trace_line("", node == NULL ? "(null)" : node);

    /* Record forbidden lookups without querying external DNS, even in a break proof. */
    if (node != NULL && strcmp(node, "disabled.invalid") == 0) {
        return EAI_NONAME;
    }
#ifdef __APPLE__
    return getaddrinfo(node, service, hints, result);
#else
    __typeof__(&getaddrinfo) original = dlsym(RTLD_NEXT, "getaddrinfo");
    if (original == NULL) {
        abort();
    }
    return original(node, service, hints, result);
#endif
}
