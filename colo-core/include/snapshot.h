#pragma once
#include <glib.h>
#include <stdbool.h>

// Instant, copy-on-write file undo system (0 ms overhead before a turn, 0 bytes for untouched
// files, safe in huge non-git directories like ~/Desktop or ~/).

typedef struct {
    char *abs_path;    // absolute path of the file touched during the turn
    bool existed;      // true if file existed before the turn, false if newly created
    char *backup_path; // copy saved under .colosseum/undo/turn-<id>/... (NULL when !existed)
} UndoEntry;

UndoEntry *undo_entry_new(const char *abs_path, bool existed, const char *backup_path);
void undo_entry_free(gpointer data);

// Back up a single file right before it is created/modified/deleted.
// Returns a newly allocated UndoEntry (caller owns), or NULL if backup fails/skipped (>16 MiB).
UndoEntry *undo_capture_file(const char *root_path, int user_turn, const char *abs_path, int seq);

// Restore a list of UndoEntry* (in reverse order), restoring original contents or removing newly
// created files. If redo_out is non-NULL, populates it with UndoEntry* capturing post-turn state
// so /redo can reverse the /undo. Sets *files_changed to count of files restored/removed.
bool undo_restore_entries(const char *root_path, GPtrArray *entries, GPtrArray **redo_out,
                          int *files_changed);
