/* Count glibc allocations. SIGUSR1 appends one line to $MALLOC_STATS. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void *(*real_malloc)(size_t);
static void *(*real_calloc)(size_t, size_t);
static void *(*real_realloc)(void *, size_t);
static void (*real_free)(void *);
static int (*real_posix_memalign)(void **, size_t, size_t);
static void *(*real_aligned_alloc)(size_t, size_t);

static atomic_uint_fast64_t n_malloc, n_calloc, n_realloc, n_free;
static atomic_uint_fast64_t bytes_malloc, bytes_calloc, bytes_realloc;
static atomic_uint_fast64_t bucket[7];
static int stats_fd = -1;
static char boot[1 << 20];
static size_t boot_used;
static int resolving;

static void *boot_alloc(size_t n) {
    size_t a = (n + 15u) & ~15u;
    if (boot_used + a > sizeof boot) {
        return NULL;
    }
    void *p = boot + boot_used;
    boot_used += a;
    return p;
}

static int from_boot(void *p) {
    return p >= (void *)boot && p < (void *)(boot + sizeof boot);
}

static int bucket_of(size_t n) {
    if (n <= 64) return 0;
    if (n <= 256) return 1;
    if (n <= 1024) return 2;
    if (n <= 4096) return 3;
    if (n <= 16384) return 4;
    if (n <= 65536) return 5;
    return 6;
}

static void note(size_t n, atomic_uint_fast64_t *counter, atomic_uint_fast64_t *bytes) {
    atomic_fetch_add_explicit(counter, 1, memory_order_relaxed);
    atomic_fetch_add_explicit(bytes, n, memory_order_relaxed);
    atomic_fetch_add_explicit(&bucket[bucket_of(n)], 1, memory_order_relaxed);
}

static void resolve(void) {
    if (real_malloc) {
        return;
    }
    resolving = 1;
    real_malloc = dlsym(RTLD_NEXT, "malloc");
    real_calloc = dlsym(RTLD_NEXT, "calloc");
    real_realloc = dlsym(RTLD_NEXT, "realloc");
    real_free = dlsym(RTLD_NEXT, "free");
    real_posix_memalign = dlsym(RTLD_NEXT, "posix_memalign");
    real_aligned_alloc = dlsym(RTLD_NEXT, "aligned_alloc");
    resolving = 0;
}

static void on_usr1(int sig) {
    (void)sig;
    if (stats_fd < 0) {
        return;
    }
    char line[512];
    int n = snprintf(
        line, sizeof line,
        "malloc=%llu calloc=%llu realloc=%llu free=%llu "
        "bytes_malloc=%llu bytes_calloc=%llu bytes_realloc=%llu "
        "b64=%llu b256=%llu b1k=%llu b4k=%llu b16k=%llu b64k=%llu bbig=%llu\n",
        (unsigned long long)atomic_load_explicit(&n_malloc, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&n_calloc, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&n_realloc, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&n_free, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bytes_malloc, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bytes_calloc, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bytes_realloc, memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[0], memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[1], memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[2], memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[3], memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[4], memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[5], memory_order_relaxed),
        (unsigned long long)atomic_load_explicit(&bucket[6], memory_order_relaxed));
    if (n > 0) {
        ssize_t w = write(stats_fd, line, (size_t)n);
        (void)w;
    }
}

__attribute__((constructor)) static void init_counter(void) {
    resolve();
    const char *path = getenv("MALLOC_STATS");
    if (!path || !path[0]) {
        path = "/tmp/streambot-malloc-stats.txt";
    }
    stats_fd = open(path, O_CREAT | O_WRONLY | O_APPEND, 0644);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, NULL);
}

void *malloc(size_t n) {
    if (resolving || !real_malloc) {
        if (!real_malloc && !resolving) {
            resolve();
        }
        if (!real_malloc) {
            return boot_alloc(n);
        }
    }
    void *p = real_malloc(n);
    if (p) {
        note(n, &n_malloc, &bytes_malloc);
    }
    return p;
}

void *calloc(size_t nm, size_t sz) {
    if (resolving || !real_calloc) {
        size_t n = nm * sz;
        void *p = boot_alloc(n);
        if (p) {
            memset(p, 0, n);
        }
        return p;
    }
    void *p = real_calloc(nm, sz);
    if (p) {
        note(nm * sz, &n_calloc, &bytes_calloc);
    }
    return p;
}

void *realloc(void *p, size_t n) {
    if (from_boot(p) || p == NULL) {
        void *q = malloc(n);
        return q;
    }
    if (!real_realloc) {
        resolve();
    }
    void *q = real_realloc(p, n);
    if (q) {
        note(n, &n_realloc, &bytes_realloc);
    }
    return q;
}

void free(void *p) {
    if (!p || from_boot(p)) {
        return;
    }
    if (!real_free) {
        resolve();
    }
    atomic_fetch_add_explicit(&n_free, 1, memory_order_relaxed);
    real_free(p);
}

int posix_memalign(void **out, size_t align, size_t n) {
    if (!real_posix_memalign) {
        resolve();
    }
    int rc = real_posix_memalign(out, align, n);
    if (rc == 0 && out && *out) {
        note(n, &n_malloc, &bytes_malloc);
    }
    return rc;
}

void *aligned_alloc(size_t align, size_t n) {
    if (!real_aligned_alloc) {
        resolve();
    }
    void *p = real_aligned_alloc(align, n);
    if (p) {
        note(n, &n_malloc, &bytes_malloc);
    }
    return p;
}

void *memalign(size_t align, size_t n) {
    void *p = NULL;
    if (posix_memalign(&p, align, n) != 0) {
        errno = ENOMEM;
        return NULL;
    }
    return p;
}
