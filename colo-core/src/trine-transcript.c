/* trine-critical transcript: JSONL session log plus replay.
 *
 * Ported from trine's core/transcript.rs. One JSON object per line
 * {ts, role, content, usage?}; invalid lines are skipped on read; replay keeps
 * the recent user/assistant tail inside a character budget and starts with a
 * user message. Parsing/building uses json-glib, already required by the
 * Colosseum reference. */
#include "trine_transcript.h"

#include <errno.h>
#include <glib/gstdio.h>
#include <json-glib/json-glib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int append_text(const char *path, const char *text, size_t len) {
    FILE *file = fopen(path, "a");
    if (!file) {
        return -errno;
    }
    size_t written = fwrite(text, 1, len, file);
    int flushed = fflush(file);
    int closed = fclose(file);
    if (written != len || flushed != 0 || closed != 0) {
        return -EIO;
    }
    return 0;
}

static char *read_all(const char *path, size_t *len_out) {
    FILE *file = fopen(path, "rb");
    if (!file) {
        return NULL;
    }
    size_t capacity = 8192;
    size_t len = 0;
    char *buffer = malloc(capacity);
    if (!buffer) {
        fclose(file);
        return NULL;
    }
    for (;;) {
        if (len == capacity) {
            capacity *= 2;
            char *next = realloc(buffer, capacity);
            if (!next) {
                free(buffer);
                fclose(file);
                return NULL;
            }
            buffer = next;
        }
        size_t n = fread(buffer + len, 1, capacity - len, file);
        len += n;
        if (n == 0) {
            break;
        }
    }
    int error = ferror(file);
    fclose(file);
    if (error) {
        free(buffer);
        return NULL;
    }
    if (len_out) {
        *len_out = len;
    }
    return buffer;
}

static unsigned long long read_u64(JsonObject *object, const char *name) {
    if (!object || !json_object_has_member(object, name)) {
        return 0;
    }
    JsonNode *node = json_object_get_member(object, name);
    if (!node || !JSON_NODE_HOLDS_VALUE(node)) {
        return 0;
    }
    return (unsigned long long)json_node_get_int(node);
}

/* Parse one line into entry (owned strings). Returns 1 when valid. */
static int parse_entry(const char *line, size_t len, TrineTranscriptEntry *entry) {
    memset(entry, 0, sizeof(*entry));
    JsonParser *parser = json_parser_new();
    if (!json_parser_load_from_data(parser, line, (gssize)len, NULL)) {
        g_object_unref(parser);
        return 0;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        g_object_unref(parser);
        return 0;
    }
    JsonObject *object = json_node_get_object(root);
    entry->ts = json_object_has_member(object, "ts")
                    ? (long long)json_object_get_int_member(object, "ts")
                    : 0;
    if (json_object_has_member(object, "role")) {
        entry->role = strdup(json_object_get_string_member(object, "role"));
    }
    if (json_object_has_member(object, "content")) {
        entry->content = strdup(json_object_get_string_member(object, "content"));
    }
    if (!entry->role || !entry->content) {
        free(entry->role);
        free(entry->content);
        entry->role = NULL;
        entry->content = NULL;
        g_object_unref(parser);
        return 0;
    }
    if (json_object_has_member(object, "usage")) {
        JsonNode *node = json_object_get_member(object, "usage");
        if (node && JSON_NODE_HOLDS_OBJECT(node)) {
            JsonObject *usage = json_node_get_object(node);
            entry->has_usage = 1;
            entry->usage[0] = read_u64(usage, "input_tokens");
            entry->usage[1] = read_u64(usage, "cached_input_tokens");
            entry->usage[2] = read_u64(usage, "cache_write_tokens");
            entry->usage[3] = read_u64(usage, "output_tokens");
            entry->usage[4] = read_u64(usage, "thinking_tokens");
        }
    }
    g_object_unref(parser);
    return 1;
}

void trine_transcript_entries_free(TrineTranscriptEntry *entries, size_t count) {
    if (!entries) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        free(entries[i].role);
        free(entries[i].content);
    }
    free(entries);
}

int trine_transcript_read_entries(const char *path, TrineTranscriptEntry **out,
                                  size_t *count) {
    if (out) {
        *out = NULL;
    }
    if (count) {
        *count = 0;
    }
    if (!path || !out || !count) {
        return -EINVAL;
    }
    size_t len = 0;
    char *text = read_all(path, &len);
    if (!text) {
        return 0; /* missing file = no entries */
    }
    size_t capacity = 16;
    size_t used = 0;
    TrineTranscriptEntry *entries = calloc(capacity, sizeof(TrineTranscriptEntry));
    size_t offset = 0;
    while (offset < len) {
        size_t end = offset;
        while (end < len && text[end] != '\n') {
            end++;
        }
        size_t line_len = end - offset;
        if (line_len > 0) {
            TrineTranscriptEntry entry;
            if (parse_entry(text + offset, line_len, &entry)) {
                if (used == capacity) {
                    capacity *= 2;
                    TrineTranscriptEntry *next =
                        realloc(entries, capacity * sizeof(TrineTranscriptEntry));
                    if (!next) {
                        free(text);
                        trine_transcript_entries_free(entries, used);
                        return -ENOMEM;
                    }
                    entries = next;
                }
                entries[used++] = entry;
            }
        }
        offset = end + 1;
    }
    free(text);
    *out = entries;
    *count = used;
    return 0;
}

static int entry_to_line(const char *role, const char *content,
                         const unsigned long long *usage, char **line_out) {
    JsonBuilder *builder = json_builder_new();
    json_builder_begin_object(builder);
    json_builder_set_member_name(builder, "ts");
    json_builder_add_int_value(builder, (gint64)time(NULL));
    json_builder_set_member_name(builder, "role");
    json_builder_add_string_value(builder, role);
    json_builder_set_member_name(builder, "content");
    json_builder_add_string_value(builder, content);
    if (usage) {
        static const char *names[5] = {"input_tokens", "cached_input_tokens",
                                      "cache_write_tokens", "output_tokens",
                                      "thinking_tokens"};
        json_builder_set_member_name(builder, "usage");
        json_builder_begin_object(builder);
        for (int i = 0; i < 5; i++) {
            json_builder_set_member_name(builder, names[i]);
            json_builder_add_int_value(builder, (gint64)usage[i]);
        }
        json_builder_end_object(builder);
    }
    json_builder_end_object(builder);

    JsonGenerator *generator = json_generator_new();
    json_generator_set_root(generator, json_builder_get_root(builder));
    gsize len = 0;
    char *data = json_generator_to_data(generator, &len);
    g_object_unref(generator);
    g_object_unref(builder);
    if (!data) {
        return -ENOMEM;
    }
    char *line = malloc(len + 2);
    if (!line) {
        g_free(data);
        return -ENOMEM;
    }
    memcpy(line, data, len);
    line[len] = '\n';
    line[len + 1] = '\0';
    g_free(data);
    *line_out = line;
    return 0;
}

int trine_transcript_log(const char *path, const char *role, const char *content,
                         const unsigned long long *usage) {
    if (!path || !role || !content) {
        return -EINVAL;
    }
    char *line = NULL;
    int rc = entry_to_line(role, content, usage, &line);
    if (rc != 0) {
        return rc;
    }
    rc = append_text(path, line, strlen(line));
    free(line);
    return rc;
}

int trine_transcript_prepare(const char *session_id, const char *dir, char **path_out) {
    if (!session_id || !path_out) {
        return -EINVAL;
    }
    *path_out = NULL;
    if (dir && *dir && g_mkdir_with_parents(dir, 0755) < 0) {
        return -errno;
    }
    size_t len = (dir ? strlen(dir) : 0) + strlen(session_id) + 8;
    char *path = malloc(len);
    if (!path) {
        return -ENOMEM;
    }
    if (dir && *dir) {
        snprintf(path, len, "%s/%s.jsonl", dir, session_id);
    } else {
        snprintf(path, len, "%s.jsonl", session_id);
    }
    FILE *file = fopen(path, "a");
    if (!file) {
        int error = errno;
        free(path);
        return -error;
    }
    fclose(file);
    *path_out = path;
    return 0;
}

int trine_transcript_truncate_before_last_user(const char *path, size_t *removed_out) {
    if (removed_out) {
        *removed_out = 0;
    }
    if (!path) {
        return -EINVAL;
    }
    size_t len = 0;
    char *text = read_all(path, &len);
    if (!text) {
        return 0; /* missing file is not an error */
    }
    /* Keep raw lines (including invalid JSON) so the prefix is byte-exact. */
    size_t line_count = 0;
    for (size_t i = 0; i < len; i++) {
        line_count += text[i] == '\n';
    }
    if (len && text[len - 1] != '\n') {
        line_count++;
    }
    size_t *starts = calloc(line_count ? line_count : 1, sizeof(size_t));
    size_t *lengths = calloc(line_count ? line_count : 1, sizeof(size_t));
    if (!starts || !lengths) {
        free(text);
        free(starts);
        free(lengths);
        return -ENOMEM;
    }
    size_t count = 0;
    size_t offset = 0;
    while (offset < len) {
        size_t end = offset;
        while (end < len && text[end] != '\n') {
            end++;
        }
        starts[count] = offset;
        lengths[count] = end - offset;
        count++;
        offset = end + 1;
    }
    size_t keep = 0;
    int found = 0;
    for (size_t i = count; i > 0; i--) {
        TrineTranscriptEntry entry;
        if (parse_entry(text + starts[i - 1], lengths[i - 1], &entry)) {
            int is_user = strcmp(entry.role, "user") == 0;
            free(entry.role);
            free(entry.content);
            if (is_user) {
                keep = i - 1;
                found = 1;
                break;
            }
        }
    }
    if (!found) {
        free(text);
        free(starts);
        free(lengths);
        return 0;
    }
    size_t removed = count - keep;
    size_t out_len = 0;
    for (size_t i = 0; i < keep; i++) {
        out_len += lengths[i] + 1;
    }
    char *out = malloc(out_len + 1);
    if (!out) {
        free(text);
        free(starts);
        free(lengths);
        return -ENOMEM;
    }
    size_t write_at = 0;
    for (size_t i = 0; i < keep; i++) {
        memcpy(out + write_at, text + starts[i], lengths[i]);
        write_at += lengths[i];
        out[write_at++] = '\n';
    }
    out[write_at] = '\0';
    int rc = 0;
    FILE *file = fopen(path, "w");
    if (!file) {
        rc = -errno;
    } else {
        if (fwrite(out, 1, write_at, file) != write_at) {
            rc = -EIO;
        }
        if (fclose(file) != 0 && rc == 0) {
            rc = -EIO;
        }
    }
    free(out);
    free(text);
    free(starts);
    free(lengths);
    if (rc == 0 && removed_out) {
        *removed_out = removed;
    }
    return rc;
}

static size_t utf8_chars(const char *text) {
    size_t count = 0;
    for (const unsigned char *p = (const unsigned char *)text; *p; p++) {
        if ((*p & 0xc0) != 0x80) {
            count++;
        }
    }
    return count;
}

static int is_blank(const char *text) {
    for (const unsigned char *p = (const unsigned char *)text; *p; p++) {
        if (*p != ' ' && *p != '\t' && *p != '\n' && *p != '\r') {
            return 0;
        }
    }
    return 1;
}

void trine_replay_messages_free(TrineReplayMessage *messages, size_t count) {
    if (!messages) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        free(messages[i].role);
        free(messages[i].content);
    }
    free(messages);
}

int trine_transcript_replay_history(const char *path, size_t max_chars,
                                    TrineReplayMessage **out, size_t *count) {
    if (out) {
        *out = NULL;
    }
    if (count) {
        *count = 0;
    }
    if (!path || !out || !count) {
        return -EINVAL;
    }
    TrineTranscriptEntry *entries = NULL;
    size_t entry_count = 0;
    int rc = trine_transcript_read_entries(path, &entries, &entry_count);
    if (rc != 0) {
        return rc;
    }
    size_t *picked = calloc(entry_count ? entry_count : 1, sizeof(size_t));
    if (!picked) {
        trine_transcript_entries_free(entries, entry_count);
        return -ENOMEM;
    }
    size_t picked_count = 0;
    size_t budget = max_chars;
    for (size_t i = entry_count; i > 0; i--) {
        TrineTranscriptEntry *entry = &entries[i - 1];
        int is_turn = strcmp(entry->role, "user") == 0 || strcmp(entry->role, "assistant") == 0;
        if (!is_turn || is_blank(entry->content)) {
            continue;
        }
        size_t chars = utf8_chars(entry->content);
        if (chars > budget) {
            break;
        }
        budget -= chars;
        picked[picked_count++] = i - 1;
    }
    /* Reverse into chronological order. */
    for (size_t i = 0; i < picked_count / 2; i++) {
        size_t swap = picked[i];
        picked[i] = picked[picked_count - 1 - i];
        picked[picked_count - 1 - i] = swap;
    }
    /* Drop a leading assistant so replay starts with a user turn. */
    size_t first = 0;
    while (first < picked_count && strcmp(entries[picked[first]].role, "user") != 0) {
        first++;
    }
    size_t used = picked_count - first;
    TrineReplayMessage *messages = used ? calloc(used, sizeof(TrineReplayMessage)) : NULL;
    if (used && !messages) {
        free(picked);
        trine_transcript_entries_free(entries, entry_count);
        return -ENOMEM;
    }
    for (size_t i = 0; i < used; i++) {
        TrineTranscriptEntry *entry = &entries[picked[first + i]];
        messages[i].role = strdup(strcmp(entry->role, "user") == 0 ? "user" : "assistant");
        messages[i].content = strdup(entry->content);
        if (!messages[i].role || !messages[i].content) {
            trine_replay_messages_free(messages, used);
            free(picked);
            trine_transcript_entries_free(entries, entry_count);
            return -ENOMEM;
        }
    }
    free(picked);
    trine_transcript_entries_free(entries, entry_count);
    *out = messages;
    *count = used;
    return 0;
}
