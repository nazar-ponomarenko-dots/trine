#pragma once
#include "arena.h"
#include "config.h"
#include "llm.h"
#include "profile.h"
#include "tools.h"
#include <glib.h>
#include <stdbool.h>

typedef enum {
    AGENT_DONE = 0,
    AGENT_WAITING_ASK,
    AGENT_CANCELLED,
    AGENT_ERROR
} AgentOutcome;

typedef enum {
    SUB_STATE_WORKING = 0,
    SUB_STATE_IDLE,
    SUB_STATE_ABORTED,
    SUB_STATE_FREED
} SubAgentState;

typedef struct {
    char *name;
    char *role;
    char *model;
    char *owns_csv;
    char *live_status;
    char *brief;
    char *verdict;
    char *report_status;
    char *report_path;
    char *report_body;
    GPtrArray *changed_files; // char*
    GPtrArray *trace;         // char*
    SubAgentState state;
    int review_round;
    int turns;
    int total_tokens;
    gint64 started_us;
    gint64 finished_us;
    gint64 last_active_us;
} SubAgentSnapshot;

typedef struct {
    void (*on_status)(const char *status, void *userdata);
    void (*on_say_stream)(const char *say_text, void *userdata);
    void (*on_plan_stream)(const char *plan_text, void *userdata);
    void (*on_todo_stream)(const char *todo_text, void *userdata);
    void (*on_reasoning_stream)(const char *reasoning_text, void *userdata);
    void (*on_tool_start)(const char *name, const char *argument, const char *body, void *userdata);
    void (*on_tool_result)(const char *name, const char *argument, const char *kind,
                           const char *output, void *userdata);
    void (*on_step_done)(void *userdata);
    void *userdata;
} AgentCallbacks;

typedef struct {
    int epoch;
    int compactions;
    int steps;
    int last_prompt_tokens;
    int last_cached_tokens;
    int last_completion_tokens;
    int last_reasoning_tokens;
    gint64 total_prompt_tokens;
    gint64 total_completion_tokens;
    gint64 total_cached_tokens;
    gint64 total_reasoning_tokens;
} AgentStats;

typedef struct {
    Session *session;
    ColoConfig *config;
    ProtocolProfile *profile;
    ToolContext *tools;
    GMutex hash_lock;          // guards shared read_hashes across main agent + subagents
    GMutex swarm_lock;         // guards subagents, timers, async_events
    GMutex undo_lock;          // guards per-turn copy-on-write undo backups
    GHashTable *undo_seen;     // abs_path -> already backed up in current_user_turn
    int current_user_turn;
    int undo_seq;
    GMutex queue_lock;         // guards queued_users steering queue
    GPtrArray *queued_users;   // char* queued user messages delivered at next harness reply
    GCond async_cond;          // signaled when subagent reports, timer wakes, or user queues
    GHashTable *subagents;     // name -> SubAgent*
    GPtrArray *subagent_archive; // SubAgentSnapshot* (completed/freed/replaced subagents)
    volatile gint swarm_seq;   // bumped on subagent state/step/archive updates
    GPtrArray *timers;         // AgentTimer*
    GPtrArray *async_events;   // char* formatted §from / §wake / §bgexit messages
    int review_rounds;         // role=review launches in current user turn (max 3)
    int review_plateau_streak; // consecutive review rounds with better=0 (after round 1)
    GPtrArray *history;        // LlmMessage* (append-only inside an epoch)
    GPtrArray *user_requests;  // char* (for §handover section A)
    GPtrArray *recent_actions; // char* (for §handover section E)
    GPtrArray *recent_thoughts;// char* (for §handover section G)
    char *last_handover;       // previous LLM &handover text (for merging on repeat compact)
    char *cache_key;
    bool epoch_started;
    AgentStats stats;
    volatile gint cancel;
    char *last_error;
    // Active Gladius / Arena.ai stateful session metadata (NULL for OpenAI providers).
    char *gladius_session_id;
    char *gladius_account_id;
    char *gladius_mode;
    char *gladius_model_label;
    char *gladius_channel;
    char *gladius_routed_org;
    bool gladius_prepared;
    double gladius_zebench_score; // <0 when not applicable
    double gladius_quota_pct;     // <0 when unknown
    int gladius_last_turn_steps;  // Arena turns used in the latest user prompt
    bool gladius_undone_once;     // Arena allows at most 1 undo on the latest turn
    bool gladius_config_dirty;    // true when a one-shot prepared:* rolled over to frontier
    bool gladius_active;          // tracks whether profile defaults were synced for Gladius
    char *gladius_pending_notice; // optional §undo notice prepended on next prompt
} Agent;

Agent *agent_new(Session *session, ColoConfig *config, ProtocolProfile *profile);
void agent_free(Agent *a);

// Reset conversation context (e.g. after /new or /sessions switch).
void agent_reset(Agent *a);

// Re-sync tool root, packs, and conversation state after session_switch_root().
void agent_sync_workspace(Agent *a);

// Clear active Gladius/Arena session binding (e.g. when switching models or provider).
void agent_clear_gladius_session(Agent *a);

// Coordinate /undo with Arena.ai's 1-message undo limit.
// Returns true if local SQLite/workspace undo may proceed; writes an explanation to *msg_out.
bool agent_undo_gladius_prepare(Agent *a, bool force, char **msg_out);

// Rebuild conversation context cleanly from SQLite after /undo.
void agent_rebuild_from_session(Agent *a);

// Request cooperative cancellation from another thread (e.g. Esc in TUI).
void agent_cancel(Agent *a);

// Thread-safe mid-turn user steering queue (delivered at next harness reply, waking &wait).
void agent_queue_push(Agent *a, const char *text);
bool agent_queue_try_push_single(Agent *a, const char *text);
guint agent_queue_len(Agent *a);
char *agent_queue_peek_first(Agent *a);
char *agent_queue_pop_first(Agent *a);
char *agent_queue_pop_last(Agent *a);
void agent_queue_clear(Agent *a);

// Sync profile flags (e.g. after toggling protocol &thoughts or switching model).
void agent_sync_profile(Agent *a);

// Refresh the active system prompt after packs or commands change.
void agent_refresh_system_prompt(Agent *a);

// Register a host callback for custom pack commands with handler=external.
void agent_set_external_tool_hook(Agent *a, ToolExternalFn fn, void *userdata);

// Submit a new user message and run the full agent loop (no turn limit) until completion,
// &ask pause, cancellation, or error.
AgentOutcome agent_run_user(Agent *a, const char *user_text, const AgentCallbacks *cb);

// Trigger an autonomous agent turn from an external/timer/watcher event (persisted in session).
AgentOutcome agent_run_event(Agent *a, const char *source, const char *message,
                             const AgentCallbacks *cb);

// Inspect armed &timer deadlines across turns (returns earliest monotonic us or 0 if none).
gint64 agent_next_timer_us(Agent *a);
// Pop any fired &timer wakeups as newly allocated strings ("<label>"), or empty array.
GPtrArray *agent_pop_fired_timers(Agent *a);

// Feed an answer to a pending &ask question and resume the agent loop.
AgentOutcome agent_resume_ask(Agent *a, const char *question_title, const char *answer,
                              const AgentCallbacks *cb);

// Run context compaction (Phase 1 warm-cache §compact -> &handover, §8.10 separate compact,
// fallback mechanical -> Phase 2 new epoch). Writes summary into *summary_out if non-NULL.
bool agent_compact(Agent *a, const char *reason, const AgentCallbacks *cb, char **summary_out);

// Subagent telemetry & control for TUI/runtime/WebUI.
void subagent_snapshot_free(gpointer data);
GPtrArray *agent_snapshot_subagents(Agent *a);
GPtrArray *agent_snapshot_subagents_full(Agent *a, Session *session);
guint agent_working_subagent_count(Agent *a);
bool agent_stop_subagent(Agent *a, const char *name, char **msg_out);

// Exposed compaction handover extraction & 7-section validator (used by agent_compact & tests).
char *agent_extract_handover(const char *raw, Finish finish, const ProtocolProfile *prof);
bool agent_validate_handover(const char *text, int min_words, char **missing_out, int *words_out);

// Ask the configured model for a concise 2-6 word session title (returns NULL on failure/cancel).
char *agent_generate_title(const ColoConfig *cfg, const char *user_prompt,
                           volatile gint *cancel_flag);

// Execute a swarm/async command (&sub, &submsg, &subfree, &timer, &wait) directly (for tests/runtime).
char *agent_exec_runtime_command(Agent *a, const Block *blk, const AgentCallbacks *cb,
                                 const char **kind);

// Build a clean default runtime profile for colo (all implemented spec tools enabled).
ProtocolProfile *agent_default_profile(const ColoConfig *cfg);
// Apply persisted agent mode/persona/prompt/command overrides from ColoConfig onto a loaded profile.
void agent_apply_config_mode(ProtocolProfile *p, const ColoConfig *cfg);

// Decide whether a prior failed command in the same batch should abort a subsequent command.
bool agent_batch_should_abort(const char *failed_cmd, const char *failed_arg, const char *err_body,
                              const char *next_cmd, const char *next_arg, bool cancelled);
