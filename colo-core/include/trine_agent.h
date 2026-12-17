#ifndef COLO_CORE_TRINE_AGENT_H
#define COLO_CORE_TRINE_AGENT_H
#include <stddef.h>

/* Embeddable Colosseum agent loop for trine.
 *
 * agent.c is the classic Colosseum harness loop (protocol parsing, tool
 * execution, epochs, compaction, subagents). This ABI owns the C-side
 * Session/ColoConfig/ProtocolProfile/ToolContext setup so a Rust caller only
 * passes a workspace, connection settings and callbacks. */
typedef struct TrineAgent TrineAgent;

typedef struct {
    /* Accumulated text so far (Colosseum streams whole buffers, not deltas). */
    void (*on_text)(const char *text, void *userdata);
    void (*on_reasoning)(const char *text, void *userdata);
    void (*on_status)(const char *status, void *userdata);
    void (*on_tool_start)(const char *name, const char *argument, const char *body,
                          void *userdata);
    void (*on_tool_result)(const char *name, const char *argument, const char *kind,
                           const char *output, void *userdata);
    void (*on_step_done)(void *userdata);
    void *userdata;
} TrineAgentCallbacks;

/* Outcome mirrors AgentOutcome: 0 done, 1 waiting ask, 2 cancelled, 3 error. */
enum { TRINE_AGENT_DONE = 0, TRINE_AGENT_WAITING_ASK = 1, TRINE_AGENT_CANCELLED = 2,
       TRINE_AGENT_ERROR = 3 };

/* Open an in-memory session for `workspace`. Returns NULL on failure. */
TrineAgent *trine_agent_new(const char *workspace, const char *model, const char *base_url,
                            const char *api_key);

/* Run one user turn through the classic Colosseum loop. */
int trine_agent_run(TrineAgent *agent, const char *prompt,
                    const TrineAgentCallbacks *callbacks);

/* Last error message (malloc'd, caller frees with trine_free), or NULL. */
char *trine_agent_last_error(TrineAgent *agent);

/* Cooperative cancellation from another thread. */
void trine_agent_cancel(TrineAgent *agent);

void trine_agent_free(TrineAgent *agent);

#endif
