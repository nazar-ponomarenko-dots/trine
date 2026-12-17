/* trine-critical snapshots: per-step pre-images for atomic rollback/undo.
 *
 * The data model mirrors trine's SnapshotStore: one entry per step and
 * workspace-relative path, holding exact bytes or "did not exist yet".
 * Restoring resolves each path through trine_resolve_workspace_path, so a
 * snapshot can never write outside the workspace. */
#include "trine_snapshot.h"

#include "trine_fs.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

typedef struct {
    char *rel_path;
    int existed;
    unsigned char *bytes;
    size_t len;
} SnapshotEntry;

typedef struct {
    unsigned step;
    SnapshotEntry *entries;
    size_t len;
    size_t cap;
} SnapshotStep;

struct TrineSnapshotStore {
    SnapshotStep *steps;
    size_t len;
    size_t cap;
};

TrineSnapshotStore *trine_snapshot_new(void) {
    return calloc(1, sizeof(TrineSnapshotStore));
}

static void step_free(SnapshotStep *step) {
    for (size_t i = 0; i < step->len; i++) {
        free(step->entries[i].rel_path);
        free(step->entries[i].bytes);
    }
    free(step->entries);
    step->entries = NULL;
    step->len = 0;
    step->cap = 0;
}

void trine_snapshot_free(TrineSnapshotStore *store) {
    if (!store) {
        return;
    }
    for (size_t i = 0; i < store->len; i++) {
        step_free(&store->steps[i]);
    }
    free(store->steps);
    free(store);
}

void trine_string_array_free(char **array, size_t count) {
    if (!array) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        free(array[i]);
    }
    free(array);
}

static SnapshotStep *find_step(const TrineSnapshotStore *store, unsigned step_id) {
    for (size_t i = 0; i < store->len; i++) {
        if (store->steps[i].step == step_id) {
            return &store->steps[i];
        }
    }
    return NULL;
}

static SnapshotStep *get_or_create_step(TrineSnapshotStore *store, unsigned step_id) {
    SnapshotStep *existing = find_step(store, step_id);
    if (existing) {
        return existing;
    }
    if (store->len == store->cap) {
        size_t grown = store->cap ? store->cap * 2 : 8;
        SnapshotStep *next = realloc(store->steps, grown * sizeof(SnapshotStep));
        if (!next) {
            return NULL;
        }
        store->steps = next;
        store->cap = grown;
    }
    SnapshotStep *step = &store->steps[store->len++];
    memset(step, 0, sizeof(*step));
    step->step = step_id;
    return step;
}

static int step_push(SnapshotStep *step, SnapshotEntry entry) {
    if (step->len == step->cap) {
        size_t grown = step->cap ? step->cap * 2 : 8;
        SnapshotEntry *next = realloc(step->entries, grown * sizeof(SnapshotEntry));
        if (!next) {
            return -ENOMEM;
        }
        step->entries = next;
        step->cap = grown;
    }
    step->entries[step->len++] = entry;
    return 0;
}

int trine_snapshot_capture(TrineSnapshotStore *store, unsigned step_id, const char *rel_path,
                           const char *abs_path) {
    if (!store || !rel_path || !abs_path) {
        return -EINVAL;
    }
    SnapshotStep *step = get_or_create_step(store, step_id);
    if (!step) {
        return -ENOMEM;
    }
    for (size_t i = 0; i < step->len; i++) {
        if (strcmp(step->entries[i].rel_path, rel_path) == 0) {
            return 0;
        }
    }
    char *bytes = NULL;
    size_t len = 0;
    int rc = trine_fs_read_text(abs_path, &bytes, &len);
    int existed = 1;
    if (rc == -ENOENT) {
        rc = 0;
        existed = 0;
        bytes = NULL;
        len = 0;
    }
    if (rc != 0) {
        free(bytes);
        return rc;
    }
    SnapshotEntry entry = {
        .rel_path = strdup(rel_path),
        .existed = existed,
        .bytes = (unsigned char *)bytes,
        .len = len,
    };
    if (!entry.rel_path) {
        free(bytes);
        return -ENOMEM;
    }
    rc = step_push(step, entry);
    if (rc != 0) {
        free(entry.rel_path);
        free(entry.bytes);
    }
    return rc;
}

int trine_snapshot_has_step(const TrineSnapshotStore *store, unsigned step_id) {
    return store && find_step(store, step_id) ? 1 : 0;
}

char *trine_snapshot_pre_image(const TrineSnapshotStore *store, unsigned step_id,
                               const char *rel_path, size_t *out_len, int *existed) {
    if (out_len) {
        *out_len = 0;
    }
    if (existed) {
        *existed = 0;
    }
    const SnapshotStep *step = store ? find_step(store, step_id) : NULL;
    if (!step || !rel_path) {
        return NULL;
    }
    for (size_t i = step->len; i > 0; i--) {
        const SnapshotEntry *entry = &step->entries[i - 1];
        if (strcmp(entry->rel_path, rel_path) != 0) {
            continue;
        }
        char *copy = malloc(entry->len + 1);
        if (!copy) {
            return NULL;
        }
        if (entry->len) {
            memcpy(copy, entry->bytes, entry->len);
        }
        copy[entry->len] = '\0';
        if (out_len) {
            *out_len = entry->len;
        }
        if (existed) {
            *existed = entry->existed;
        }
        return copy;
    }
    return NULL;
}

static int mkdir_parents(const char *path) {
    char *copy = strdup(path);
    if (!copy) {
        return -ENOMEM;
    }
    char *slash = strrchr(copy, '/');
    if (!slash) {
        free(copy);
        return 0;
    }
    if (slash == copy) {
        free(copy);
        return 0;
    }
    *slash = '\0';
    for (char *p = copy + 1; *p; p++) {
        if (*p != '/') {
            continue;
        }
        *p = '\0';
        if (mkdir(copy, 0755) < 0 && errno != EEXIST) {
            int error = errno;
            free(copy);
            return -error;
        }
        *p = '/';
    }
    int rc = 0;
    if (mkdir(copy, 0755) < 0 && errno != EEXIST) {
        rc = -errno;
    }
    free(copy);
    return rc;
}

static int restore_entry(const SnapshotEntry *entry, const char *workspace_root) {
    char *target = NULL;
    int rc = trine_resolve_workspace_path(workspace_root, entry->rel_path, &target);
    if (rc != 0) {
        return rc;
    }
    if (entry->existed) {
        rc = mkdir_parents(target);
        if (rc == 0) {
            rc = trine_fs_write_text(target, (const char *)entry->bytes, entry->len);
        }
    } else if (unlink(target) < 0 && errno != ENOENT) {
        rc = -errno;
    }
    free(target);
    return rc;
}

int trine_snapshot_rollback(TrineSnapshotStore *store, unsigned step_id,
                            const char *workspace_root, char ***restored_out) {
    if (!store || !workspace_root) {
        return -EINVAL;
    }
    if (restored_out) {
        *restored_out = NULL;
    }
    SnapshotStep *step = find_step(store, step_id);
    if (!step) {
        return 0;
    }
    size_t count = step->len;
    char **restored = count ? calloc(count, sizeof(char *)) : NULL;
    if (count && !restored) {
        return -ENOMEM;
    }
    int rc = 0;
    for (size_t i = count; i > 0; i--) {
        rc = restore_entry(&step->entries[i - 1], workspace_root);
        if (rc != 0) {
            break;
        }
    }
    if (rc == 0) {
        for (size_t i = 0; i < count; i++) {
            restored[i] = strdup(step->entries[i].rel_path);
        }
    }
    /* Drop the step either way: the Rust original removes it before
       restoring. */
    step_free(step);
    size_t index = (size_t)(step - store->steps);
    store->steps[index] = store->steps[store->len - 1];
    store->len--;
    if (rc != 0) {
        trine_string_array_free(restored, count);
        return rc;
    }
    if (restored_out) {
        *restored_out = restored;
    } else {
        trine_string_array_free(restored, count);
    }
    return (int)count;
}

int trine_snapshot_undo_last(TrineSnapshotStore *store, const char *workspace_root,
                             unsigned *step_out) {
    if (!store || !workspace_root || !step_out) {
        return -EINVAL;
    }
    unsigned highest = 0;
    int found = 0;
    for (size_t i = 0; i < store->len; i++) {
        if (!found || store->steps[i].step > highest) {
            highest = store->steps[i].step;
            found = 1;
        }
    }
    if (!found) {
        return 0;
    }
    int rc = trine_snapshot_rollback(store, highest, workspace_root, NULL);
    if (rc < 0) {
        return rc;
    }
    *step_out = highest;
    return 1;
}

size_t trine_snapshot_steps(const TrineSnapshotStore *store, unsigned **steps_out) {
    if (steps_out) {
        *steps_out = NULL;
    }
    if (!store || store->len == 0) {
        return 0;
    }
    unsigned *steps = malloc(store->len * sizeof(unsigned));
    if (!steps) {
        return 0;
    }
    for (size_t i = 0; i < store->len; i++) {
        steps[i] = store->steps[i].step;
    }
    for (size_t i = 1; i < store->len; i++) {
        unsigned value = steps[i];
        size_t j = i;
        while (j > 0 && steps[j - 1] > value) {
            steps[j] = steps[j - 1];
            j--;
        }
        steps[j] = value;
    }
    if (steps_out) {
        *steps_out = steps;
    } else {
        free(steps);
    }
    return store->len;
}
