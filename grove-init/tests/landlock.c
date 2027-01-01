// Test-only launcher. Apply a real filesystem policy before executing grove-init.
#define _GNU_SOURCE
#include <err.h>
#include <fcntl.h>
#include <linux/landlock.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

static void allow(int ruleset, const char *path, __u64 rights) {
    int fd = open(path, O_PATH | O_CLOEXEC);
    if (fd < 0)
        err(1, "open %s", path);
    struct landlock_path_beneath_attr rule = {
        .allowed_access = rights,
        .parent_fd = fd,
    };
    if (syscall(SYS_landlock_add_rule, ruleset, LANDLOCK_RULE_PATH_BENEATH, &rule, 0) < 0)
        err(1, "landlock_add_rule %s", path);
    close(fd);
}

int main(int argc, char **argv) {
    if (argc < 4)
        errx(1, "expected HOME MEMORY EXECUTABLE [ARGS...]");

    const __u64 read = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
    const __u64 home = read | LANDLOCK_ACCESS_FS_WRITE_FILE |
                       LANDLOCK_ACCESS_FS_MAKE_REG | LANDLOCK_ACCESS_FS_REMOVE_FILE;
    struct landlock_ruleset_attr policy = {.handled_access_fs = home};
    int ruleset = syscall(SYS_landlock_create_ruleset, &policy, sizeof(policy), 0);
    if (ruleset < 0)
        err(1, "landlock_create_ruleset");

    // Dynamic loader, Python runtime and grove-init's descriptor enumeration.
    allow(ruleset, "/usr", read);
    allow(ruleset, "/lib", read);
    if (access("/lib64", F_OK) == 0)
        allow(ruleset, "/lib64", read);
    allow(ruleset, "/proc", read);
    allow(ruleset, argv[1], home);
    allow(ruleset, argv[2], read);
    allow(ruleset, argv[3], LANDLOCK_ACCESS_FS_READ_FILE);

    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0)
        err(1, "PR_SET_NO_NEW_PRIVS");
    if (syscall(SYS_landlock_restrict_self, ruleset, 0) < 0)
        err(1, "landlock_restrict_self");
    close(ruleset);
    execv(argv[3], argv + 3);
    err(1, "execv");
}
