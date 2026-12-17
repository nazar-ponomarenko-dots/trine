#pragma once
/* Internal shared state for the trine LLM streaming extension. Not part of
 * the ABI: only trine-llm*.c includes it. */

#include <curl/curl.h>
#include <glib.h>
#include <json-glib/json-glib.h>

#include "trine_llm.h"

typedef struct StreamContext StreamContext;
struct StreamContext {
    const TrineLlmCallbacks *callbacks;
    GString *buffer;
    GString *data;
    long http_status;
    long retry_after_ms;
    gint64 last_data_ms;
    gint64 last_progress_ms;
    unsigned idle_ms;
    unsigned progress_ms;
    int aborted; /* 1 idle, 2 no progress, 3 cancelled */
    void (*dispatch)(StreamContext *ctx, const char *data);
    GPtrArray *tool_blocks; /* Anthropic: block index -> ToolBlockState* */
};

gint64 trine_llm_now_ms(void);
const char *trine_llm_object_string(JsonObject *object, const char *key);
void trine_llm_report_error(StreamContext *ctx, int kind, int retryable, int watchdog, int stage,
                            const char *message);
void trine_llm_report_stream_error(StreamContext *ctx, const char *data, const char *message);
CURLcode trine_llm_run_multi(CURL *curl, StreamContext *ctx, int *watchdog_trip_out);
int trine_llm_report_final(StreamContext *ctx, CURLcode code, int watchdog_trip, long status);
char *trine_llm_join_url_with(const char *base, const char *suffix);
size_t trine_llm_write_cb(char *ptr, size_t size, size_t nmemb, void *userdata);
size_t trine_llm_header_cb(char *buffer, size_t size, size_t nitems, void *userdata);
