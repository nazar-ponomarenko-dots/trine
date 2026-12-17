#ifndef COLO_CORE_TRINE_TRANSCRIPT_H
#define COLO_CORE_TRINE_TRANSCRIPT_H
#include <stddef.h>

/* JSONL session transcript (ported from trine's core/transcript.rs). */
typedef struct {
    long long ts;
    char *role;
    char *content;
    int has_usage;
    unsigned long long usage[5]; /* input, cached, cache_write, output, thinking */
} TrineTranscriptEntry;

typedef struct {
    char *role;
    char *content;
} TrineReplayMessage;

/* Create the session directory/file and return its malloc'd path. */
int trine_transcript_prepare(const char *session_id, const char *dir, char **path_out);

/* Append one entry. usage may be NULL or 5 values. */
int trine_transcript_log(const char *path, const char *role, const char *content,
                         const unsigned long long *usage);

int trine_transcript_read_entries(const char *path, TrineTranscriptEntry **out,
                                  size_t *count);
void trine_transcript_entries_free(TrineTranscriptEntry *entries, size_t count);

/* Remove the last user turn and everything after it. Returns the removed line
 * count (0 when the file is missing or has no user entry). */
int trine_transcript_truncate_before_last_user(const char *path, size_t *removed_out);

/* Replay the recent user/assistant tail within max_chars (UTF-8 characters). */
int trine_transcript_replay_history(const char *path, size_t max_chars,
                                    TrineReplayMessage **out, size_t *count);
void trine_replay_messages_free(TrineReplayMessage *messages, size_t count);

#endif
