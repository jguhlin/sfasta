#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#include "protocol.h"

extern const int sfasta_translator_abi;
const int sfasta_translator_abi = SFASTA_PROTOCOL_VERSION;

static int exchange(uint8_t operation, uint8_t format, int source, uint64_t *inode)
{
    const char *address = getenv("SFASTA_RUN_SOCKET");
    if (!address) return ENOTSUP;
    struct sockaddr_un peer = { .sun_family = AF_UNIX };
    if (strlen(address) >= sizeof(peer.sun_path)) return ENAMETOOLONG;
    strcpy(peer.sun_path, address);
    int socket_fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (socket_fd < 0) return errno;
    struct timeval timeout = { .tv_sec = 10 };
    if (operation == SFASTA_HELLO)
        setsockopt(socket_fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
    setsockopt(socket_fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));

    struct sfasta_request request = { SFASTA_PROTOCOL_VERSION, operation, format, 0 };
    struct iovec payload = { &request, sizeof(request) };
    union {
        struct cmsghdr alignment;
        unsigned char bytes[CMSG_SPACE(sizeof(source))];
    } control;
    struct msghdr message = { .msg_iov = &payload, .msg_iovlen = 1 };
    if (source >= 0) {
        message.msg_control = control.bytes;
        message.msg_controllen = sizeof(control.bytes);
        struct cmsghdr *header = CMSG_FIRSTHDR(&message);
        header->cmsg_level = SOL_SOCKET;
        header->cmsg_type = SCM_RIGHTS;
        header->cmsg_len = CMSG_LEN(sizeof(source));
        memcpy(CMSG_DATA(header), &source, sizeof(source));
    }

    struct sfasta_reply reply;
    int error = EIO;
    if (connect(socket_fd, (const struct sockaddr *)&peer, sizeof(peer)) == 0
        && sendmsg(socket_fd, &message, MSG_NOSIGNAL) == sizeof(request)
        && recv(socket_fd, &reply, sizeof(reply), MSG_WAITALL) == sizeof(reply)) {
        error = reply.error;
        if (inode) *inode = reply.inode;
    }
    close(socket_fd);
    return error;
}

__attribute__((constructor)) static void acknowledge(void)
{
    int saved = errno;
    if (getenv("SFASTA_RUN_SOCKET") && exchange(SFASTA_HELLO, 0, -1, NULL) != 0) {
        static const char message[] = "sfa run: translator could not contact the mount broker\n";
        write(STDERR_FILENO, message, sizeof(message) - 1);
        _exit(125);
    }
    errno = saved;
}

static bool disabled(const char *name)
{
    const char *value = getenv(name);
    return value && (!strcasecmp(value, "1") || !strcasecmp(value, "yes")
        || !strcasecmp(value, "true") || !strcasecmp(value, "on"));
}

static bool suffix(const char *path, size_t length, const char *ending)
{
    size_t size = strlen(ending);
    return length >= size && !strncasecmp(path + length - size, ending, size);
}

static uint8_t text_format(const char *path, size_t length)
{
    return suffix(path, length, ".fq") || suffix(path, length, ".fastq")
        ? SFASTA_FASTQ : SFASTA_FASTA;
}

static uint8_t direct_format(const char *path, size_t length)
{
    if (suffix(path, length, ".sfasta")) return text_format(path, length - 7);
    if (suffix(path, length, ".sfa")) return text_format(path, length - 4);
#ifdef SFASTA_BINSEQ
    if (suffix(path, length, ".bq")) return SFASTA_BQ;
    if (suffix(path, length, ".vbq")) return SFASTA_VBQ;
    if (suffix(path, length, ".cbq")) return SFASTA_CBQ;
#endif
    return 0;
}

typedef int (*open_at_fn)(int, const char *, int, ...);

static size_t compressed_suffix_length(const char *path, size_t length)
{
    if (suffix(path, length, ".gz")) return 3;
    if (suffix(path, length, ".bgz") || suffix(path, length, ".fgz")) return 4;
    return 0;
}

/* Preserve the original compressed path whenever it exists. */
static int open_alias(open_at_fn open_at, int dir, const char *path,
                      size_t base, int flags, int *source, uint8_t *format)
{
    int (*stat_at)(int, const char *, struct stat *, int) = dlsym(RTLD_NEXT, "fstatat");
    if (!stat_at) return ENOSYS;
    struct stat existing;
    if (stat_at(dir, path, &existing, (flags & O_NOFOLLOW) ? AT_SYMLINK_NOFOLLOW : 0) == 0)
        return 0;
    if (errno != ENOENT) return errno;
    if (!base || base >= PATH_MAX) return 0;

    char candidate[PATH_MAX + 8];
    memcpy(candidate, path, base);
    const char *extensions[] = { ".sfasta",
#ifdef SFASTA_BINSEQ
        ".cbq", ".vbq", ".bq",
#endif
    };
    for (size_t index = 0; index < sizeof(extensions) / sizeof(*extensions); ++index) {
        strcpy(candidate + base, extensions[index]);
        *source = open_at(dir, candidate, flags);
        if (*source >= 0) {
            *format = direct_format(candidate, strlen(candidate));
            return 0;
        }
        if (errno != ENOENT) return errno;
    }
    return ENOENT;
}

static int mount_path_for(int source, uint8_t format, char alternative[128])
{
    struct stat metadata;
    if (fstat(source, &metadata) != 0) return errno;
    if (!S_ISREG(metadata.st_mode)) return 0;

    uint64_t inode = 0;
    int error = exchange(SFASTA_REGISTER, format, source, &inode);
    if (error) return error;
    const char *mount = getenv("SFASTA_RUN_MOUNT");
    if (!mount) return EIO;
    return snprintf(alternative, 128, "%s/%" PRIu64, mount, inode) < 128
        ? 0 : ENAMETOOLONG;
}

/* A successful return with an empty alternative calls the original API. */
static int translate(int dir, const char *path, int flags, bool plain, char alternative[128])
{
    alternative[0] = 0;
    if (!path || !*path || (plain && disabled("SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS"))) return 0;
    size_t length = strlen(path);
    uint8_t format = direct_format(path, length);
    size_t compressed = compressed_suffix_length(path, length);
    if (!format && (!compressed || disabled("SFASTA_PRELOAD_DISABLE_FALLBACK"))) return 0;

    open_at_fn open_at = dlsym(RTLD_NEXT, "openat");
    if (!open_at) return ENOSYS;
    int source_flags = O_RDONLY | O_CLOEXEC | O_NONBLOCK | (flags & O_NOFOLLOW);
    int source = -1;
    if (format) {
        source = open_at(dir, path, source_flags);
        if (source < 0) return errno;
    } else {
        int error = open_alias(open_at, dir, path, length - compressed, source_flags, &source, &format);
        if (error || source < 0) return error;
    }
    int error = mount_path_for(source, format, alternative);
    close(source);
    return error;
}

static bool readonly_flags(int flags)
{
    return (flags & O_ACCMODE) == O_RDONLY
        && !(flags & (O_CREAT | O_TRUNC | O_PATH | O_DIRECTORY));
}

static bool needs_mode(int flags)
{
    return (flags & O_CREAT) || (flags & O_TMPFILE) == O_TMPFILE;
}

static int redirect_open(const char *symbol, bool checked, bool at, int dir, const char *path, int flags, mode_t mode)
{
    char alternative[128] = {0};
    if (readonly_flags(flags)) {
        int error = translate(dir, path, flags, true, alternative);
        if (error) { errno = error; return -1; }
        if (*alternative) path = alternative;
    }
    void *original = dlsym(RTLD_NEXT, symbol);
    if (!original) { errno = ENOSYS; return -1; }
    if (checked) {
        if (at) return ((int (*)(int, const char *, int))original)(dir, path, flags);
        return ((int (*)(const char *, int))original)(path, flags);
    }
    if (at) return ((int (*)(int, const char *, int, ...))original)(dir, path, flags, mode);
    return ((int (*)(const char *, int, ...))original)(path, flags, mode);
}

#define DEFINE_OPEN(NAME) \
    int NAME(const char *path, int flags, ...) { \
        mode_t mode = 0; \
        if (needs_mode(flags)) { va_list args; va_start(args, flags); mode = va_arg(args, mode_t); va_end(args); } \
        return redirect_open(#NAME, false, false, AT_FDCWD, path, flags, mode); \
    }
#define DEFINE_OPENAT(NAME) \
    int NAME(int dir, const char *path, int flags, ...) { \
        mode_t mode = 0; \
        if (needs_mode(flags)) { va_list args; va_start(args, flags); mode = va_arg(args, mode_t); va_end(args); } \
        return redirect_open(#NAME, false, true, dir, path, flags, mode); \
    }
DEFINE_OPEN(open)
DEFINE_OPEN(open64)
DEFINE_OPENAT(openat)
DEFINE_OPENAT(openat64)

#define DEFINE_CHECKED_OPEN(NAME) \
    int NAME(const char *path, int flags) { \
        return redirect_open(#NAME, true, false, AT_FDCWD, path, flags, 0); \
    }
#define DEFINE_CHECKED_OPENAT(NAME) \
    int NAME(int dir, const char *path, int flags) { \
        return redirect_open(#NAME, true, true, dir, path, flags, 0); \
    }
DEFINE_CHECKED_OPEN(__open_2)
DEFINE_CHECKED_OPEN(__open64_2)
DEFINE_CHECKED_OPENAT(__openat_2)
DEFINE_CHECKED_OPENAT(__openat64_2)

static int stream_path(const char *path, const char *mode, bool plain, char alternative[128])
{
    alternative[0] = 0;
    if (!mode || !strchr(mode, 'r') || strpbrk(mode, "+wa")) return 0;
    return translate(AT_FDCWD, path, 0, plain, alternative);
}

#define DEFINE_STREAM(NAME, TYPE, PLAIN) \
    TYPE *NAME(const char *path, const char *mode) { \
        char alternative[128]; \
        int error = stream_path(path, mode, PLAIN, alternative); \
        if (error) { errno = error; return NULL; } \
        TYPE *(*original)(const char *, const char *) = dlsym(RTLD_NEXT, #NAME); \
        if (!original) { errno = ENOSYS; return NULL; } \
        return original(*alternative ? alternative : path, mode); \
    }

struct gzFile_s;
struct BGZF;
DEFINE_STREAM(fopen, FILE, true)
DEFINE_STREAM(fopen64, FILE, true)
DEFINE_STREAM(gzopen, struct gzFile_s, false)
DEFINE_STREAM(gzopen64, struct gzFile_s, false)
DEFINE_STREAM(bgzf_open, struct BGZF, false)

static int metadata_path(int dir, const char **path, int flags, char alternative[128])
{
    bool no_follow = flags & AT_SYMLINK_NOFOLLOW;
    int error = translate(dir, *path, no_follow ? O_NOFOLLOW : 0, true, alternative);
    if (error == ELOOP && no_follow) return 0;
    if (error) { errno = error; return -1; }
    if (*alternative) *path = alternative;
    return 0;
}

#define DEFINE_STAT(NAME, TYPE, FLAGS) \
    int NAME(const char *path, TYPE *value) { \
        int (*original)(const char *, TYPE *) = dlsym(RTLD_NEXT, #NAME); \
        char alternative[128]; \
        if (!original) { errno = ENOSYS; return -1; } \
        if (metadata_path(AT_FDCWD, &path, FLAGS, alternative)) return -1; \
        return original(path, value); \
    }
#define DEFINE_STATAT(NAME, TYPE) \
    int NAME(int dir, const char *path, TYPE *value, int flags) { \
        int (*original)(int, const char *, TYPE *, int) = dlsym(RTLD_NEXT, #NAME); \
        char alternative[128]; \
        if (!original) { errno = ENOSYS; return -1; } \
        if (metadata_path(dir, &path, flags, alternative)) return -1; \
        return original(dir, path, value, flags); \
    }
DEFINE_STAT(stat, struct stat, 0)
DEFINE_STAT(stat64, struct stat64, 0)
DEFINE_STAT(lstat, struct stat, AT_SYMLINK_NOFOLLOW)
DEFINE_STAT(lstat64, struct stat64, AT_SYMLINK_NOFOLLOW)
DEFINE_STATAT(fstatat, struct stat)
DEFINE_STATAT(fstatat64, struct stat64)

int statx(int dir, const char *path, int flags, unsigned int mask, struct statx *value)
{
    int (*original)(int, const char *, int, unsigned int, struct statx *) = dlsym(RTLD_NEXT, "statx");
    char alternative[128];
    if (!original) { errno = ENOSYS; return -1; }
    if (metadata_path(dir, &path, flags, alternative)) return -1;
    return original(dir, path, flags, mask, value);
}

int access(const char *path, int mode)
{
    int (*original)(const char *, int) = dlsym(RTLD_NEXT, "access");
    char alternative[128];
    if (!(mode & (W_OK | X_OK)) && metadata_path(AT_FDCWD, &path, 0, alternative)) return -1;
    return original(path, mode);
}

int faccessat(int dir, const char *path, int mode, int flags)
{
    int (*original)(int, const char *, int, int) = dlsym(RTLD_NEXT, "faccessat");
    char alternative[128];
    if (!(mode & (W_OK | X_OK)) && metadata_path(dir, &path, flags, alternative)) return -1;
    return original(dir, path, mode, flags);
}
