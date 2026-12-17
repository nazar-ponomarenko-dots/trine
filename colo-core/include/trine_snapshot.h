#ifndef COLO_CORE_TRINE_SNAPSHOT_H
#define COLO_CORE_TRINE_SNAPSHOT_H
#include <stddef.h>

/* Per-step pre-images of files touched by the agent, for atomic rollback.
 * Opaque handle: trine owns the Rust wrapper, the C core owns the data. */
typedef struct TrineSnapshotStore TrineSnapshotStore;

TrineSnapshotStore *trine_snapshot_new(void);
void trine_snapshot_free(TrineSnapshotStore *store);

/* Record (once per step/path) the current bytes of abs_path. A missing file is
 * recorded as "did not exist". Returns 0 or a negative errno. */
int trine_snapshot_capture(TrineSnapshotStore *store, unsigned step, const char *rel_path,
                           const char *abs_path);
int trine_snapshot_has_step(const TrineSnapshotStore *store, unsigned step);

/* Copy of the recorded pre-image (malloc'd, caller frees with trine_free);
 * *existed is 0 for files that were created during the step. NULL when the
 * step/path was never captured. */
char *trine_snapshot_pre_image(const TrineSnapshotStore *store, unsigned step,
                               const char *rel_path, size_t *out_len, int *existed);

/* Restore a step in reverse order and drop it. Returns the number of restored
 * paths (and fills *restored_out with malloc'd names), or a negative errno. */
int trine_snapshot_rollback(TrineSnapshotStore *store, unsigned step, const char *workspace_root,
                            char ***restored_out);

/* Roll back the highest step: 1 and *step_out set when something was undone,
 * 0 when there is nothing to undo, or a negative errno. */
int trine_snapshot_undo_last(TrineSnapshotStore *store, const char *workspace_root,
                             unsigned *step_out);

/* Sorted ascending step ids (malloc'd; free with trine_free). */
size_t trine_snapshot_steps(const TrineSnapshotStore *store, unsigned **steps_out);
void trine_string_array_free(char **array, size_t count);

#endif
