#include "snapshot.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef O_CLOEXEC
#define O_CLOEXEC 0
#endif
#ifndef O_BINARY
#define O_BINARY 0
#endif

#define UNDO_MAX_FILE_BYTES (16 * 1024 * 1024)

UndoEntry *undo_entry_new(const char *abs_path, bool existed, const char *backup_path) {
    UndoEntry *e = g_new0(UndoEntry, 1);
    e->abs_path = g_strdup(abs_path);
    e->existed = existed;
    e->backup_path = g_strdup(backup_path);
    return e;
}

void undo_entry_free(gpointer data) {
    UndoEntry *e = data;
    if (!e) {
        return;
    }
    g_free(e->abs_path);
    g_free(e->backup_path);
    g_free(e);
}

static bool copy_file_exact(const char *src, const char *dst) {
    int in_fd = open(src, O_RDONLY | O_CLOEXEC | O_BINARY);
    if (in_fd < 0) {
        return false;
    }
    struct stat st;
    if (fstat(in_fd, &st) < 0 || !S_ISREG(st.st_mode) || st.st_size > UNDO_MAX_FILE_BYTES) {
        close(in_fd);
        return false;
    }
    g_autofree char *parent = g_path_get_dirname(dst);
    if (g_mkdir_with_parents(parent, 0755) < 0) {
        close(in_fd);
        return false;
    }
    int mode = (st.st_mode & 0777) ? (int)(st.st_mode & 0777) : 0644;
    int out_fd = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_BINARY, mode);
    if (out_fd < 0) {
        close(in_fd);
        return false;
    }
    char buf[16384];
    ssize_t n;
    bool ok = true;
    while ((n = read(in_fd, buf, sizeof buf)) > 0) {
        ssize_t off = 0;
        while (off < n) {
            ssize_t w = write(out_fd, buf + off, (size_t)(n - off));
            if (w < 0 && errno == EINTR) {
                continue;
            }
            if (w <= 0) {
                ok = false;
                break;
            }
            off += w;
        }
        if (!ok) {
            break;
        }
    }
    if (n < 0) {
        ok = false;
    }
    close(in_fd);
    close(out_fd);
    if (!ok) {
        unlink(dst);
    }
    return ok;
}

UndoEntry *undo_capture_file(const char *root_path, int user_turn, const char *abs_path, int seq) {
    if (!root_path || !abs_path || !*abs_path) {
        return NULL;
    }
    struct stat st;
#ifdef _WIN32
    if (stat(abs_path, &st) < 0) {
#else
    if (lstat(abs_path, &st) < 0) {
#endif
        if (errno == ENOENT) {
            return undo_entry_new(abs_path, false, NULL);
        }
        return NULL;
    }
    if (!S_ISREG(st.st_mode) || st.st_size > UNDO_MAX_FILE_BYTES) {
        return NULL;
    }
    g_autofree char *ws_hash =
        g_compute_checksum_for_string(G_CHECKSUM_SHA256, root_path ? root_path : ".", -1);
    g_autofree char *ws_tag = g_strndup(ws_hash, 16);
    g_autofree char *turn_dir = g_strdup_printf("turn-%d", MAX(0, user_turn));
    g_autofree char *dir = g_build_filename(g_get_user_state_dir(), "colosseum", "undo", ws_tag,
                                            turn_dir, NULL);
    if (g_mkdir_with_parents(dir, 0700) < 0) {
        return NULL;
    }
    g_autofree char *bak = g_strdup_printf("%s%c%d.bak", dir, G_DIR_SEPARATOR, seq);
    if (!copy_file_exact(abs_path, bak)) {
        return NULL;
    }
    return undo_entry_new(abs_path, true, bak);
}

static void normalize_slashes(char *s) {
    for (char *p = s; p && *p; p++) {
        if (*p == '\\') {
            *p = '/';
        }
    }
}

static void prune_empty_parents_under(const char *root_path, const char *abs_file) {
    if (!root_path || !abs_file) {
        return;
    }
    g_autofree char *root_norm = g_strdup(root_path);
    normalize_slashes(root_norm);
    size_t rlen = strlen(root_norm);
    while (rlen > 1 && root_norm[rlen - 1] == '/') {
        root_norm[--rlen] = '\0';
    }
    g_autofree char *dir = g_path_get_dirname(abs_file);
    normalize_slashes(dir);
    while (dir && *dir && strcmp(dir, "/") != 0 && strcmp(dir, ".") != 0) {
        if (g_str_equal(dir, root_norm)) {
            break;
        }
        // Only prune empty directories strictly inside workspace root (not unrelated system dirs).
        if (strncmp(dir, root_norm, rlen) != 0 || dir[rlen] != '/') {
            break;
        }
        if (strstr(dir, "/.git") || strstr(dir, "/.colosseum")) {
            break;
        }
        if (rmdir(dir) != 0) {
            break;
        }
        char *parent = g_path_get_dirname(dir);
        g_free(dir);
        dir = parent;
    }
}

bool undo_restore_entries(const char *root_path, GPtrArray *entries, GPtrArray **redo_out,
                          int *files_changed) {
    if (files_changed) {
        *files_changed = 0;
    }
    GPtrArray *redo = redo_out ? g_ptr_array_new_with_free_func(undo_entry_free) : NULL;
    int changed = 0;
    int redo_seq = 0;

    if (entries) {
        for (guint i = entries->len; i > 0; i--) {
            UndoEntry *e = entries->pdata[i - 1];
            if (!e || !e->abs_path || !*e->abs_path) {
                continue;
            }
            // Capture current post-turn state for /redo before mutating back!
            if (redo) {
                UndoEntry *re = undo_capture_file(root_path, 0, e->abs_path, ++redo_seq);
                if (re) {
                    g_ptr_array_add(redo, re);
                }
            }
            if (e->existed) {
                if (e->backup_path && copy_file_exact(e->backup_path, e->abs_path)) {
                    unlink(e->backup_path);
                    changed++;
                }
            } else {
                if (unlink(e->abs_path) == 0) {
                    prune_empty_parents_under(root_path, e->abs_path);
                    changed++;
                }
            }
        }
    }
    if (redo_out) {
        *redo_out = redo;
    }
    if (files_changed) {
        *files_changed = changed;
    }
    return true;
}
