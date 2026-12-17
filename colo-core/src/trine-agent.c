/* The classic Colosseum agent loop as an embeddable trine ABI.
 *
 * Nothing of the loop is reimplemented here: the C side builds the Session,
 * ColoConfig, ProtocolProfile and ToolContext that agent.c expects and
 * forwards its callbacks. Rust gets a small, stable surface. */
#include "trine_agent.h"

#include "agent.h"
#include "config.h"
#include "profile.h"

#include <glib.h>
#include <stdlib.h>
#include <string.h>

struct TrineAgent {
    Session session;
    ColoConfig *config;
    ProtocolProfile *profile;
    Agent *agent;
};

typedef struct {
    const TrineAgentCallbacks *callbacks;
} AgentBridge;

static void bridge_say(const char *text, void *userdata) {
    const AgentBridge *bridge = userdata;
    if (bridge->callbacks->on_text) {
        bridge->callbacks->on_text(text ? text : "", bridge->callbacks->userdata);
    }
}

static void bridge_reasoning(const char *text, void *userdata) {
    const AgentBridge *bridge = userdata;
    if (bridge->callbacks->on_reasoning) {
        bridge->callbacks->on_reasoning(text ? text : "", bridge->callbacks->userdata);
    }
}

static void bridge_status(const char *status, void *userdata) {
    const AgentBridge *bridge = userdata;
    if (bridge->callbacks->on_status) {
        bridge->callbacks->on_status(status ? status : "", bridge->callbacks->userdata);
    }
}

static void bridge_tool_start(const char *name, const char *argument, const char *body,
                              void *userdata) {
    const AgentBridge *bridge = userdata;
    if (bridge->callbacks->on_tool_start) {
        bridge->callbacks->on_tool_start(name ? name : "", argument ? argument : "",
                                         body ? body : "", bridge->callbacks->userdata);
    }
}

static void bridge_tool_result(const char *name, const char *argument, const char *kind,
                               const char *output, void *userdata) {
    const AgentBridge *bridge = userdata;
    if (bridge->callbacks->on_tool_result) {
        bridge->callbacks->on_tool_result(name ? name : "", argument ? argument : "",
                                          kind ? kind : "", output ? output : "",
                                          bridge->callbacks->userdata);
    }
}

static void bridge_step_done(void *userdata) {
    const AgentBridge *bridge = userdata;
    if (bridge->callbacks->on_step_done) {
        bridge->callbacks->on_step_done(bridge->callbacks->userdata);
    }
}

TrineAgent *trine_agent_new(const char *workspace, const char *model, const char *base_url,
                            const char *api_key) {
    if (!workspace || !*workspace) {
        return NULL;
    }
    TrineAgent *ta = calloc(1, sizeof(TrineAgent));
    if (!ta) {
        return NULL;
    }
    if (!session_open(&ta->session, workspace, ":memory:")) {
        free(ta);
        return NULL;
    }
    ta->config = config_load();
    if (base_url && *base_url) {
        config_set_base_url(ta->config, base_url);
        config_set_provider_kind(ta->config, config_detect_provider_kind(base_url));
    }
    if (api_key && *api_key) {
        config_set_api_key(ta->config, api_key);
    }
    if (model && *model) {
        config_set_model(ta->config, model);
    }
    ta->profile = agent_default_profile(ta->config);
    agent_apply_config_mode(ta->profile, ta->config);
    ta->agent = agent_new(&ta->session, ta->config, ta->profile);
    return ta;
}

int trine_agent_run(TrineAgent *ta, const char *prompt, const TrineAgentCallbacks *callbacks) {
    if (!ta || !ta->agent || !prompt) {
        return TRINE_AGENT_ERROR;
    }
    static const TrineAgentCallbacks empty = {0};
    AgentBridge bridge = {callbacks ? callbacks : &empty};
    AgentCallbacks cbs = {
        .on_status = bridge_status,
        .on_say_stream = bridge_say,
        .on_plan_stream = NULL,
        .on_todo_stream = NULL,
        .on_reasoning_stream = bridge_reasoning,
        .on_tool_start = bridge_tool_start,
        .on_tool_result = bridge_tool_result,
        .on_step_done = bridge_step_done,
        .userdata = &bridge,
    };
    AgentOutcome outcome = agent_run_user(ta->agent, prompt, &cbs);
    return (int)outcome;
}

char *trine_agent_last_error(TrineAgent *ta) {
    if (!ta || !ta->agent || !ta->agent->last_error) {
        return NULL;
    }
    return strdup(ta->agent->last_error);
}

void trine_agent_cancel(TrineAgent *ta) {
    if (ta && ta->agent) {
        agent_cancel(ta->agent);
    }
}

void trine_agent_free(TrineAgent *ta) {
    if (!ta) {
        return;
    }
    if (ta->agent) {
        /* agent_free also frees the profile it was given. */
        agent_free(ta->agent);
    }
    if (ta->config) {
        config_free(ta->config);
    }
    session_close(&ta->session);
    free(ta);
}
