// exchange_probe <folder>...: does the disk below each folder have the two renames that write_swapping uses
// (fs_port.rs, rename2)? For Linux and Android, where the whole test binary is not built.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <unistd.h>

static void put(const char *p, const char *text) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0 || write(fd, text, strlen(text)) < 0) perror(p);
    close(fd);
}
static int holds(const char *p, const char *text) {
    char got[64] = {0};
    int fd = open(p, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, got, sizeof got - 1);
    close(fd);
    return n >= 0 && !strcmp(got, text);
}
static const char *swap(const char *a, const char *b, unsigned flags) {
    return syscall(SYS_renameat2, AT_FDCWD, a, AT_FDCWD, b, flags) ? strerror(errno) : "done";
}
int main(int argc, char **argv) {
    int bad = argc < 2;
    for (int i = 1; i < argc; i++) {
        char page[512], temp[512];
        struct statfs fs;
        snprintf(page, sizeof page, "%s/probe-page.org", argv[i]);
        snprintf(temp, sizeof temp, "%s/.probe-page.org.tmp", argv[i]);
        put(page, "user");
        put(temp, "holon");
        const char *kept = swap(temp, page, 1), *exchanged = swap(temp, page, 2);
        int right = !strcmp(exchanged, "done") ? holds(page, "holon") && holds(temp, "user")
                                               : holds(page, "user") && holds(temp, "holon");
        unlink(page);
        put(temp, "new");
        const char *created = swap(temp, page, 1);
        right &= !strcmp(created, "done") ? holds(page, "new") && access(temp, F_OK)
                                          : holds(temp, "new") && access(page, F_OK);
        bad |= !right || statfs(argv[i], &fs);
        printf("DISK %s type=0x%lx no-replace over a file: %s; to a free name: %s; exchange: %s; texts %s\n", argv[i],
               (unsigned long)fs.f_type, kept, created, exchanged, right ? "right" : "WRONG");
        unlink(page);
        unlink(temp);
    }
    return bad;
}
