#pragma once
#include "config.h"
#include "llm.h"
#include <glib.h>
#include <stdbool.h>

typedef struct {
    bool running;
    bool managed;
    char *url;
    char *binary_path;
    int active_sessions;
    int active_turns;
    int pooled_accounts;
    int total_accounts;
    int ready_accounts;
    int unused_prepared;
    double top_zebench_score; // <0 if none
    char *top_prepared_label;
    char *error;
} GladiusStatus;

typedef struct {
    char *id;
    char *label;
    char *identity;
    char *status;
    char *auth_status;
    char *reset_local;
    char *error;
    bool enabled;
    bool pooled;
    bool has_google_password;
    bool quota_known;
    double quota_pct;
    int active_limits;
} GladiusAccountInfo;

typedef struct {
    char *id;
    char *label;
    char *identity;
    char *remote_delete;
    bool has_google_password;
    int local_sessions;
    int local_prepared_labels;
} GladiusRecyclePreview;

typedef struct {
    const char *arena_session_id; // NULL => POST /v1/sessions; non-NULL => POST /v1/sessions/{id}/turns
    const char *model;            // target model for new session (or NULL -> cfg->model)
    const char *account;          // optional account override (or NULL -> cfg->gladius_account)
    const char *single_channel;   // optional "a" / "b"
    bool auto_delete;             // delete remote Arena session after turn completes
    bool is_auxiliary;            // force direct model + auto_delete (never consume prepared/battle)
} GladiusTurnOpts;

void gladius_status_free(GladiusStatus *st);
void gladius_account_info_free(gpointer data);
void gladius_recycle_preview_free(GladiusRecyclePreview *p);

// Locate the `gladius` executable (config override, env, PATH, cargo/local bin, sibling repo).
char *gladius_find_binary(const ColoConfig *cfg);

// Returns true if Gladius is installed locally or already configured in `cfg`.
bool gladius_is_available(const ColoConfig *cfg);

// Ensure a Gladius API server is reachable (auto-starting managed `gladius serve` when configured).
bool gladius_ensure_ready(const ColoConfig *cfg, char **url_out, char **token_out, char **err_out);

// Stop any Colosseum-managed `gladius serve` child process cleanly.
void gladius_shutdown(void);

// Returns true if Colosseum currently owns a managed `gladius serve` child process.
bool gladius_is_managed_running(void);

// Pack an initial Colosseum message array (system + primer + history + latest user) into Turn 1 text.
char *gladius_pack_initial_prompt(GPtrArray *messages);

// Classify a Gladius native API error code into Colosseum's LlmErrorKind.
LlmErrorKind gladius_classify_error_code(const char *code, long http_status, bool server_retryable,
                                         bool *retryable_out);

// Execute a stateful streaming turn via Gladius native API.
LlmResponse *gladius_turn_stream(const ColoConfig *cfg, GPtrArray *messages,
                                 const GladiusTurnOpts *opts, const LlmCallbacks *cb);

// Fetch curated Gladius models (prepared with ZeBench score + modes + direct models).
bool gladius_fetch_models(const ColoConfig *cfg, bool refresh, bool cached_only,
                          GPtrArray **models_out, char **warning_out, char **err_out);

// Fetch aggregate server/account/prepared status.
GladiusStatus *gladius_get_status(const ColoConfig *cfg);

// Fetch account list & quota details.
bool gladius_fetch_accounts(const ColoConfig *cfg, bool refresh, bool live,
                            GPtrArray **accounts_out, char **err_out);

// Fetch prepared battle entries (as LlmModelInfo* with kind=LLM_MODEL_PREPARED).
bool gladius_fetch_prepared(const ColoConfig *cfg, bool include_all, GPtrArray **entries_out,
                            char **err_out);

// Launch a tracked `gladius prepare` job; returns job_id for SSE streaming.
bool gladius_start_prepare(const ColoConfig *cfg, int count, int parallel, bool no_undo,
                           const char *account, char **job_id_out, char **err_out);

// Preview impact of recycling an Arena account (dry-run; no remote mutations).
bool gladius_recycle_preview(const ColoConfig *cfg, const char *account_id,
                             GladiusRecyclePreview **out, char **err_out);

// Launch an exclusive `gladius account recycle` job (deletes remote chats & re-signs in).
bool gladius_start_recycle(const ColoConfig *cfg, const char *account_id, int timeout_secs,
                           char **job_id_out, bool *has_google_pw_out, char **err_out);

// Stream live stdout/stderr lines from `/v1/jobs/{id}/events` until exit or cancellation.
bool gladius_stream_job_events(const ColoConfig *cfg, const char *job_id,
                               void (*on_line)(const char *stream, const char *line, void *ud),
                               bool (*should_cancel)(void *ud), void *ud, int *exit_code_out,
                               char **err_out);

// Cancel a running Gladius job.
bool gladius_cancel_job(const ColoConfig *cfg, const char *job_id, char **err_out);

// Remove a prepared session (optionally keeping remote chat).
bool gladius_remove_prepared(const ColoConfig *cfg, const char *session_id, bool keep_remote,
                             int *removed_out, char **err_out);

// Prune consumed prepared sessions locally.
bool gladius_prune_prepared(const ColoConfig *cfg, int *pruned_out, char **err_out);

// Undo the single latest turn on an Arena session. Sets *err_code_out (e.g. "undo_limit") on error.
bool gladius_session_undo(const ColoConfig *cfg, const char *arena_session_id, char **err_code_out,
                          char **err_out);

// Stop a currently generating Arena session turn.
bool gladius_session_stop(const ColoConfig *cfg, const char *arena_session_id, char **err_out);

// Forget (and optionally remotely delete) an Arena session.
bool gladius_session_delete(const ColoConfig *cfg, const char *arena_session_id, bool delete_remote,
                            char **err_out);
