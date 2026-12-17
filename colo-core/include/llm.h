#pragma once
#include "arena.h"
#include "config.h"
#include "tools.h"
#include <glib.h>
#include <stdbool.h>

typedef struct {
    char *role;      // "system", "user", "assistant"
    char *content;
    GPtrArray *images; // optional ToolImage* for native vision (&look)
} LlmMessage;

typedef struct {
    int prompt_tokens;
    int completion_tokens;
    int total_tokens;
    int cached_tokens;
    int reasoning_tokens;
} LlmUsage;

typedef enum {
    LLM_ERR_NONE = 0,
    LLM_ERR_CANCELLED,
    LLM_ERR_CONFIG,
    LLM_ERR_AUTH,
    LLM_ERR_QUOTA,
    LLM_ERR_CONTENT_POLICY,
    LLM_ERR_CONTEXT_OVERFLOW,
    LLM_ERR_PAYLOAD_TOO_LARGE,
    LLM_ERR_MEDIA_LIMIT,
    LLM_ERR_INVALID_REQUEST,
    LLM_ERR_RATE_LIMIT,
    LLM_ERR_SERVER,
    LLM_ERR_TRANSPORT,
    LLM_ERR_UNKNOWN
} LlmErrorKind;

typedef struct {
    char *content;
    char *reasoning;
    Finish finish;
    LlmUsage usage;
    long http_status;
    LlmErrorKind error_kind;
    bool retryable;
    int retry_after_ms;
    bool cancelled;
    char *error;
    char *raw_error;
    // Gladius native session metadata (populated when using Gladius backend).
    char *gladius_session_id;
    char *gladius_account_id;
    char *gladius_mode;
    char *gladius_model_label;
    char *gladius_channel;
    char *gladius_routed_org;
    char *gladius_fallback;
    char *gladius_error_code;
    bool gladius_prepared;
    double gladius_zebench_score; // <0 when not applicable
    double gladius_quota_pct;     // <0 when unknown
} LlmResponse;

typedef enum {
    LLM_MODEL_STANDARD = 0,
    LLM_MODEL_PREPARED,
    LLM_MODEL_FRONTIER,
    LLM_MODEL_BATTLE,
    LLM_MODEL_DIRECT
} LlmModelKind;

typedef struct {
    char *id;
    char *label;
    char *owned_by;
    LlmModelKind kind;
    char *provider_name;
    char *model_name;
    char *session_id;
    char *account_id;
    char *channel;
    char *capabilities;
    char *sibling_summary;
    double zebench_score; // <0 when not applicable
    bool benchmark_kept;
    bool used;
    bool is_free;
    int context_window;    // 0 if not reported by provider /models
    int max_output_tokens; // 0 if not reported
} LlmModelInfo;

typedef struct {
    void (*on_reasoning)(const char *delta, size_t len, void *userdata);
    void (*on_content)(const char *delta, size_t len, void *userdata);
    void (*on_status)(const char *status, void *userdata);
    void (*on_reset)(const char *reason, void *userdata);
    void (*on_retry)(int attempt, int max_attempts, int delay_ms, const char *reason,
                     void *userdata);
    bool (*should_cancel)(void *userdata);
    int max_retries; // 0 = default policy (6), <0 = disable retries, >0 = explicit cap
    void *userdata;
} LlmCallbacks;

LlmMessage *llm_message_new(const char *role, const char *content);
void llm_message_free(gpointer data);
void llm_response_free(LlmResponse *resp);
void llm_model_info_free(gpointer data);

// Extract human-readable error message from a JSON/HTML/text provider error body (caller frees).
char *llm_extract_error_message(const char *body);

// Classify a provider HTTP/stream/transport error (modeled on OpenCode classifyProviderFailure).
LlmErrorKind llm_classify_error(long http_status, const char *message, const char *raw_body,
                                const char *amzn_errortype, bool *retryable_out);

// Parse Retry-After / Retry-After-Ms header value into milliseconds (-1 if invalid).
int llm_parse_retry_after_ms(const char *header_name, const char *header_val);

// Stream an OpenAI-compatible /chat/completions request.
LlmResponse *llm_chat_stream(const ColoConfig *cfg, GPtrArray *messages,
                             const char *prompt_cache_key, const LlmCallbacks *cb);

// Fetch model list from GET <base_url>/models.
bool llm_fetch_models(const ColoConfig *cfg, GPtrArray **models_out, char **err_out);

// Automatic context window detection & caching (provider /models + family heuristics + overflow learning).
int llm_infer_context_window(const char *model_id);
int llm_lookup_model_context(const char *base_url, const char *model_id);
void llm_remember_model_context(const char *base_url, const char *model_id, int context_window);
int llm_learn_context_from_error(const char *base_url, const char *model_id, const char *err_text);
int llm_effective_context_window(const ColoConfig *cfg, bool *is_auto_out);
void llm_probe_model_context_async(const ColoConfig *cfg);

// Configure portable TLS/CA verification (uses Windows native cert store + bundled CA fallback).
void llm_configure_curl_ssl(void *curl_handle);
