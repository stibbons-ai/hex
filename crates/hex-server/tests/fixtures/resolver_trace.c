#define _POSIX_C_SOURCE 200809L
#include <fcntl.h>
#include <netdb.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include <unistd.h>

#ifdef __APPLE__
static int trace_getaddrinfo(const char *, const char *, const struct addrinfo *, struct addrinfo **);
__attribute__((used, section("__DATA,__interpose")))
static const struct {
    __typeof__(&getaddrinfo) replacement;
    __typeof__(&getaddrinfo) original;
} interpose = {trace_getaddrinfo, getaddrinfo};
#else
#include <dlfcn.h>
#define trace_getaddrinfo getaddrinfo
#endif

static void trace_line(const char *name) {
    const char *path = getenv("HEX_TEST_RESOLVER_TRACE");
    if (path == NULL) {
        abort();
    }
    size_t length = strlen(name);
    int fd = open(path, O_WRONLY | O_APPEND);
    struct iovec line[] = {{(void *)name, length}, {"\n", 1}};
    if (fd < 0 || writev(fd, line, 2) != (ssize_t)(length + 1) || close(fd) != 0) {
        abort();
    }
}

__attribute__((constructor))
static void trace_loaded(void) {
    trace_line("(resolver loaded)");
}

int trace_getaddrinfo(const char *node, const char *service, const struct addrinfo *hints,
                      struct addrinfo **result) {
    trace_line(node == NULL ? "(null)" : node);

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
