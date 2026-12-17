#pragma once
#include <glib.h>
#include <stdbool.h>
#include <stddef.h>

typedef enum {
    CMD_GROUP_THOUGHTS = 0,
    CMD_GROUP_STATUS,
    CMD_GROUP_PLAN,
    CMD_GROUP_TODO,
    CMD_GROUP_SAY,
    CMD_GROUP_ACTION,
    CMD_GROUP_ASK,
    CMD_GROUP_REPORT,
    CMD_GROUP_END
} CmdGroup;

typedef enum {
    PACK_CORE = 1u << 0,
    PACK_FS = 1u << 1,
    PACK_EXEC = 1u << 2,
    PACK_WEB = 1u << 3,
    PACK_VISION = 1u << 4,
    PACK_SUBAGENTS = 1u << 5,
    PACK_SKILLS = 1u << 6,
    PACK_MCP = 1u << 7,
    PACK_ALL = 0xffu
} CmdPack;

typedef enum {
    CMD_HANDLER_NONE = 0,
    CMD_HANDLER_EXEC,
    CMD_HANDLER_WEBHOOK,
    CMD_HANDLER_EXTERNAL,
    CMD_HANDLER_LUA,
    CMD_HANDLER_EVENT
} CustomCommandHandler;

typedef enum { THOUGHTS_OFF = 0, THOUGHTS_OPTIONAL, THOUGHTS_REQUIRED } ThoughtsMode;
typedef enum { VISION_NATIVE = 0, VISION_PROXY, VISION_NONE } VisionMode;
typedef enum { PARSE_STRICT = 0, PARSE_LENIENT } ParseMode;

typedef struct {
    char *name;
    char *summary;
    char *body;
    char *pack_name;
} AddonSkill;

typedef struct {
    char *name;
    char *description;
    char *instructions; // Optional prompt instructions included when pack is enabled.
    char *source_path;  // Disk .ini/.lua file path for custom packs (NULL for builtins / in-memory).
    unsigned builtin_bit;
    bool builtin;
    bool enabled;
    // Optional Persona / Autonomous Addon metadata
    bool is_persona;
    char *agent_name;
    char *role_description;
    char *system_prompt;
    bool replace_system_prompt;
    bool has_scratch_override;
    bool scratch_enabled;
    char *preset_packs;        // Optional CSV of packs to keep on ("none" disables all builtins)
    char *force_enable_packs;  // Optional CSV of built-in or custom packs forced ON by persona
    char *force_disable_packs; // Optional CSV of built-in or custom packs forced OFF by persona
    char *preset_enable;       // Optional CSV of commands to force on
    char *preset_disable;      // Optional CSV of commands to force off
    int wake_interval_sec;
    char *wake_prompt;
    bool has_watcher;
    int watch_interval_sec;
} PackInfo;

typedef struct {
    char *name;
    char *signature;
    char *description;
    char *pack_name; // "core", "fs", ..., or custom pack name
    CmdGroup group;
    unsigned pack;
    bool enabled;
    bool takes_header;
    bool takes_body;
    bool custom;
    CustomCommandHandler handler_kind;
    char *handler_target; // shell command (exec) or URL (webhook)
    int timeout_sec;      // default 30
} CommandSpec;

typedef struct {
    char *active_mode;           // "agent-coding" (default), "chat", "custom", or persona pack name
    bool plain_chat;             // true = pure LLM chat (zero &-protocol, zero packs, custom prompt)
    char *agent_name;
    char *role_description;
    char *custom_system_prompt;  // Optional custom system prompt (appended or replacing defaults)
    bool replace_system_prompt;  // true = replace default coding harness opening/identity/style
    ThoughtsMode thoughts;
    bool enable_status;
    bool enable_say;
    bool require_final_say;
    bool enable_plan;
    bool enable_todo;
    bool enable_ask;
    bool enable_scratch;
    VisionMode vision;
    ParseMode parse_mode;
    bool end_required;
    bool warn_trailing;
    GPtrArray *commands;     // CommandSpec*
    GPtrArray *packs;        // PackInfo* (built-in + custom packs)
    GPtrArray *addon_skills; // AddonSkill* (bundled skills from installed addons)
} ProtocolProfile;

// Full customizable coding profile (thoughts=off, vision=native, scratch=on, lenient).
ProtocolProfile *profile_new_default(void);
// Strict local workbench profile matching the original v4 local grammar.
ProtocolProfile *profile_new_local(void);
// Minimal blank-slate profile (only &end enabled) for custom agents (support, trading, etc.).
ProtocolProfile *profile_new_minimal(const char *agent_name, const char *role_description);
// Deep copy of an existing profile (including custom packs and handlers).
ProtocolProfile *profile_clone(const ProtocolProfile *src);
void profile_free(ProtocolProfile *p);

void profile_set_identity(ProtocolProfile *p, const char *name, const char *role);
void profile_set_system_prompt(ProtocolProfile *p, const char *prompt, bool replace);
bool profile_set_mode(ProtocolProfile *p, const char *mode_name);
void profile_set_packs(ProtocolProfile *p, unsigned pack_mask);
bool profile_set_pack_enabled(ProtocolProfile *p, const char *pack_name, bool enabled);
PackInfo *profile_find_pack(const ProtocolProfile *p, const char *pack_name);
bool profile_set_command_enabled(ProtocolProfile *p, const char *name, bool enabled);
void profile_set_thoughts(ProtocolProfile *p, ThoughtsMode mode);
void profile_set_status(ProtocolProfile *p, bool enabled);
void profile_set_say(ProtocolProfile *p, bool enabled, bool require_final);
void profile_set_plan(ProtocolProfile *p, bool enabled);
void profile_set_todo(ProtocolProfile *p, bool enabled);
void profile_set_vision(ProtocolProfile *p, VisionMode mode);

void profile_add_custom_command(ProtocolProfile *p, const char *name, const char *signature,
                                const char *description, bool takes_header, bool takes_body);
void profile_add_pack_command(ProtocolProfile *p, const char *pack_name, const char *name,
                              const char *signature, const char *description, bool takes_header,
                              bool takes_body, CustomCommandHandler handler_kind,
                              const char *handler_target, int timeout_sec, bool enabled);

// Create or update a custom pack metadata entry (creates if missing).
PackInfo *profile_upsert_custom_pack(ProtocolProfile *p, const char *name, const char *description,
                                     const char *instructions, bool enabled,
                                     const char *source_path);
// Configure persona / autonomous metadata on an existing custom pack.
void profile_set_pack_persona(PackInfo *pk, bool is_persona, const char *agent_name,
                              const char *role_description, const char *system_prompt,
                              bool replace_system_prompt, bool has_scratch_override,
                              bool scratch_enabled, const char *preset_packs,
                              const char *preset_enable, const char *preset_disable,
                              int wake_interval_sec, const char *wake_prompt, bool has_watcher,
                              int watch_interval_sec);
// Set explicit packs forced ON / forced OFF when this persona is active (built-in or custom CSV).
void profile_set_pack_forced_packs(PackInfo *pk, const char *force_enable_packs,
                                   const char *force_disable_packs);
// Returns +1 if active mode/persona forces pack ON, -1 if forced OFF, 0 if user-toggleable.
int profile_pack_forced_state(const ProtocolProfile *p, const char *pack_name);
// True if path resides in a `personas/` directory or is named persona.lua / persona.ini.
bool profile_path_is_persona_dir(const char *path);
// Addon-bundled skills (automatically exposed in §env and loadable via &skill <name>).
// Supports the unified Claude SKILL.md format (YAML frontmatter with `name:` and `description:`).
void profile_add_addon_skill(ProtocolProfile *p, const char *pack_name, const char *name,
                             const char *summary, const char *body);
void profile_clear_pack_skills(ProtocolProfile *p, const char *pack_name);
const AddonSkill *profile_find_addon_skill(const ProtocolProfile *p, const char *name);
// Validate a skill slug (1..64 chars, starts with alphanumeric, [a-zA-Z0-9._-], no "..").
bool profile_valid_skill_name(const char *name);
// Parse unified Claude SKILL.md YAML frontmatter (`name:`, `description:`) or plain Markdown heading.
// Returns pointer into `raw` for the clean Markdown body (frontmatter stripped when present).
const char *profile_parse_skill_markdown(const char *raw, char **name_out, char **desc_out);
// Remove all commands belonging to a custom pack (used before replacing its commands).
void profile_clear_pack_commands(ProtocolProfile *p, const char *pack_name);
// Delete a custom pack from the profile (and optionally unlink its .ini file).
bool profile_delete_custom_pack(ProtocolProfile *p, const char *pack_name, bool delete_file,
                                char *err, size_t err_size);

const CommandSpec *profile_find_command(const ProtocolProfile *p, const char *name, size_t len);
bool profile_has_command(const ProtocolProfile *p, const char *name);
bool profile_has_pack_enabled(const ProtocolProfile *p, unsigned pack);
unsigned profile_parse_pack_list(const char *csv, bool *ok);
const char *profile_handler_name(CustomCommandHandler kind);
bool profile_valid_slug(const char *name);

// Standard pack, persona & skill directories:
//   $XDG_CONFIG_HOME/colosseum/packs      and <root>/.colosseum/packs
//   $XDG_CONFIG_HOME/colosseum/personas   and <root>/.colosseum/personas
//   $XDG_CONFIG_HOME/colosseum/skills     and <root>/.colosseum/skills
char *profile_packs_dir(void);
char *profile_workspace_packs_dir(const char *workspace_root);
char *profile_personas_dir(void);
char *profile_workspace_personas_dir(const char *workspace_root);
char *profile_skills_dir(void);
char *profile_workspace_skills_dir(const char *workspace_root);

// Load a single custom pack .ini file ([pack] + [command.<name>]).
bool profile_load_pack_file(ProtocolProfile *p, const char *path, char *err, size_t err_size);
// Save an existing custom pack from the profile to disk (path or default packs dir if NULL).
bool profile_save_pack_file(ProtocolProfile *p, const char *pack_name, const char *path,
                            char *err, size_t err_size);
// Scan a directory for *.ini, *.lua, and addon folders (<dir>/pack.lua|pack.ini|persona.lua|persona.ini) and load them.
int profile_load_packs_dir(ProtocolProfile *p, const char *dir);
// Load packs and personas from global config dirs and optional workspace .colosseum dirs.
void profile_load_default_packs(ProtocolProfile *p, const char *workspace_root);
// Install a pack addon from a local .lua/.ini file, directory, or http(s) URL into global or workspace packs dir.
bool profile_install_pack_addon(ProtocolProfile *p, const char *source_path_or_url,
                                const char *workspace_root_or_null, char **installed_name_out,
                                char *err, size_t err_size);
// Install a pack addon directly from uploaded filename + file text content (used by WebUI).
bool profile_install_pack_content(ProtocolProfile *p, const char *filename, const char *content,
                                  const char *workspace_root_or_null, char **installed_name_out,
                                  char *err, size_t err_size);
// Install a pack manifest and reject persona manifests (agent self-authoring path). Forces
// packs/ destination and never activates a persona.
bool profile_install_pack_only_content(ProtocolProfile *p, const char *filename, const char *content,
                                       const char *workspace_root_or_null,
                                       char **installed_name_out, char *err, size_t err_size);
// Install a persona directly from uploaded filename + file text content into personas/ dir.
bool profile_install_persona_content(ProtocolProfile *p, const char *filename, const char *content,
                                     const char *workspace_root_or_null, char **installed_name_out,
                                     char *err, size_t err_size);
// Install a persona from a local .lua/.ini file, directory, or http(s) URL into personas/ dir.
bool profile_install_persona_addon(ProtocolProfile *p, const char *source_path_or_url,
                                   const char *workspace_root_or_null, char **installed_name_out,
                                   char *err, size_t err_size);

// Load overrides from an INI/GKeyFile profile (e.g. colo.conf).
bool profile_load_file(ProtocolProfile *p, const char *path, char *err, size_t err_size);

// Composable prompt builder (caller frees returned string with g_free).
char *prompt_build(const ProtocolProfile *p);
