/* Slow one ffmpeg sink's socket reads. SLOW_MODE=pause|rate.
 * SLOW_CLAMP clamps the TCP window so the kernel cannot hide the stall. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static ssize_t (*real_read)(int, void *, size_t);
static ssize_t (*real_recv)(int, void *, size_t, int);

static unsigned long long seen;
static int paused;
static int clamped_fds[16];
static int nclamped;

static void log_line(const char *line) {
    const char *path = getenv("SLOW_LOG");
    if (!path || !path[0]) {
        return;
    }
    FILE *f = fopen(path, "a");
    if (!f) {
        return;
    }
    fputs(line, f);
    fputc('\n', f);
    fclose(f);
}

static void clamp_fd(int fd) {
    if (fd < 3 || nclamped >= (int)(sizeof clamped_fds / sizeof clamped_fds[0])) {
        return;
    }
    for (int i = 0; i < nclamped; i++) {
        if (clamped_fds[i] == fd) {
            return;
        }
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISSOCK(st.st_mode)) {
        return;
    }
    const char *raw = getenv("SLOW_CLAMP");
    if (!raw || !raw[0]) {
        return;
    }
    int clamp = atoi(raw);
    if (clamp < 1024) {
        return;
    }
    clamped_fds[nclamped++] = fd;
    int rc = setsockopt(fd, IPPROTO_TCP, TCP_WINDOW_CLAMP, &clamp, sizeof clamp);
    char buf[96];
    snprintf(buf, sizeof buf, "window clamp fd=%d %d rc=%d errno=%d", fd, clamp, rc, rc ? errno : 0);
    log_line(buf);
}

static size_t throttle(int fd, size_t len) {
    if (fd < 3) {
        return len;
    }
    clamp_fd(fd);
    const char *mode = getenv("SLOW_MODE");
    if (!mode) {
        return len;
    }
    if (mode[0] == 'p') {
        unsigned long long after = 1500000;
        unsigned pause_us = 3000000;
        if (getenv("SLOW_AFTER")) {
            after = strtoull(getenv("SLOW_AFTER"), NULL, 10);
        }
        if (getenv("SLOW_PAUSE_US")) {
            pause_us = (unsigned)strtoul(getenv("SLOW_PAUSE_US"), NULL, 10);
        }
        if (!paused && seen >= after) {
            paused = 1;
            char buf[128];
            snprintf(buf, sizeof buf, "pause %u us after %llu bytes", pause_us, seen);
            log_line(buf);
            usleep(pause_us);
        }
        return len;
    }
    if (mode[0] == 'r') {
        unsigned chunk = 4096;
        unsigned sleep_us = 100000;
        if (getenv("SLOW_CHUNK")) {
            chunk = (unsigned)strtoul(getenv("SLOW_CHUNK"), NULL, 10);
        }
        if (getenv("SLOW_SLEEP_US")) {
            sleep_us = (unsigned)strtoul(getenv("SLOW_SLEEP_US"), NULL, 10);
        }
        if (chunk > 0 && len > chunk) {
            len = chunk;
        }
        usleep(sleep_us);
        return len;
    }
    return len;
}

ssize_t read(int fd, void *buf, size_t len) {
    if (!real_read) {
        real_read = dlsym(RTLD_NEXT, "read");
    }
    len = throttle(fd, len);
    ssize_t n = real_read(fd, buf, len);
    if (n > 0 && fd >= 3) {
        seen += (unsigned long long)n;
    }
    return n;
}

ssize_t recv(int fd, void *buf, size_t len, int flags) {
    if (!real_recv) {
        real_recv = dlsym(RTLD_NEXT, "recv");
    }
    len = throttle(fd, len);
    ssize_t n = real_recv(fd, buf, len, flags);
    if (n > 0 && fd >= 3) {
        seen += (unsigned long long)n;
    }
    return n;
}
