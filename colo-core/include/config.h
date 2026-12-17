#pragma once
#include <glib.h>
#include <stdbool.h>

typedef enum {
    MODEL_SLOT_MAIN = 0,
    MODEL_SLOT_EXPLORE,
    MODEL_SLOT_WORK,
    MODEL_SLOT_REVIEW,
    MODEL_SLOT_TITLE,
    MODEL_SLOT_COUNT
} ModelSlot;

typedef struct {
    char *id;
    char *name;
    char *kind; // "openai" (default), "anthropic", "google", or "gladius"
    char *base_url;
    char *api_key;
    char *model;
    char *model_explore;
    char *model_work;
    char *model_review;
    char *model_title;
    char *gladius_bin;
    char *gladius_account;
    bool gladius_auto_start;
    char *user_agent;         // optional per-provider HTTP User-Agent override
    GPtrArray *recent_models; // char*
} ProviderConfig;

typedef struct ColoConfig {
    char *provider_kind; // "openai", "anthropic", "google", or "gladius" (synced with active provider)
    char *base_url;
    char *api_key;
    char *model;
    char *model_explore;
    char *model_work;
    char *model_review;
    char *model_title;
    char *gladius_bin;
    char *gladius_account;
    bool gladius_auto_start;
    char *user_agent;         // optional global HTTP User-Agent (overridden by provider user_agent)
    char *effort; // "off", "low", "medium", "high"
    int max_tokens;
    int context_window;       // 0 = auto-detect per model; >0 = manual override when context_window_manual
    bool context_window_manual;
    bool show_thoughts;
    bool thoughts_protocol;
    bool use_primer;
    bool auto_title;
    char *disabled_packs;     // CSV of pack names disabled by default (e.g. "web,vision")
    char *agent_mode;         // "agent-coding" (default), "custom", or persona addon name
    char *agent_name;         // optional custom agent name override
    char *agent_role;         // optional custom role override
    char *system_prompt;      // optional custom system prompt override
    bool replace_system_prompt;
    char *disabled_commands;  // CSV of explicitly disabled commands
    char *enabled_commands;   // CSV of explicitly enabled commands
    GPtrArray *recent_models; // char* (synced with active provider)
    GPtrArray *providers;     // ProviderConfig*
    char *active_provider;    // ProviderConfig.id
} ColoConfig;

ColoConfig *config_load(void);
bool config_save(const ColoConfig *cfg, GError **err);
void config_free(ColoConfig *cfg);

ProviderConfig *config_active_provider(ColoConfig *cfg);
ProviderConfig *config_find_provider(ColoConfig *cfg, const char *id);
ProviderConfig *config_upsert_provider(ColoConfig *cfg, const char *id, const char *name,
                                       const char *base_url, const char *api_key,
                                       const char *model);
ProviderConfig *config_upsert_gladius(ColoConfig *cfg, const char *id, const char *name,
                                      const char *base_url, const char *api_key, const char *model,
                                      const char *gladius_bin, const char *gladius_account,
                                      bool auto_start);
bool config_select_provider(ColoConfig *cfg, const char *id);
bool config_delete_provider(ColoConfig *cfg, const char *id);

void config_set_base_url(ColoConfig *cfg, const char *url);
void config_set_api_key(ColoConfig *cfg, const char *key);
void config_set_provider_kind(ColoConfig *cfg, const char *kind);
const char *config_detect_provider_kind(const char *base_url);
void config_set_model(ColoConfig *cfg, const char *model);
const char *config_slot_name(ModelSlot slot);
bool config_parse_model_slot(const char *name, ModelSlot *out);
const char *config_get_slot_model(const ColoConfig *cfg, ModelSlot slot);
bool config_is_oneshot_prepared(const char *model);
bool config_set_slot_model(ColoConfig *cfg, ModelSlot slot, const char *model, char **err_out);
bool config_consume_oneshot_prepared(ColoConfig *cfg, const char *claimed_session_id);
void config_set_gladius_bin(ColoConfig *cfg, const char *bin);
void config_set_gladius_account(ColoConfig *cfg, const char *account);
void config_set_user_agent(ColoConfig *cfg, const char *ua);
void config_set_provider_user_agent(ColoConfig *cfg, const char *provider_id, const char *ua);
const char *config_effective_user_agent(const ColoConfig *cfg);
void config_set_context_window(ColoConfig *cfg, int context_window);
bool config_set_effort(ColoConfig *cfg, const char *effort);
void config_set_disabled_packs(ColoConfig *cfg, const char *csv);
bool config_is_pack_disabled(const ColoConfig *cfg, const char *pack_name);
void config_set_pack_disabled(ColoConfig *cfg, const char *pack_name, bool disabled);
void config_set_agent_mode(ColoConfig *cfg, const char *mode);
void config_set_agent_identity(ColoConfig *cfg, const char *name, const char *role);
void config_set_system_prompt(ColoConfig *cfg, const char *prompt, bool replace);
void config_set_disabled_commands(ColoConfig *cfg, const char *csv);
void config_set_enabled_commands(ColoConfig *cfg, const char *csv);
bool config_is_anthropic(const ColoConfig *cfg);
bool config_is_google(const ColoConfig *cfg);
bool config_is_gladius(const ColoConfig *cfg);
bool config_is_connected(const ColoConfig *cfg);

char *config_chat_url(const ColoConfig *cfg);
char *config_models_url(const ColoConfig *cfg);
char *config_path(void);
