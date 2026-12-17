/* trine-critical exact file IO.
 *
 * Colosseum's workspace.c renders reads as numbered text and normalizes writes.
 * trine needs the opposite: exact bytes for its hashline state and edits. These
 * helpers are deliberately tiny POSIX code with no GLib, so they can live in
 * the shared core without dragging a UI/runtime dependency into trine. */
#include "trine_fs.h"

#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef O_CLOEXEC
#define O_CLOEXEC 0
#endif

int trine_fs_read_text(const char *path, char **out, size_t *out_len) {
    if (!path || !out || !out_len) {
        return -EINVAL;
    }
    *out = NULL;
    *out_len = 0;
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return -errno;
    }
    struct stat st;
    if (fstat(fd, &st) < 0) {
        int error = errno;
        close(fd);
        return -error;
    }
    if (S_ISDIR(st.st_mode)) {
        close(fd);
        return -EISDIR;
    }
    size_t capacity = st.st_size > 0 ? (size_t)st.st_size + 1 : 8192;
    size_t len = 0;
    char *buffer = malloc(capacity);
    if (!buffer) {
        close(fd);
        return -ENOMEM;
    }
    for (;;) {
        if (len == capacity) {
            size_t grown = capacity * 2;
            char *next = realloc(buffer, grown);
            if (!next) {
                free(buffer);
                close(fd);
                return -ENOMEM;
            }
            buffer = next;
            capacity = grown;
        }
        ssize_t n = read(fd, buffer + len, capacity - len);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n < 0) {
            int error = errno;
            free(buffer);
            close(fd);
            return -error;
        }
        if (n == 0) {
            break;
        }
        len += (size_t)n;
    }
    close(fd);
    buffer[len] = '\0';
    *out = buffer;
    *out_len = len;
    return 0;
}

int trine_fs_write_text(const char *path, const char *content, size_t len) {
    if (!path || (!content && len)) {
        return -EINVAL;
    }
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (fd < 0) {
        return -errno;
    }
    size_t offset = 0;
    while (offset < len) {
        ssize_t n = write(fd, content + offset, len - offset);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            int error = n < 0 ? errno : EIO;
            close(fd);
            return -error;
        }
        offset += (size_t)n;
    }
    if (close(fd) < 0) {
        return -errno;
    }
    return 0;
}

void trine_free(void *pointer) {
    free(pointer);
}

static char *join2(const char *left, const char *right) {
    size_t left_len = strlen(left);
    size_t right_len = strlen(right);
    int needs_sep = left_len && left[left_len - 1] != '/';
    char *out = malloc(left_len + needs_sep + right_len + 1);
    if (!out) {
        return NULL;
    }
    memcpy(out, left, left_len);
    size_t offset = left_len;
    if (needs_sep) {
        out[offset++] = '/';
    }
    memcpy(out + offset, right, right_len);
    out[offset + right_len] = '\0';
    return out;
}

/* Lexically normalize a path: collapse //, drop ".", resolve "..".
 * Keeps an absolute path absolute, like Rust's PathBuf components loop. */
static char *lexical_clean(const char *path) {
    size_t len = strlen(path);
    char *out = malloc(len + 4);
    if (!out) {
        return NULL;
    }
    size_t offset = 0;
    int absolute = path[0] == '/';
    const char *cursor = path;
    while (*cursor) {
        while (*cursor == '/') {
            cursor++;
        }
        const char *start = cursor;
        while (*cursor && *cursor != '/') {
            cursor++;
        }
        size_t part = (size_t)(cursor - start);
        if (part == 0 || (part == 1 && start[0] == '.')) {
            continue;
        }
        if (part == 2 && start[0] == '.' && start[1] == '.') {
            if (offset > 0) {
                while (offset > 0 && out[offset - 1] != '/') {
                    offset--;
                }
                if (offset > 0) {
                    offset--;
                }
            } else {
                memcpy(out + offset, "..", 2);
                offset += 2;
            }
            continue;
        }
        if (offset) {
            out[offset++] = '/';
        }
        memcpy(out + offset, start, part);
        offset += part;
    }
    if (absolute) {
        memmove(out + 1, out, offset);
        out[0] = '/';
        offset++;
    }
    out[offset] = '\0';
    return out;
}

int trine_resolve_workspace_path(const char *root, const char *user_path, char **out) {
    if (!root || !user_path || !out) {
        return -EINVAL;
    }
    *out = NULL;
    char *root_canon = realpath(root, NULL);
    if (!root_canon) {
        return -errno;
    }
    char *joined = NULL;
    if (user_path[0] == '/') {
        joined = lexical_clean(user_path);
    } else {
        char *combined = join2(root_canon, user_path);
        if (combined) {
            joined = lexical_clean(combined);
            free(combined);
        }
    }
    if (!joined) {
        free(root_canon);
        return -ENOMEM;
    }
    char *resolved = realpath(joined, NULL);
    if (!resolved) {
        char *existing = strdup(joined);
        char **suffix = NULL;
        size_t suffix_len = 0;
        size_t suffix_cap = 0;
        while (existing) {
            resolved = realpath(existing, NULL);
            if (resolved) {
                break;
            }
            char *slash = strrchr(existing, '/');
            if (!slash) {
                break;
            }
            char *name = strdup(slash + 1);
            if (!name) {
                break;
            }
            if (slash == existing) {
                existing[1] = '\0';
            } else {
                *slash = '\0';
            }
            if (suffix_len == suffix_cap) {
                size_t grown = suffix_cap ? suffix_cap * 2 : 8;
                char **next = realloc(suffix, grown * sizeof(char *));
                if (!next) {
                    free(name);
                    break;
                }
                suffix = next;
                suffix_cap = grown;
            }
            suffix[suffix_len++] = name;
        }
        free(existing);
        if (!resolved) {
            resolved = strdup("/");
        }
        for (size_t i = suffix_len; i > 0 && resolved; i--) {
            char *next = join2(resolved, suffix[i - 1]);
            free(resolved);
            resolved = next;
            free(suffix[i - 1]);
        }
        free(suffix);
        if (!resolved) {
            free(joined);
            free(root_canon);
            return -ENOMEM;
        }
        char *cleaned = lexical_clean(resolved);
        free(resolved);
        resolved = cleaned;
        if (!resolved) {
            free(joined);
            free(root_canon);
            return -ENOMEM;
        }
    }
    size_t root_len = strlen(root_canon);
    int inside = strncmp(resolved, root_canon, root_len) == 0 &&
                 (resolved[root_len] == '/' || resolved[root_len] == '\0');
    free(root_canon);
    free(joined);
    if (!inside) {
        free(resolved);
        return -EPERM;
    }
    *out = resolved;
    return 0;
}
