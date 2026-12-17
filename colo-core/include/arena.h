#pragma once
#include "profile.h"
#include <glib.h>
#include <sqlite3.h>

#define MESSAGE_LIMIT (256 * 1024)
typedef enum { COMPLETE, LENGTH, STREAM_ERROR, FILTER, UNKNOWN } Finish;
typedef struct {
    const char *name;
    char *argument;
    GString *body;
    int line;
} Block;
typedef struct {
    GPtrArray *blocks;
    size_t kept_bytes;      // Raw transcript prefix, before a forged section.
    char *issue, *detail;   // Gate diagnostic; parse errors clear the entire batch.
    char *partial;          // Display only. Never becomes authoritative state.
    char *trailing_preview; // First non-empty line ignored after &end in lenient mode.
    bool trailing_after_end;
    bool only_end;
    bool ended;
} Batch;
Batch *protocol_parse(const char *data, size_t size, Finish finish);
Batch *protocol_parse_with_profile(const char *data, size_t size, Finish finish,
                                   const ProtocolProfile *profile);
void batch_free(Batch *batch);
const char *finish_name(Finish finish);
bool finish_parse(const char *s, Finish *finish);

// Confined workspace actions. Result body already escapes protocol sigils.
int workspace_open_root(const char *path);
void workspace_close_root(int root);
char *workspace_read(int root, const char *argument, const char **kind);
char *workspace_write(int root, const char *argument, const char *body, const char **kind);

typedef struct {
    char *kind, *body;
    int turn;
    gint64 elapsed_us, cycle_us;
    int id;
    char *answer;
} Event;
typedef struct {
    sqlite3 *db;
    GMutex lock;
    int root, id, last_turn;
    bool interactive;
    char *path;
    char error[256];
} Session;
bool session_open(Session *s, const char *root, const char *database);
bool session_switch_root(Session *s, const char *new_root, char *err, size_t err_size);
void session_close(Session *s);
bool session_new(Session *s);
bool session_resume(Session *s, int id);
bool session_delete(Session *s, int id);
bool session_rename(Session *s, const char *title);
bool session_rename_id(Session *s, int sid, const char *title);
bool session_has_custom_title(Session *s, int sid);
bool session_record_undo_file(Session *s, int user_turn, const char *abs_path, bool existed,
                              const char *backup_path);
bool session_undo_turn(Session *s, char **prompt_out, GPtrArray **undo_entries_out,
                       int *turns_removed_out);
bool session_undo_from_turn(Session *s, int from_turn, char **prompt_out,
                            GPtrArray **undo_entries_out, int *turns_removed_out);
char *session_export_markdown(Session *s);
bool session_apply(Session *s, const char *raw, size_t size, Finish finish, bool *accepted);
// Commit the batch returned by protocol_parse for these raw bytes (caller retains ownership).
bool session_apply_batch(Session *s, const char *raw, const Batch *batch, Finish finish,
                         bool *accepted);
bool session_note(Session *s, const char *text);
bool session_compact_note(Session *s, const char *summary);
bool session_answer(Session *s, int question, const char *answer);
GPtrArray *session_events(Session *s, int limit);
GPtrArray *session_chat(Session *s, int turn_limit);
GPtrArray *session_chat_ex(Session *s, int turn_limit, bool include_thoughts);
GPtrArray *session_turn_events(Session *s);
GPtrArray *session_activity(Session *s, int turn);
char *activity_summary(GPtrArray *events, guint first, guint end, bool group_tools);
char *session_latest(Session *s, const char *kind);
char *session_title(Session *s);
typedef struct {
    int id, turns;
    char *title;
} SessionInfo;
GPtrArray *session_list(Session *s);
