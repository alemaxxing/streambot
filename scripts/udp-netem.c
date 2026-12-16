/* Userspace stand-in for
 *   tc qdisc … netem loss N% delay Dms Jms
 * CONFIG_NET_SCH_NETEM is unset in this kernel. Preload on streambot.
 * UDP only. TCP (RTMP, HTTP) is passed through.
 *
 * Datagrams are taken out of the kernel promptly so the socket buffer
 * does not overflow, held until due, and surfaced by hooking epoll_wait
 * and poll. recvfrom on a nonblocking socket returns one due datagram
 * or EAGAIN, which is what tokio does.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/epoll.h>
#include <sys/socket.h>

static ssize_t (*real_sendto)(int, const void *, size_t, int, const struct sockaddr *, socklen_t);
static ssize_t (*real_recvfrom)(int, void *, size_t, int, struct sockaddr *, socklen_t *);
static ssize_t (*real_sendmsg)(int, const struct msghdr *, int);
static ssize_t (*real_recvmsg)(int, struct msghdr *, int);
static int (*real_poll)(struct pollfd *, nfds_t, int);
static int (*real_ppoll)(struct pollfd *, nfds_t, const struct timespec *, const sigset_t *);
static int (*real_epoll_wait)(int, struct epoll_event *, int, int);
static int (*real_epoll_pwait)(int, struct epoll_event *, int, int, const sigset_t *);
static int (*real_epoll_ctl)(int, int, int, struct epoll_event *);

static int loss_pct, delay_ms, jitter_ms;
static uint64_t rng = 0x9e3779b97f4a7c15ULL;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static unsigned long stat_in, stat_out, stat_drop_in, stat_drop_out;

static uint64_t rnd(void) {
    uint64_t x = rng;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    rng = x ? x : 0x1234ULL;
    return rng;
}

static int should_drop(void) {
    if (loss_pct <= 0) return 0;
    return (rnd() % 100) < (unsigned)loss_pct;
}

static int delay_ms_now(void) {
    int j = 0;
    if (jitter_ms > 0) j = (int)(rnd() % (unsigned)(jitter_ms * 2 + 1)) - jitter_ms;
    int d = delay_ms + j;
    return d < 0 ? 0 : d;
}

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int is_udp(int fd) {
    int type = 0;
    socklen_t len = sizeof(type);
    if (getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &len) != 0) return 0;
    return type == SOCK_DGRAM;
}

static int socket_nonblock(int fd) {
    int fl = fcntl(fd, F_GETFL, 0);
    return fl >= 0 && (fl & O_NONBLOCK);
}

static int passthrough(void) { return loss_pct <= 0 && delay_ms <= 0 && jitter_ms <= 0; }

struct rpkt {
    struct rpkt *next;
    int fd;
    uint64_t due;
    ssize_t len;
    socklen_t addrlen;
    struct sockaddr_storage addr;
    unsigned char *data;
};

static struct rpkt *rq;

static void rq_push_locked(struct rpkt *p) {
    struct rpkt **cur = &rq;
    while (*cur && (*cur)->due <= p->due) cur = &(*cur)->next;
    p->next = *cur;
    *cur = p;
}

static void drain_fd_locked(int fd) {
    for (;;) {
        unsigned char *buf = malloc(65536);
        if (!buf) return;
        struct sockaddr_storage addr;
        socklen_t alen = sizeof(addr);
        ssize_t n = real_recvfrom(fd, buf, 65536, MSG_DONTWAIT, (struct sockaddr *)&addr, &alen);
        if (n < 0) {
            free(buf);
            return;
        }
        stat_in++;
        if (should_drop()) {
            free(buf);
            stat_drop_in++;
            continue;
        }
        struct rpkt *p = calloc(1, sizeof(*p));
        if (!p) {
            free(buf);
            return;
        }
        p->fd = fd;
        p->due = now_ns() + (uint64_t)delay_ms_now() * 1000000ULL;
        p->len = n;
        p->addr = addr;
        p->addrlen = alen;
        p->data = buf;
        rq_push_locked(p);
    }
}

static int fd_has_due_locked(int fd) {
    uint64_t n = now_ns();
    for (struct rpkt *p = rq; p; p = p->next) {
        if (p->fd == fd && p->due <= n) return 1;
        if (p->due > n) break;
    }
    return 0;
}

/* Milliseconds until the next queued datagram on fd, or -1 if none.
   0 means one is already due. */
static int fd_wait_ms_locked(int fd) {
    uint64_t n = now_ns();
    for (struct rpkt *p = rq; p; p = p->next) {
        if (p->fd != fd) continue;
        if (p->due <= n) return 0;
        uint64_t left = p->due - n;
        int ms = (int)(left / 1000000ULL);
        return ms < 1 ? 1 : ms;
    }
    return -1;
}

static ssize_t take_due_locked(int fd, void *buf, size_t len, struct sockaddr *addr, socklen_t *addrlen) {
    uint64_t nown = now_ns();
    struct rpkt **cur = &rq;
    while (*cur && !((*cur)->fd == fd && (*cur)->due <= nown)) cur = &(*cur)->next;
    if (!*cur) return -2;
    struct rpkt *p = *cur;
    *cur = p->next;
    ssize_t n = p->len;
    if ((size_t)n > len) n = (ssize_t)len;
    memcpy(buf, p->data, (size_t)n);
    if (addr && addrlen && *addrlen > 0) {
        socklen_t copy = p->addrlen < *addrlen ? p->addrlen : *addrlen;
        memcpy(addr, &p->addr, copy);
        *addrlen = p->addrlen;
    }
    free(p->data);
    free(p);
    return n;
}

struct watch {
    int used;
    int epfd;
    int fd;
    struct epoll_event ev;
};

static struct watch watches[128];

static void watch_set(int epfd, int fd, struct epoll_event *ev) {
    int free_slot = -1;
    for (int i = 0; i < 128; i++) {
        if (watches[i].used && watches[i].epfd == epfd && watches[i].fd == fd) {
            watches[i].ev = *ev;
            return;
        }
        if (!watches[i].used && free_slot < 0) free_slot = i;
    }
    if (free_slot >= 0 && ev) {
        watches[free_slot].used = 1;
        watches[free_slot].epfd = epfd;
        watches[free_slot].fd = fd;
        watches[free_slot].ev = *ev;
    }
}

static void watch_del(int epfd, int fd) {
    for (int i = 0; i < 128; i++) {
        if (watches[i].used && watches[i].epfd == epfd && watches[i].fd == fd) watches[i].used = 0;
    }
}

static int watch_due(int epfd, struct epoll_event *out) {
    for (int i = 0; i < 128; i++) {
        if (!watches[i].used || watches[i].epfd != epfd) continue;
        if (!(watches[i].ev.events & EPOLLIN)) continue;
        if (fd_has_due_locked(watches[i].fd)) {
            *out = watches[i].ev;
            out->events = EPOLLIN;
            return 1;
        }
    }
    return 0;
}

static int watch_wait_ms(int epfd) {
    int best = -1;
    for (int i = 0; i < 128; i++) {
        if (!watches[i].used || watches[i].epfd != epfd) continue;
        int ms = fd_wait_ms_locked(watches[i].fd);
        if (ms < 0) continue;
        if (best < 0 || ms < best) best = ms;
    }
    return best;
}

ssize_t recvfrom(int fd, void *buf, size_t len, int flags, struct sockaddr *addr, socklen_t *addrlen) {
    if (passthrough() || !is_udp(fd)) return real_recvfrom(fd, buf, len, flags, addr, addrlen);
    int nb = (flags & MSG_DONTWAIT) || socket_nonblock(fd);
    pthread_mutex_lock(&mu);
    drain_fd_locked(fd);
    ssize_t n = take_due_locked(fd, buf, len, addr, addrlen);
    pthread_mutex_unlock(&mu);
    if (n >= 0) return n;
    if (nb) {
        errno = EAGAIN;
        return -1;
    }
    for (;;) {
        pthread_mutex_lock(&mu);
        int ms = fd_wait_ms_locked(fd);
        pthread_mutex_unlock(&mu);
        struct pollfd pfd = {.fd = fd, .events = POLLIN};
        poll(&pfd, 1, ms < 0 ? 200 : (ms > 20 ? 20 : ms));
        pthread_mutex_lock(&mu);
        drain_fd_locked(fd);
        n = take_due_locked(fd, buf, len, addr, addrlen);
        pthread_mutex_unlock(&mu);
        if (n >= 0) return n;
    }
}

ssize_t recvmsg(int fd, struct msghdr *msg, int flags) {
    if (passthrough() || !is_udp(fd) || !msg || msg->msg_iovlen != 1) return real_recvmsg(fd, msg, flags);
    struct iovec *iov = msg->msg_iov;
    socklen_t alen = (socklen_t)msg->msg_namelen;
    ssize_t n = recvfrom(fd, iov->iov_base, iov->iov_len, flags, (struct sockaddr *)msg->msg_name,
                         msg->msg_name ? &alen : NULL);
    if (n >= 0 && msg->msg_name) msg->msg_namelen = alen;
    return n;
}

struct send_node {
    struct send_node *next;
    int fd;
    uint64_t due;
    int flags;
    socklen_t addrlen;
    struct sockaddr_storage addr;
    size_t len;
    unsigned char data[];
};

static struct send_node *sq;
static pthread_cond_t scv = PTHREAD_COND_INITIALIZER;
static int sender_started;

static void *send_thread(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&mu);
        while (!sq) pthread_cond_wait(&scv, &mu);
        if (sq->due > now_ns()) {
            uint64_t due = sq->due;
            pthread_mutex_unlock(&mu);
            while (now_ns() < due) {
                uint64_t left = due - now_ns();
                struct timespec ts = {.tv_sec = (time_t)(left / 1000000000ULL), .tv_nsec = (long)(left % 1000000000ULL)};
                nanosleep(&ts, NULL);
            }
            continue;
        }
        struct send_node *p = sq;
        sq = p->next;
        pthread_mutex_unlock(&mu);
        real_sendto(p->fd, p->data, p->len, p->flags, (struct sockaddr *)&p->addr, p->addrlen);
        free(p);
    }
    return NULL;
}

static void ensure_sender(void) {
    if (sender_started) return;
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    if (pthread_create(&th, &attr, send_thread, NULL) == 0) sender_started = 1;
    pthread_attr_destroy(&attr);
}

ssize_t sendto(int fd, const void *buf, size_t len, int flags, const struct sockaddr *addr, socklen_t addrlen) {
    if (passthrough() || !is_udp(fd)) return real_sendto(fd, buf, len, flags, addr, addrlen);
    pthread_mutex_lock(&mu);
    stat_out++;
    int drop = should_drop();
    if (drop) stat_drop_out++;
    pthread_mutex_unlock(&mu);
    if (drop) return (ssize_t)len;
    ensure_sender();
    struct send_node *p = malloc(sizeof(*p) + len);
    if (!p) return real_sendto(fd, buf, len, flags, addr, addrlen);
    p->fd = fd;
    p->due = now_ns() + (uint64_t)delay_ms_now() * 1000000ULL;
    p->flags = flags;
    p->addrlen = addrlen;
    memset(&p->addr, 0, sizeof(p->addr));
    if (addr && addrlen) memcpy(&p->addr, addr, addrlen < sizeof(p->addr) ? addrlen : sizeof(p->addr));
    p->len = len;
    memcpy(p->data, buf, len);
    pthread_mutex_lock(&mu);
    struct send_node **cur = &sq;
    while (*cur && (*cur)->due <= p->due) cur = &(*cur)->next;
    p->next = *cur;
    *cur = p;
    pthread_cond_signal(&scv);
    pthread_mutex_unlock(&mu);
    return (ssize_t)len;
}

ssize_t sendmsg(int fd, const struct msghdr *msg, int flags) {
    if (passthrough() || !is_udp(fd) || !msg || msg->msg_iovlen != 1 || !msg->msg_name) {
        return real_sendmsg(fd, msg, flags);
    }
    struct iovec *iov = msg->msg_iov;
    return sendto(fd, iov->iov_base, iov->iov_len, flags, (struct sockaddr *)msg->msg_name,
                  (socklen_t)msg->msg_namelen);
}

int epoll_ctl(int epfd, int op, int fd, struct epoll_event *event) {
    int rc = real_epoll_ctl(epfd, op, fd, event);
    if (rc == 0 && is_udp(fd)) {
        pthread_mutex_lock(&mu);
        if (op == EPOLL_CTL_DEL) watch_del(epfd, fd);
        else if (event) watch_set(epfd, fd, event);
        pthread_mutex_unlock(&mu);
    }
    return rc;
}

static int clamp_timeout(int timeout, int wait_ms) {
    if (wait_ms < 0) return timeout;
    if (timeout < 0 || wait_ms < timeout) return wait_ms;
    return timeout;
}

static int finish_epoll(int epfd, struct epoll_event *events, int n) {
    if (n > 0) return n;
    pthread_mutex_lock(&mu);
    int hit = n == 0 && watch_due(epfd, &events[0]);
    pthread_mutex_unlock(&mu);
    return hit ? 1 : n;
}

int epoll_wait(int epfd, struct epoll_event *events, int maxevents, int timeout) {
    pthread_mutex_lock(&mu);
    int wait_ms = watch_wait_ms(epfd);
    pthread_mutex_unlock(&mu);
    int n = real_epoll_wait(epfd, events, maxevents, clamp_timeout(timeout, wait_ms));
    return finish_epoll(epfd, events, n);
}

int epoll_pwait(int epfd, struct epoll_event *events, int maxevents, int timeout, const sigset_t *sigmask) {
    pthread_mutex_lock(&mu);
    int wait_ms = watch_wait_ms(epfd);
    pthread_mutex_unlock(&mu);
    int n = real_epoll_pwait(epfd, events, maxevents, clamp_timeout(timeout, wait_ms), sigmask);
    return finish_epoll(epfd, events, n);
}

static int poll_common(struct pollfd *fds, nfds_t nfds, int timeout, const struct timespec *ts, const sigset_t *sig) {
    pthread_mutex_lock(&mu);
    int wait_ms = -1;
    for (nfds_t i = 0; i < nfds; i++) {
        if (!(fds[i].events & POLLIN)) continue;
        if (!is_udp(fds[i].fd)) continue;
        int ms = fd_wait_ms_locked(fds[i].fd);
        if (ms < 0) continue;
        if (wait_ms < 0 || ms < wait_ms) wait_ms = ms;
    }
    int already = 0;
    for (nfds_t i = 0; i < nfds; i++) {
        fds[i].revents = 0;
        if ((fds[i].events & POLLIN) && is_udp(fds[i].fd) && fd_has_due_locked(fds[i].fd)) {
            fds[i].revents = POLLIN;
            already++;
        }
    }
    pthread_mutex_unlock(&mu);
    if (already) return (int)already;
    int use = clamp_timeout(timeout, wait_ms);
    int n;
    if (ts || sig) {
        struct timespec slice;
        const struct timespec *use_ts = ts;
        if (wait_ms >= 0) {
            slice.tv_sec = use / 1000;
            slice.tv_nsec = (long)(use % 1000) * 1000000L;
            use_ts = &slice;
        }
        n = real_ppoll(fds, nfds, use_ts, sig);
    } else {
        n = real_poll(fds, nfds, use);
    }
    if (n > 0) return n;
    pthread_mutex_lock(&mu);
    int hit = 0;
    for (nfds_t i = 0; i < nfds; i++) {
        if ((fds[i].events & POLLIN) && is_udp(fds[i].fd) && fd_has_due_locked(fds[i].fd)) {
            fds[i].revents = POLLIN;
            hit++;
        }
    }
    pthread_mutex_unlock(&mu);
    return hit ? hit : n;
}

int poll(struct pollfd *fds, nfds_t nfds, int timeout) { return poll_common(fds, nfds, timeout, NULL, NULL); }

int ppoll(struct pollfd *fds, nfds_t nfds, const struct timespec *ts, const sigset_t *sig) {
    int timeout = -1;
    if (ts) timeout = (int)(ts->tv_sec * 1000 + ts->tv_nsec / 1000000L);
    return poll_common(fds, nfds, timeout, ts, sig);
}

static void write_stats(void) {
    const char *path = getenv("NETEM_STATS");
    if (!path || !path[0]) return;
    FILE *f = fopen(path, "w");
    if (!f) return;
    fprintf(f, "in %lu drop_in %lu out %lu drop_out %lu loss_pct %d delay_ms %d jitter_ms %d\n", stat_in,
            stat_drop_in, stat_out, stat_drop_out, loss_pct, delay_ms, jitter_ms);
    fclose(f);
}

__attribute__((constructor)) static void netem_init(void) {
    real_sendto = dlsym(RTLD_NEXT, "sendto");
    real_recvfrom = dlsym(RTLD_NEXT, "recvfrom");
    real_sendmsg = dlsym(RTLD_NEXT, "sendmsg");
    real_recvmsg = dlsym(RTLD_NEXT, "recvmsg");
    real_poll = dlsym(RTLD_NEXT, "poll");
    real_ppoll = dlsym(RTLD_NEXT, "ppoll");
    real_epoll_wait = dlsym(RTLD_NEXT, "epoll_wait");
    real_epoll_pwait = dlsym(RTLD_NEXT, "epoll_pwait");
    real_epoll_ctl = dlsym(RTLD_NEXT, "epoll_ctl");
    const char *e;
    if ((e = getenv("NETEM_LOSS_PCT"))) loss_pct = atoi(e);
    if ((e = getenv("NETEM_DELAY_MS"))) delay_ms = atoi(e);
    if ((e = getenv("NETEM_JITTER_MS"))) jitter_ms = atoi(e);
    rng ^= (uint64_t)getpid() << 17;
    atexit(write_stats);
}
