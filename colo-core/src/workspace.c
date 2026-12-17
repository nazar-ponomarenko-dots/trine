#include "arena.h"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef O_CLOEXEC
#define O_CLOEXEC 0
#endif
#ifndef O_BINARY
#define O_BINARY 0
#endif

static bool is_abs_path(const char *p) {
    if (!p || !*p) {
        return false;
    }
    if (p[0] == '/' || p[0] == '\\') {
        return true;
    }
#ifdef _WIN32
    if (g_ascii_isalpha(p[0]) && p[1] == ':') {
        return true;
    }
#endif
    return false;
}

#ifdef _WIN32
#define WIN_ROOT_BASE 10000
static GMutex g_win_roots_lock;
static GPtrArray *g_win_roots;

int workspace_open_root(const char *path) {
    if (!path || !*path || !g_file_test(path, G_FILE_TEST_IS_DIR)) {
        errno = ENOTDIR;
        return -1;
    }
    g_mutex_lock(&g_win_roots_lock);
    if (!g_win_roots) {
        g_win_roots = g_ptr_array_new();
    }
    int slot = -1;
    for (guint i = 0; i < g_win_roots->len; i++) {
        if (!g_win_roots->pdata[i]) {
            g_win_roots->pdata[i] = g_strdup(path);
            slot = (int)i;
            break;
        }
    }
    if (slot < 0) {
        slot = (int)g_win_roots->len;
        g_ptr_array_add(g_win_roots, g_strdup(path));
    }
    g_mutex_unlock(&g_win_roots_lock);
    return WIN_ROOT_BASE + slot;
}

void workspace_close_root(int root) {
    if (root < WIN_ROOT_BASE) {
        return;
    }
    guint idx = (guint)(root - WIN_ROOT_BASE);
    g_mutex_lock(&g_win_roots_lock);
    if (g_win_roots && idx < g_win_roots->len && g_win_roots->pdata[idx]) {
        g_free(g_win_roots->pdata[idx]);
        g_win_roots->pdata[idx] = NULL;
    }
    g_mutex_unlock(&g_win_roots_lock);
}

static char *win_resolve_path(int root, const char *expanded) {
    if (is_abs_path(expanded)) {
        return g_strdup(expanded);
    }
    if (root < WIN_ROOT_BASE) {
        errno = EBADF;
        return NULL;
    }
    guint idx = (guint)(root - WIN_ROOT_BASE);
    g_mutex_lock(&g_win_roots_lock);
    const char *base = (g_win_roots && idx < g_win_roots->len) ? g_win_roots->pdata[idx] : NULL;
    char *joined = base ? g_build_filename(base, expanded, NULL) : NULL;
    g_mutex_unlock(&g_win_roots_lock);
    if (!joined) {
        errno = EBADF;
    }
    return joined;
}
#else
int workspace_open_root(const char *path) {
    if (!path || !*path) {
        errno = ENOENT;
        return -1;
    }
    return open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
}

void workspace_close_root(int root) {
    if (root >= 0) {
        close(root);
    }
}
#endif

static char *failure(const char **kind, const char *code, const char *detail) {
    *kind = "err";
    return g_strdup_printf("read %s: %s", code, detail);
}
static bool is_secret_name(const char *part) {
    return !strcmp(part, ".env") || g_str_has_prefix(part, ".env.");
}
static bool is_dir_hidden(const char *part) {
    return !strcmp(part, ".git") || !strcmp(part, ".colosseum") || is_secret_name(part);
}
static bool allowed_colosseum_read(const char *part) {
    return !strcmp(part, "tmp") || !strcmp(part, "sketchpad") || !strcmp(part, "out") ||
           !strcmp(part, "run") || !strcmp(part, "skills") || !strcmp(part, "reports");
}
static bool allowed_colosseum_write(const char *part) {
    return !strcmp(part, "tmp") || !strcmp(part, "sketchpad");
}

static char *expand_tilde(const char *path) {
    if (!path) {
        return g_strdup("");
    }
    if (path[0] == '~' && (path[1] == '/' || path[1] == '\\' || path[1] == '\0')) {
        const char *home = g_get_home_dir();
        if (home && *home) {
            return g_strconcat(home, path + 1, NULL);
        }
    }
#ifdef _WIN32
    // Normalize MSYS2 / Git Bash drive paths like `/c/Users/...` -> `C:/Users/...`
    // so &read/&write/&edit agree with MSYS2 bash.exe instead of writing to `C:\c\...`.
    if ((path[0] == '/' || path[0] == '\\') && g_ascii_isalpha(path[1]) &&
        (path[2] == '/' || path[2] == '\\' || path[2] == '\0')) {
        return g_strdup_printf("%c:%s", g_ascii_toupper(path[1]), path[2] ? path + 2 : "/");
    }
    if (g_ascii_isalpha(path[0]) && path[1] == ':') {
        char *out = g_strdup(path);
        out[0] = (char)g_ascii_toupper(out[0]);
        return out;
    }
#endif
    return g_strdup(path);
}

// Validate path components against internal harness/secret rules while allowing absolute and ../ paths.
static bool check_path_policy(const char *path, bool for_write) {
    if (!path || !*path) {
        return false;
    }
    g_auto(GStrv) parts = g_strsplit_set(path, "/\\", -1);
    for (int i = 0; parts[i]; i++) {
        const char *part = parts[i];
        if (!*part || !strcmp(part, ".")) {
            continue;
        }
        if (is_secret_name(part)) {
            return false;
        }
        if (!strcmp(part, ".git")) {
            return false;
        }
        if (!strcmp(part, ".colosseum")) {
            const char *sub = parts[i + 1];
            if (!sub || !*sub) {
                return false;
            }
            if (for_write ? !allowed_colosseum_write(sub) : !allowed_colosseum_read(sub)) {
                return false;
            }
        }
    }
    return true;
}

static int by_name(gconstpointer a, gconstpointer b) {
    return strcmp(*(char *const *)a, *(char *const *)b);
}
static char *read_dir_stream(DIR *dir, const char *path, const char **kind) {
    g_autoptr(GPtrArray) entries = g_ptr_array_new_with_free_func(g_free);
    struct dirent *e;
    errno = 0;
    while ((e = readdir(dir))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..") || is_dir_hidden(e->d_name)) {
            continue;
        }
        if (entries->len == 10000) {
            closedir(dir);
            return failure(kind, "limit", "directory exceeds 10000 entries");
        }
        g_autofree char *utf = g_utf8_make_valid(e->d_name, -1);
        for (char *p = utf; *p; p++) {
            if ((unsigned char)*p < 32 || *p == 127) {
                *p = '?';
            }
        }
        const char *bare = utf + strspn(utf, "\\");
        g_ptr_array_add(
            entries,
            g_strdup_printf("%s%s", *bare == '&' || g_str_has_prefix(bare, "§") ? "\\" : "", utf));
    }
    int err = errno;
    closedir(dir);
    if (err) {
        return failure(kind, "io", g_strerror(err));
    }
    g_ptr_array_sort(entries, by_name);
    GString *out = g_string_new(NULL);
    g_string_append_printf(out, "read %s: %u entries", path, entries->len);
    for (guint i = 0; i < MIN(entries->len, 100u); i++) {
        g_string_append_printf(out, "\n%s", (char *)entries->pdata[i]);
    }
    if (entries->len > 100) {
        g_string_append(out, "\n… (first 100 entries)");
    }
    return g_string_free(out, false);
}

#ifndef _WIN32
static int open_path(int root, const char *raw_path) {
    g_autofree char *expanded = expand_tilde(raw_path);
    if (!check_path_policy(expanded, false)) {
        errno = EACCES;
        return -1;
    }
    if (expanded[0] == '/') {
        return open(expanded, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    }
    return openat(root, expanded, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
}

static char *directory(int fd, const char *path, const char **kind) {
    DIR *dir = fdopendir(fd);
    if (!dir) {
        close(fd);
        return failure(kind, "io", g_strerror(errno));
    }
    return read_dir_stream(dir, path, kind);
}
#endif

char *workspace_read(int root, const char *argument, const char **kind) {
    *kind = "out";
    g_autofree char *path = g_strdup(argument);
    unsigned long first = 1, last = G_MAXINT;
    char *colon = strrchr(path, ':');
    if (colon && g_ascii_isdigit(colon[1])) {
        char *dash, *end;
        unsigned long n = strtoul(colon + 1, &dash, 10);
        if (*dash == '-' && g_ascii_isdigit(dash[1])) {
            unsigned long m = strtoul(dash + 1, &end, 10);
            if (!*end) {
                if (!n || m < n || m > G_MAXINT) {
                    return failure(kind, "range", "invalid line range");
                }
                *colon = '\0';
                first = n;
                last = m;
            }
        }
    }
#ifdef _WIN32
    g_autofree char *expanded = expand_tilde(path);
    if (!check_path_policy(expanded, false)) {
        return failure(kind, "denied", path);
    }
    g_autofree char *full = win_resolve_path(root, expanded);
    if (!full) {
        return failure(kind, "denied", path);
    }
    struct stat st;
    if (stat(full, &st) < 0) {
        return failure(kind, errno == ENOENT ? "notfound" : "denied", path);
    }
    if (S_ISDIR(st.st_mode)) {
        DIR *dir = opendir(full);
        if (!dir) {
            return failure(kind, "io", g_strerror(errno));
        }
        return read_dir_stream(dir, path, kind);
    }
    if (!S_ISREG(st.st_mode)) {
        return failure(kind, "denied", "expected a regular file or directory");
    }
    int fd = open(full, O_RDONLY | O_BINARY);
    if (fd < 0) {
        return failure(kind, errno == ENOENT ? "notfound" : "denied", path);
    }
#else
    int fd = open_path(root, path);
    if (fd < 0) {
        return failure(kind, errno == ENOENT ? "notfound" : "denied", path);
    }
    struct stat st;
    if (fstat(fd, &st) < 0) {
        close(fd);
        return failure(kind, "io", path);
    }
    if (S_ISDIR(st.st_mode)) {
        return directory(fd, path, kind);
    }
    if (!S_ISREG(st.st_mode)) {
        close(fd);
        return failure(kind, "denied", "expected a regular file or directory");
    }
#endif
    const size_t max = 2 * 1024 * 1024;
    g_autoptr(GByteArray) bytes = g_byte_array_new();
    unsigned char buf[8192];
    ssize_t n = 0;
    while (bytes->len <= max) {
        n = read(fd, buf, sizeof buf);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            break;
        }
        g_byte_array_append(bytes, buf, (guint)n);
    }
    close(fd);
    if (bytes->len > max) {
        return failure(kind, "limit", "file exceeds 2 MiB");
    }
    if (n < 0) {
        return failure(kind, "io", path);
    }
    if (bytes->len && memchr(bytes->data, 0, bytes->len)) {
        return failure(kind, "binary", path);
    }
    if (bytes->len && !g_utf8_validate((char *)bytes->data, bytes->len, NULL)) {
        return failure(kind, "encoding", path);
    }
    g_byte_array_append(bytes, (const guint8 *)"", 1);
    char *p = (char *)bytes->data;
    GString *out = g_string_new(NULL);
    g_string_append_printf(out, "read %s", path);
    unsigned long line = 0, shown = 0, next = 0;
    size_t characters = 0;
    while (*p) {
        char *end = strchr(p, '\n');
        if (end) {
            *end = 0;
        }
        line++;
        if (line >= first && line <= last) {
            glong length = g_utf8_strlen(p, -1);
            size_t display = MIN(length, 2000) + (length > 2000);
            if (!next && (shown == 300 || characters + display > 20000)) {
                next = line;
            }
            if (!next) {
                if (length > 2000) {
                    *g_utf8_offset_to_pointer(p, 2000) = 0;
                }
                g_string_append_printf(out, "\n%lu\t%s%s", line, p, length > 2000 ? "…" : "");
                shown++;
                characters += display;
            }
        }
        if (!end) {
            break;
        }
        p = end + 1;
    }
    g_autofree char *header = g_strdup_printf(" lines=%lu-%lu/%lu", shown ? first : 0,
                                              shown ? first + shown - 1 : 0, line);
    g_string_insert(out, 5 + (gssize)strlen(path), header);
    if (next) {
        g_string_append_printf(out, "\n… next=%lu", next);
    }
    return g_string_free(out, false);
}

static char *write_failure(const char **kind, const char *code, const char *detail) {
    *kind = "err";
    return g_strdup_printf("write %s: %s", code, detail);
}

#ifndef _WIN32
static bool mkdir_parents_at(int root, const char *rel_dir) {
    if (!rel_dir || !*rel_dir || !strcmp(rel_dir, ".")) {
        return true;
    }
    g_auto(GStrv) parts = g_strsplit(rel_dir, "/", -1);
    GString *acc = g_string_new(NULL);
    for (int i = 0; parts[i]; i++) {
        if (!*parts[i] || !strcmp(parts[i], ".")) {
            continue;
        }
        if (acc->len) {
            g_string_append_c(acc, '/');
        }
        g_string_append(acc, parts[i]);
        if (strcmp(parts[i], "..") != 0) {
            if (mkdirat(root, acc->str, 0755) < 0 && errno != EEXIST) {
                g_string_free(acc, true);
                return false;
            }
        }
    }
    g_string_free(acc, true);
    return true;
}
#endif

char *workspace_write(int root, const char *argument, const char *body, const char **kind) {
    *kind = "out";
    g_autofree char *expanded = expand_tilde(argument);
    if (!check_path_policy(expanded, true)) {
        return write_failure(kind, "denied", argument ? argument : "");
    }
    struct stat st;
    bool existed = false;
    int fd = -1;
#ifdef _WIN32
    g_autofree char *full = win_resolve_path(root, expanded);
    if (!full) {
        return write_failure(kind, "denied", argument ? argument : "");
    }
    g_autofree char *parent = g_path_get_dirname(full);
    if (g_mkdir_with_parents(parent, 0755) < 0) {
        return write_failure(kind, "io", argument);
    }
    existed = stat(full, &st) == 0;
    if (existed && !S_ISREG(st.st_mode)) {
        return write_failure(kind, "denied", argument);
    }
    fd = open(full, O_WRONLY | O_CREAT | O_TRUNC | O_BINARY, 0644);
#else
    bool is_abs = is_abs_path(expanded);
    g_autofree char *parent = g_path_get_dirname(expanded);
    if (is_abs) {
        if (g_mkdir_with_parents(parent, 0755) < 0) {
            return write_failure(kind, "io", argument);
        }
    } else {
        if (!mkdir_parents_at(root, parent)) {
            return write_failure(kind, "io", argument);
        }
    }
    existed = (is_abs ? stat(expanded, &st) : fstatat(root, expanded, &st, 0)) == 0;
    if (existed && !S_ISREG(st.st_mode)) {
        return write_failure(kind, "denied", argument);
    }
    fd = is_abs ? open(expanded, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644)
                : openat(root, expanded, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
#endif
    if (fd < 0) {
        return write_failure(kind, errno == EACCES ? "denied" : "io", argument);
    }
    const char *text = body ? body : "";
    size_t len = strlen(text);
    bool add_nl = len > 0 && text[len - 1] != '\n';
    size_t off = 0;
    while (off < len) {
        ssize_t w = write(fd, text + off, len - off);
        if (w < 0 && errno == EINTR) {
            continue;
        }
        if (w <= 0) {
            close(fd);
            return write_failure(kind, "io", argument);
        }
        off += (size_t)w;
    }
    if (add_nl) {
        if (write(fd, "\n", 1) != 1) {
            close(fd);
            return write_failure(kind, "io", argument);
        }
    }
    close(fd);
    unsigned long lines = 0;
    for (size_t i = 0; i < len; i++) {
        if (text[i] == '\n') {
            lines++;
        }
    }
    if (add_nl) {
        lines++;
    }
    return g_strdup_printf("write %s: %s, %lu lines", argument, existed ? "updated" : "created",
                           lines);
}
