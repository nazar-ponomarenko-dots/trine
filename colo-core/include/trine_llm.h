#ifndef COLO_CORE_TRINE_LLM_H
#define COLO_CORE_TRINE_LLM_H
#include <stddef.h>

/* Native tool-call streaming for trine (OpenAI-compatible first).
 *
 * Colosseum's llm.c returns text only: its actions are the & protocol.
 * trine needs structured tool-call deltas, reasoning, usage and the
 * idle/no-progress watchdogs, so this extension owns that stream while
 * reusing llm.c's error classification.
 *
 * Everything is blocking (libcurl). Callers on an async runtime must run it
 * on a blocking thread. */

typedef struct {
    const char *base_url;
    const char *api_key;
    const char *model;
    const char *system_prompt;
    /* OpenAI chat-format message array (without the system message). */
    const char *messages_json;
    /* OpenAI tools array, or NULL. */
    const char *tools_json;
    const char *prompt_cache_key;
    int max_tokens;      /* 0 = omit */
    int has_temperature;
    double temperature;
    int stream_options;  /* send {"include_usage": true} */
    unsigned idle_timeout_ms;
    unsigned progress_timeout_ms;
} TrineLlmRequest;

typedef struct {
    void (*on_text)(const char *delta, size_t len, void *userdata);
    void (*on_reasoning)(const char *delta, size_t len, void *userdata);
    /* One tool-call delta. `id`/`name` may be NULL after the first chunk. */
    void (*on_tool_call)(unsigned index, const char *id, const char *name,
                         const char *arguments, size_t len, const char *thought_signature,
                         void *userdata);
    void (*on_usage)(unsigned long long input, unsigned long long cached,
                     unsigned long long cache_write, unsigned long long output,
                     unsigned long long reasoning, void *userdata);
    /* Signed-thinking signature (Anthropic signature_delta). */
    void (*on_signature)(const char *signature, void *userdata);
    void (*on_finish)(const char *reason, void *userdata);
    /* `kind` is LlmErrorKind from llm.h; `watchdog` is 0 none, 1 idle,
     * 2 no progress; `stage` is 0 for stream errors and 1 for HTTP status
     * errors (which callers surface before consuming the stream). */
    void (*on_error)(int kind, int retryable, int watchdog, int stage,
                     int retry_after_ms, const char *message, void *userdata);
    int (*should_cancel)(void *userdata);
    void *userdata;
} TrineLlmCallbacks;

typedef struct {
    const char *base_url;
    const char *api_key;
    /* Complete Anthropic Messages API body (model, system, messages, tools…). */
    const char *body_json;
    const char *beta; /* optional anthropic-beta header value */
    unsigned idle_timeout_ms;
    unsigned progress_timeout_ms;
} TrineAnthropicRequest;

/* Anthropic Messages API streaming with the same callbacks. */
int trine_llm_anthropic_stream(const TrineAnthropicRequest *request,
                               const TrineLlmCallbacks *callbacks);

/* Returns 0 when the stream completed (even with a model error reported
 * through on_error), or a negative errno for setup failures. */
int trine_llm_openai_stream(const TrineLlmRequest *request,
                            const TrineLlmCallbacks *callbacks);

#endif
