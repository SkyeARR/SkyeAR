/* Interpose libc syscall(2) and fail Landlock calls with ENOSYS.
 * rustix's raw syscall instruction is not intercepted; the ABI probe and
 * the landlock crate both go through libc syscall(), which this shim covers.
 * Each intercepted call appends one byte to $SKYE_SHIM_MARK when that path
 * is set, so a test can tell the shim ran from a kernel that was already
 * returning ENOSYS.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/syscall.h>

#ifndef SYS_landlock_create_ruleset
#define SYS_landlock_create_ruleset 444
#endif
#ifndef SYS_landlock_add_rule
#define SYS_landlock_add_rule 445
#endif
#ifndef SYS_landlock_restrict_self
#define SYS_landlock_restrict_self 446
#endif

typedef long (*syscall_fn)(long, ...);

static void mark_hit(void) {
    const char *path = getenv("SKYE_SHIM_MARK");
    if (path == NULL || path[0] == '\0') {
        return;
    }
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0644);
    if (fd < 0) {
        return;
    }
    (void)write(fd, "1", 1);
    (void)close(fd);
}

static int is_landlock(long number) {
    return number == SYS_landlock_create_ruleset
        || number == SYS_landlock_add_rule
        || number == SYS_landlock_restrict_self;
}

long syscall(long number, ...) {
    static syscall_fn real;
    if (real == NULL) {
        real = (syscall_fn)dlsym(RTLD_NEXT, "syscall");
    }
    if (is_landlock(number)) {
        mark_hit();
        errno = ENOSYS;
        return -1;
    }
    va_list ap;
    va_start(ap, number);
    long a1 = va_arg(ap, long);
    long a2 = va_arg(ap, long);
    long a3 = va_arg(ap, long);
    long a4 = va_arg(ap, long);
    long a5 = va_arg(ap, long);
    long a6 = va_arg(ap, long);
    va_end(ap);
    return real(number, a1, a2, a3, a4, a5, a6);
}
