/* Count application calls against the fixture tree, not physical disk bytes. */
#include <fcntl.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define TRACKED 4096
static _Atomic _Bool tracked[TRACKED];
struct tallies {
    _Atomic unsigned long long opens, reads, bytes, seeks, stats, lstats, fstats;
};
static struct tallies *tallies;
static const char *prefix;
static size_t prefix_len;
static int matches(const char *path) {
    return tallies && prefix && path && !strncmp(path, prefix, prefix_len) && path[prefix_len] == '/';
}
static int valid(int fd) {
    return fd >= 0 && fd < TRACKED;
}
static int track(int fd) {
    return valid(fd) && tracked[fd];
}
static int source_open(const char *path, int flags, ...) {
    int fd;
    if (flags & O_CREAT) {
        va_list args;
        va_start(args, flags);
        int mode = va_arg(args, int);
        va_end(args);
        fd = open(path, flags, mode);
    } else {
        fd = open(path, flags);
    }
    if (valid(fd)) {
        tracked[fd] = matches(path);
        if (tracked[fd]) tallies->opens++;
    }
    return fd;
}
static int source_close(int fd) {
    if (valid(fd)) tracked[fd] = 0;
    return close(fd);
}
static ssize_t source_read(int fd, void *out, size_t size) {
    ssize_t n = read(fd, out, size);
    if (track(fd)) {
        tallies->reads++;
        if (n > 0) tallies->bytes += (unsigned long long)n;
    }
    return n;
}
static ssize_t source_pread(int fd, void *out, size_t size, off_t offset) {
    ssize_t n = pread(fd, out, size, offset);
    if (track(fd)) {
        tallies->reads++;
        if (n > 0) tallies->bytes += (unsigned long long)n;
    }
    return n;
}
static off_t source_seek(int fd, off_t offset, int whence) {
    if (track(fd)) tallies->seeks++;
    return lseek(fd, offset, whence);
}
static int source_stat(const char *path, struct stat *info) {
    if (matches(path)) tallies->stats++;
    return stat(path, info);
}
static int source_lstat(const char *path, struct stat *info) {
    if (matches(path)) tallies->lstats++;
    return lstat(path, info);
}
static int source_fstat(int fd, struct stat *info) {
    if (track(fd)) tallies->fstats++;
    return fstat(fd, info);
}
#define INTERPOSE(replacement, original) \
    __attribute__((used, section("__DATA,__interpose"))) \
    static const struct { const void *replacement, *original; } pair_ ## original \
        = { (const void *)&replacement, (const void *)&original };
INTERPOSE(source_open, open)
INTERPOSE(source_close, close)
INTERPOSE(source_read, read)
INTERPOSE(source_pread, pread)
INTERPOSE(source_seek, lseek)
INTERPOSE(source_stat, stat)
INTERPOSE(source_lstat, lstat)
INTERPOSE(source_fstat, fstat)
__attribute__((constructor)) static void start(void) {
    prefix = getenv("SMARTZIP_BENCH_SOURCE");
    const char *logdir = getenv("SMARTZIP_BENCH_COUNTS");
    if (!prefix || !logdir) return;
    prefix_len = strlen(prefix);
    char path[4096];
    int n = snprintf(path, sizeof(path), "%s/%s.%d", logdir, getprogname(), getpid());
    if (n < 0 || (size_t)n >= sizeof(path)) return;
    int fd = open(path, O_CREAT | O_RDWR | O_EXCL, 0600);
    if (fd < 0) return;
    if (ftruncate(fd, (off_t)sizeof(*tallies)) == 0) {
        void *map = mmap(NULL, sizeof(*tallies), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (map != MAP_FAILED) tallies = map;
    }
    close(fd);
}
