#include "profile.h"
#include "llm.h"
#include "lua_pack.h"
#include <curl/curl.h>
#include <errno.h>
#include <glib/gstdio.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    const char *name;
    const char *description;
    unsigned bit;
} BuiltinPackDef;

static const BuiltinPackDef builtin_packs[] = {
    {"core", "Core protocol blocks (&thoughts, &status, &plan, &todo, &say, &ask, &end)",
     PACK_CORE},
    {"fs", "Workspace filesystem tools (&read, &find, &grep, &write, &edit, &patch, &mv, &rm)",
     PACK_FS},
    {"exec", "Shell & async job tools (&bash, &bg, &bglog, &bgkill, &timer, &wait)", PACK_EXEC},
    {"web", "Internet search & page fetching (&web, &fetch)", PACK_WEB},
    {"vision", "Direct visual image inspection (&look)", PACK_VISION},
    {"subagents", "Multi-agent delegation & critique (&sub, &submsg, &subfree, &report)",
     PACK_SUBAGENTS},
    {"skills",
     "Reusable skills, self-authoring commands, log digestion & compaction handover (&skill, "
     "&skill_save, &pack_save, &persona_save, &digest, &handover)",
     PACK_SKILLS},
    {"mcp", "Model Context Protocol servers (&mcp list, tools, call, resources, prompts)",
     PACK_MCP},
};

typedef struct {
    const char *name;
    const char *signature;
    const char *description;
    CmdGroup group;
    unsigned pack;
    const char *pack_name;
    bool takes_header;
    bool takes_body;
} BuiltinCmd;

static const BuiltinCmd builtins[] = {
    {"thoughts", "&thoughts", "Brief private reasoning (English, max 100 words).",
     CMD_GROUP_THOUGHTS, PACK_CORE, "core", false, true},
    {"status", "&status <at most 8 words>",
     "Live progress indicator shown to the user. Skip in final report.", CMD_GROUP_STATUS,
     PACK_CORE, "core", true, false},
    {"plan", "&plan",
     "Detailed technical execution plan for the agent (English). Send at kickoff of non-trivial "
     "tasks and update when scope changes.",
     CMD_GROUP_PLAN, PACK_CORE, "core", false, true},
    {"todo", "&todo",
     "Body: full replacement task list, one item per line starting with [ ] (pending), [~] "
     "(in progress, max one), or [x] (done) — no - or * bullets.",
     CMD_GROUP_TODO, PACK_CORE, "core", false, true},
    {"say", "&say",
     "Mid-task message to the user while continuing work (full GFM Markdown). Does NOT end your "
     "turn — pair with action commands. Never use &say to finish; use &final for the final reply.",
     CMD_GROUP_SAY, PACK_CORE, "core", false, true},
    {"final", "&final",
     "Final answer / report to the user (full GFM Markdown) that ENDS your turn. Use only once "
     "the entire user request is complete (with no action commands), followed by &end.",
     CMD_GROUP_SAY, PACK_CORE, "core", false, true},
    {"read", "&read <path>[:<from>-<to>]", "Read a file with line numbers, or list a directory.",
     CMD_GROUP_ACTION, PACK_FS, "fs", true, false},
    {"find", "&find <glob> [in=<dir>] [n=100] [ignored]",
     "Find workspace paths by glob (matches basename, or relative path if glob contains /), "
     "sorted. Respects ignored dirs by default; pass ignored to include them.",
     CMD_GROUP_ACTION, PACK_FS, "fs", true, false},
    {"grep", "&grep <path> [n=100] [ctx=0] [mode=lines|files|count] [glob=<g>] [ci] [lit]",
     "Body (next line, required): regex pattern (or literal with lit). Search <path> (use . for "
     "root). ci=case-insensitive, ctx=context lines, mode=files lists paths (start here), "
     "mode=count prints path:count.",
     CMD_GROUP_ACTION, PACK_FS, "fs", true, true},
    {"write", "&write <path>",
     "Body: full file (auto-creates parent dirs). For new files, or existing files already "
     "read/written in this session.",
     CMD_GROUP_ACTION, PACK_FS, "fs", true, true},
    {"edit", "&edit <path> [all]",
     "Body: one or more &search / &replace pairs (exact verbatim match; each &search must be "
     "unique unless all is passed to replace every occurrence).",
     CMD_GROUP_ACTION, PACK_FS, "fs", true, true},
    {"patch", "&patch <path>", "Body: unified diff patch for an existing file.", CMD_GROUP_ACTION,
     PACK_FS, "fs", true, true},
    {"mv", "&mv <src> <dst>", "Move or rename a path.", CMD_GROUP_ACTION, PACK_FS, "fs", true,
     false},
    {"rm", "&rm <path>", "Move a file to trash (no recursive directory delete).", CMD_GROUP_ACTION,
     PACK_FS, "fs", true, false},
    {"bash", "&bash <timeout-sec> [cwd=<dir>] [n=<lines>]",
     "Body: shell script. No TTY/stdin; cd does not persist (use cwd=). n= caps returned lines "
     "(default 200, max 500; overflow spills to an OS temp log path). Timed-out non-sleep commands "
     "move to background as job<N>.",
     CMD_GROUP_ACTION, PACK_EXEC, "exec", true, true},
    {"bg", "&bg <name> [ready=\"<substring>\"] [wait=<sec>]",
     "Body: script. Start background process and return immediately (or wait up to wait=30s until "
     "ready= appears in log). Read output with &bglog, stop with &bgkill.",
     CMD_GROUP_ACTION, PACK_EXEC, "exec", true, true},
    {"bglog", "&bglog <name> [n=50] [new]",
     "Read last n lines (1-200) of a background job log. Pass new to show only output written "
     "since the previous &bglog call.",
     CMD_GROUP_ACTION, PACK_EXEC, "exec", true, false},
    {"bgkill", "&bgkill <name>", "Stop a background process.", CMD_GROUP_ACTION, PACK_EXEC, "exec",
     true, false},
    {"timer", "&timer <sec|ISO8601> [label=<text>|<label>] | off <label|all> | list",
     "Arm a timer (seconds, ISO8601 duration like PT30S, or ISO8601 timestamp with TZ like "
     "2026-12-16T18:00:00Z). Duplicate label updates existing timer. Fires §wake <label> collected "
     "via &wait. Use off <label|all> to cancel or list to inspect active timers.",
     CMD_GROUP_ACTION, PACK_EXEC, "exec", true, false},
    {"wait", "&wait [all | any | from=<name1>,<name2>] [t=<sec>]",
     "Block until the next async event (default: any), all working subagents (all), or specific "
     "subagent(s) (from=a,b), incoming user message, or timeout t (default 600s, max 600s). "
     "Returns immediately with 0 events if nothing matching is active.",
     CMD_GROUP_ACTION, PACK_EXEC, "exec", true, false},
    {"web", "&web [n=5] [site=<domain>] [recent=<days>] <query>",
     "Web search results (titles, snippets, and URLs; untrusted data).", CMD_GROUP_ACTION,
     PACK_WEB, "web", true, false},
    {"fetch", "&fetch <url> [raw]",
     "Fetch an HTTP(S) page (untrusted data). Optional body: extraction question answered by an "
     "auxiliary reader LLM so main context stays compact; pass raw or omit body for raw stripped "
     "text (up to 8KB).",
     CMD_GROUP_ACTION, PACK_WEB, "web", true, true},
    {"look", "&look <path|url> [<path|url> ...] [detail=low|high]",
     "Inspect up to 4 images directly (one-line command, no body).", CMD_GROUP_ACTION, PACK_VISION,
     "vision", true, false},
    {"digest", "&digest <path> [n=<lines>]",
     "Body: question about any long log or text file. Reads up to n lines (default 2000, max "
     "10000) via an auxiliary reader LLM with verified L<num> citations (falls back to head/tail 20 "
     "lines).",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, true},
    {"skill", "&skill <name>", "Load a matching skill listed in §env (once per epoch).",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, false},
    {"skill_save", "&skill_save <name> [scope=global|workspace]",
     "Body: full SKILL.md (YAML frontmatter name:/description: + Markdown). Save or update a "
     "skill for yourself; load it immediately with &skill <name>. Load colosseum-authoring first.",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, true},
    {"skill_delete", "&skill_delete <name> [scope=global|workspace]",
     "Delete an installed global or workspace skill.",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, false},
    {"pack_save",
     "&pack_save <name> [scope=global|workspace] [format=ini|lua] [enable=true|false]",
     "Body: complete non-persona pack manifest (.ini or .lua). Validates and installs the pack; "
     "when enabled it becomes live immediately. Load colosseum-authoring first.",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, true},
    {"pack_enable", "&pack_enable <name> [off]",
     "Enable (or disable with off) an installed custom pack in the live profile. Personas and "
     "built-in packs are user-controlled and rejected.",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, false},
    {"persona_save", "&persona_save <name> [scope=global|workspace] [format=ini|lua]",
     "Body: complete persona manifest (.ini or .lua with persona=true). Validates and saves ONLY; "
     "personas are never activated live by the agent. Load colosseum-authoring first.",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", true, true},
    {"handover", "&handover", "Compact handover summary when requested by §compact.",
     CMD_GROUP_ACTION, PACK_SKILLS, "skills", false, true},
    {"mcp",
     "&mcp list | tools <srv> [q] | call <srv> <tool> | resources <srv> | read <srv> <uri> | "
     "prompts <srv> | prompt <srv> <name>",
     "Query and invoke configured MCP servers. For call/prompt, put JSON arguments object in body.",
     CMD_GROUP_ACTION, PACK_MCP, "mcp", true, true},
    {"ask", "&ask <question> [multi]",
     "Body: 2-5 options as label | explanation (first = recommended). Pass multi to allow "
     "selecting multiple options. User may pick option(s) or reply with free text. Must be the "
     "last command before &end.",
     CMD_GROUP_ASK, PACK_CORE, "core", true, true},
    {"sub", "&sub <name> [role=explore|work|review] [model=<alias|id>] [owns=<globs>] [fork]",
     "Body: self-contained English brief. Spawns async subagent and returns immediately (collect "
     "§from report via &wait). fork inherits conversation context; model= accepts a model ID or "
     "role alias (main/explore/work/review); owns= restricts writable globs for role=work.",
     CMD_GROUP_ACTION, PACK_SUBAGENTS, "subagents", true, true},
    {"submsg", "&submsg <name>",
     "Body: follow-up message to an existing live subagent (wakes it asynchronously; collect reply "
     "via &wait).",
     CMD_GROUP_ACTION, PACK_SUBAGENTS, "subagents", true, true},
    {"subfree", "&subfree <name>[,<name>]",
     "Stop any active work and release subagent(s) to free resources.", CMD_GROUP_ACTION,
     PACK_SUBAGENTS, "subagents", true, false},
    {"report",
     "&report [status=done|partial|blocked|failed] [verdict=pass|revise] [better=N same=N worse=N]",
     "Last block of a subagent's final message before &end. Body: full findings. For role=review, "
     "set verdict= and optional comparison counts (better/same/worse vs previous round).",
     CMD_GROUP_REPORT, PACK_SUBAGENTS, "subagents", true, true},
    {"end", "&end", "Mandatory last line of every message. No body. Stop immediately after it.",
     CMD_GROUP_END, PACK_CORE, "core", false, false},
};

static void addon_skill_free(gpointer data) {
    AddonSkill *sk = data;
    if (!sk) {
        return;
    }
    g_free(sk->name);
    g_free(sk->summary);
    g_free(sk->body);
    g_free(sk->pack_name);
    g_free(sk);
}

static void pack_info_free(gpointer data) {
    PackInfo *pk = data;
    if (!pk) {
        return;
    }
    g_free(pk->name);
    g_free(pk->description);
    g_free(pk->instructions);
    g_free(pk->source_path);
    g_free(pk->agent_name);
    g_free(pk->role_description);
    g_free(pk->system_prompt);
    g_free(pk->preset_packs);
    g_free(pk->force_enable_packs);
    g_free(pk->force_disable_packs);
    g_free(pk->preset_enable);
    g_free(pk->preset_disable);
    g_free(pk->wake_prompt);
    g_free(pk);
}

static void cmd_free(gpointer data) {
    CommandSpec *c = data;
    if (!c) {
        return;
    }
    g_free(c->name);
    g_free(c->signature);
    g_free(c->description);
    g_free(c->pack_name);
    g_free(c->handler_target);
    g_free(c);
}

static CommandSpec *find_mut(ProtocolProfile *p, const char *name) {
    if (!p || !name) {
        return NULL;
    }
    for (guint i = 0; i < p->commands->len; i++) {
        CommandSpec *c = p->commands->pdata[i];
        if (g_str_equal(c->name, name)) {
            return c;
        }
    }
    return NULL;
}

bool profile_valid_slug(const char *name) {
    if (!name || !*name || strlen(name) > 48) {
        return false;
    }
    if (!g_ascii_isalnum(name[0])) {
        return false;
    }
    for (const char *p = name; *p; p++) {
        if (!g_ascii_isalnum(*p) && *p != '_' && *p != '-') {
            return false;
        }
    }
    return true;
}

const char *profile_handler_name(CustomCommandHandler kind) {
    switch (kind) {
    case CMD_HANDLER_EXEC:
        return "exec";
    case CMD_HANDLER_WEBHOOK:
        return "webhook";
    case CMD_HANDLER_EXTERNAL:
        return "external";
    case CMD_HANDLER_LUA:
        return "lua";
    case CMD_HANDLER_EVENT:
        return "event";
    default:
        return "builtin";
    }
}

PackInfo *profile_find_pack(const ProtocolProfile *p, const char *pack_name) {
    if (!p || !p->packs || !pack_name || !*pack_name) {
        return NULL;
    }
    for (guint i = 0; i < p->packs->len; i++) {
        PackInfo *pk = p->packs->pdata[i];
        if (g_ascii_strcasecmp(pk->name, pack_name) == 0) {
            return pk;
        }
    }
    return NULL;
}

static void refresh_builtin_pack_states(ProtocolProfile *p) {
    if (!p || !p->packs) {
        return;
    }
    for (guint i = 0; i < p->packs->len; i++) {
        PackInfo *pk = p->packs->pdata[i];
        if (!pk->builtin) {
            continue;
        }
        bool any = false;
        for (guint j = 0; j < p->commands->len; j++) {
            const CommandSpec *c = p->commands->pdata[j];
            if (!c->custom && (c->pack & pk->builtin_bit)) {
                // `&end` is always enabled; core counts as enabled if any other core block is on.
                if (pk->builtin_bit == PACK_CORE && g_str_equal(c->name, "end")) {
                    continue;
                }
                if (c->enabled) {
                    any = true;
                    break;
                }
            }
        }
        pk->enabled = any;
    }
}

static ProtocolProfile *alloc_base(const char *name, const char *role) {
    ProtocolProfile *p = g_new0(ProtocolProfile, 1);
    p->active_mode = g_strdup("agent-coding");
    p->agent_name = g_strdup(name && *name ? name : "Colosseum");
    p->role_description = g_strdup(role && *role ? role : "a coding agent harness");
    p->custom_system_prompt = g_strdup("");
    p->replace_system_prompt = false;
    p->commands = g_ptr_array_new_with_free_func(cmd_free);
    p->packs = g_ptr_array_new_with_free_func(pack_info_free);
    p->addon_skills = g_ptr_array_new_with_free_func(addon_skill_free);
    for (size_t i = 0; i < G_N_ELEMENTS(builtin_packs); i++) {
        PackInfo *pk = g_new0(PackInfo, 1);
        pk->name = g_strdup(builtin_packs[i].name);
        pk->description = g_strdup(builtin_packs[i].description);
        pk->builtin = true;
        pk->builtin_bit = builtin_packs[i].bit;
        pk->enabled = false;
        g_ptr_array_add(p->packs, pk);
    }
    for (size_t i = 0; i < G_N_ELEMENTS(builtins); i++) {
        CommandSpec *c = g_new0(CommandSpec, 1);
        c->name = g_strdup(builtins[i].name);
        c->signature = g_strdup(builtins[i].signature);
        c->description = g_strdup(builtins[i].description);
        c->pack_name = g_strdup(builtins[i].pack_name);
        c->group = builtins[i].group;
        c->pack = builtins[i].pack;
        c->takes_header = builtins[i].takes_header;
        c->takes_body = builtins[i].takes_body;
        c->enabled = false;
        c->handler_kind = CMD_HANDLER_NONE;
        c->timeout_sec = 30;
        g_ptr_array_add(p->commands, c);
    }
    return p;
}

static void sync_flags(ProtocolProfile *p) {
    CommandSpec *c;
    if ((c = find_mut(p, "thoughts"))) {
        c->enabled = p->thoughts != THOUGHTS_OFF;
    }
    if ((c = find_mut(p, "status"))) {
        c->enabled = p->enable_status;
    }
    if ((c = find_mut(p, "say"))) {
        c->enabled = p->enable_say;
    }
    if (!p->enable_say) {
        p->require_final_say = false;
    }
    if ((c = find_mut(p, "final"))) {
        c->enabled = p->enable_say && p->require_final_say;
    }
    if ((c = find_mut(p, "plan"))) {
        c->enabled = p->enable_plan;
    }
    if ((c = find_mut(p, "todo"))) {
        c->enabled = p->enable_todo;
    }
    if ((c = find_mut(p, "ask"))) {
        c->enabled = p->enable_ask;
    }
    if ((c = find_mut(p, "look"))) {
        if (p->vision == VISION_NONE) {
            c->enabled = false;
        } else if (p->vision == VISION_PROXY) {
            c->takes_body = true;
            g_free(c->description);
            c->description =
                g_strdup("Body: what to check or compare (up to 4 images, via vision proxy).");
        } else {
            c->takes_body = false;
            g_free(c->description);
            c->description =
                g_strdup("Inspect up to 4 images directly (one-line command, no body).");
        }
    }
    if ((c = find_mut(p, "end"))) {
        c->enabled = true;
    }
    refresh_builtin_pack_states(p);
}

ProtocolProfile *profile_new_default(void) {
    ProtocolProfile *p = alloc_base("Colosseum", "a coding agent harness");
    p->thoughts = THOUGHTS_OFF;
    p->enable_status = true;
    p->enable_say = true;
    p->require_final_say = true;
    p->enable_plan = true;
    p->enable_todo = true;
    p->enable_ask = true;
    p->enable_scratch = true;
    p->vision = VISION_NATIVE;
    p->parse_mode = PARSE_LENIENT;
    p->end_required = true;
    p->warn_trailing = true;
    profile_set_packs(p, PACK_ALL);
    // Keep patch off by default in prompt unless explicitly enabled (edit/write preferred).
    profile_set_command_enabled(p, "patch", false);
    return p;
}

ProtocolProfile *profile_new_local(void) {
    ProtocolProfile *p = alloc_base("Colosseum", "a local protocol workbench");
    p->thoughts = THOUGHTS_OPTIONAL;
    p->enable_status = true;
    p->enable_say = true;
    p->require_final_say = false;
    p->enable_plan = true;
    p->enable_todo = true;
    p->enable_ask = true;
    p->enable_scratch = true;
    p->vision = VISION_NONE;
    p->parse_mode = PARSE_STRICT;
    p->end_required = false;
    p->warn_trailing = false;
    const char *local_cmds[] = {"thoughts", "status", "plan", "todo", "say",
                                "final",    "read",   "ask",  "end"};
    for (size_t i = 0; i < G_N_ELEMENTS(local_cmds); i++) {
        CommandSpec *c = find_mut(p, local_cmds[i]);
        if (c) {
            c->enabled = true;
        }
    }
    refresh_builtin_pack_states(p);
    return p;
}

ProtocolProfile *profile_new_minimal(const char *agent_name, const char *role_description) {
    ProtocolProfile *p = alloc_base(agent_name, role_description ? role_description : "an AI agent");
    g_free(p->active_mode);
    p->active_mode = g_strdup("custom");
    p->thoughts = THOUGHTS_OFF;
    p->enable_status = false;
    p->enable_say = false;
    p->require_final_say = false;
    p->enable_plan = false;
    p->enable_todo = false;
    p->enable_ask = false;
    p->enable_scratch = false;
    p->vision = VISION_NONE;
    p->parse_mode = PARSE_LENIENT;
    p->end_required = true;
    p->warn_trailing = true;
    sync_flags(p);
    return p;
}

ProtocolProfile *profile_clone(const ProtocolProfile *src) {
    if (!src) {
        return profile_new_default();
    }
    ProtocolProfile *p = g_new0(ProtocolProfile, 1);
    p->active_mode = g_strdup(src->active_mode ? src->active_mode : "agent-coding");
    p->plain_chat = src->plain_chat;
    p->agent_name = g_strdup(src->agent_name ? src->agent_name : "Colosseum");
    p->role_description = g_strdup(src->role_description ? src->role_description : "a coding agent harness");
    p->custom_system_prompt = g_strdup(src->custom_system_prompt ? src->custom_system_prompt : "");
    p->replace_system_prompt = src->replace_system_prompt;
    p->thoughts = src->thoughts;
    p->enable_status = src->enable_status;
    p->enable_say = src->enable_say;
    p->require_final_say = src->require_final_say;
    p->enable_plan = src->enable_plan;
    p->enable_todo = src->enable_todo;
    p->enable_ask = src->enable_ask;
    p->enable_scratch = src->enable_scratch;
    p->vision = src->vision;
    p->parse_mode = src->parse_mode;
    p->end_required = src->end_required;
    p->warn_trailing = src->warn_trailing;
    p->packs = g_ptr_array_new_with_free_func(pack_info_free);
    for (guint i = 0; src->packs && i < src->packs->len; i++) {
        const PackInfo *sp = src->packs->pdata[i];
        PackInfo *dp = g_new0(PackInfo, 1);
        dp->name = g_strdup(sp->name);
        dp->description = g_strdup(sp->description);
        dp->instructions = g_strdup(sp->instructions);
        dp->source_path = g_strdup(sp->source_path);
        dp->builtin_bit = sp->builtin_bit;
        dp->builtin = sp->builtin;
        dp->enabled = sp->enabled;
        dp->is_persona = sp->is_persona;
        dp->agent_name = g_strdup(sp->agent_name);
        dp->role_description = g_strdup(sp->role_description);
        dp->system_prompt = g_strdup(sp->system_prompt);
        dp->replace_system_prompt = sp->replace_system_prompt;
        dp->has_scratch_override = sp->has_scratch_override;
        dp->scratch_enabled = sp->scratch_enabled;
        dp->preset_packs = g_strdup(sp->preset_packs);
        dp->force_enable_packs = g_strdup(sp->force_enable_packs);
        dp->force_disable_packs = g_strdup(sp->force_disable_packs);
        dp->preset_enable = g_strdup(sp->preset_enable);
        dp->preset_disable = g_strdup(sp->preset_disable);
        dp->wake_interval_sec = sp->wake_interval_sec;
        dp->wake_prompt = g_strdup(sp->wake_prompt);
        dp->has_watcher = sp->has_watcher;
        dp->watch_interval_sec = sp->watch_interval_sec;
        g_ptr_array_add(p->packs, dp);
    }
    p->addon_skills = g_ptr_array_new_with_free_func(addon_skill_free);
    for (guint i = 0; src->addon_skills && i < src->addon_skills->len; i++) {
        const AddonSkill *sk = src->addon_skills->pdata[i];
        AddonSkill *dk = g_new0(AddonSkill, 1);
        dk->name = g_strdup(sk->name);
        dk->summary = g_strdup(sk->summary);
        dk->body = g_strdup(sk->body);
        dk->pack_name = g_strdup(sk->pack_name);
        g_ptr_array_add(p->addon_skills, dk);
    }
    p->commands = g_ptr_array_new_with_free_func(cmd_free);
    for (guint i = 0; src->commands && i < src->commands->len; i++) {
        const CommandSpec *sc = src->commands->pdata[i];
        CommandSpec *dc = g_new0(CommandSpec, 1);
        dc->name = g_strdup(sc->name);
        dc->signature = g_strdup(sc->signature);
        dc->description = g_strdup(sc->description);
        dc->pack_name = g_strdup(sc->pack_name);
        dc->group = sc->group;
        dc->pack = sc->pack;
        dc->enabled = sc->enabled;
        dc->takes_header = sc->takes_header;
        dc->takes_body = sc->takes_body;
        dc->custom = sc->custom;
        dc->handler_kind = sc->handler_kind;
        dc->handler_target = g_strdup(sc->handler_target);
        dc->timeout_sec = sc->timeout_sec;
        g_ptr_array_add(p->commands, dc);
    }
    return p;
}

void profile_free(ProtocolProfile *p) {
    if (!p) {
        return;
    }
    g_free(p->active_mode);
    g_free(p->agent_name);
    g_free(p->role_description);
    g_free(p->custom_system_prompt);
    if (p->commands) {
        g_ptr_array_unref(p->commands);
    }
    if (p->packs) {
        g_ptr_array_unref(p->packs);
    }
    if (p->addon_skills) {
        g_ptr_array_unref(p->addon_skills);
    }
    g_free(p);
}

void profile_set_identity(ProtocolProfile *p, const char *name, const char *role) {
    if (!p) {
        return;
    }
    if (name && *name) {
        g_free(p->agent_name);
        p->agent_name = g_strdup(name);
    }
    if (role && *role) {
        g_free(p->role_description);
        p->role_description = g_strdup(role);
    }
}

void profile_set_system_prompt(ProtocolProfile *p, const char *prompt, bool replace) {
    if (!p) {
        return;
    }
    if (prompt) {
        g_free(p->custom_system_prompt);
        p->custom_system_prompt = g_strdup(prompt);
    }
    p->replace_system_prompt = replace;
}

static bool csv_contains_ci(const char *csv, const char *needle) {
    if (!csv || !*csv || !needle || !*needle) {
        return false;
    }
    g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
    for (char **it = parts; *it; it++) {
        char *s = g_strstrip(*it);
        if (*s && g_ascii_strcasecmp(s, needle) == 0) {
            return true;
        }
    }
    return false;
}

static void apply_command_csv(ProtocolProfile *p, const char *csv, bool enabled) {
    if (!p || !csv || !*csv) {
        return;
    }
    g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
    for (char **it = parts; *it; it++) {
        char *s = g_strstrip(*it);
        if (*s) {
            profile_set_command_enabled(p, s, enabled);
        }
    }
}

static void apply_pack_csv(ProtocolProfile *p, const char *csv, bool enabled) {
    if (!p || !csv || !*csv) {
        return;
    }
    g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
    for (char **it = parts; *it; it++) {
        char *s = g_strstrip(*it);
        if (!*s || g_ascii_strcasecmp(s, "none") == 0) {
            continue;
        }
        if (g_ascii_strcasecmp(s, "all") == 0) {
            for (guint i = 0; p->packs && i < p->packs->len; i++) {
                PackInfo *pk = p->packs->pdata[i];
                if (!pk->is_persona) {
                    profile_set_pack_enabled(p, pk->name, enabled);
                }
            }
            continue;
        }
        PackInfo *pk = profile_find_pack(p, s);
        if (pk && !pk->is_persona) {
            profile_set_pack_enabled(p, pk->name, enabled);
        }
    }
}

int profile_pack_forced_state(const ProtocolProfile *p, const char *pack_name) {
    if (!p || !pack_name || !*pack_name) {
        return 0;
    }
    PackInfo *pk = profile_find_pack(p, pack_name);
    if (!pk || pk->is_persona) {
        return 0;
    }
    const char *mode = (p->active_mode && *p->active_mode) ? p->active_mode : "agent-coding";
    if (g_ascii_strcasecmp(mode, "custom") == 0) {
        return 0;
    }
    if (g_ascii_strcasecmp(mode, "chat") == 0 || p->plain_chat) {
        return -1;
    }
    if (g_ascii_strcasecmp(mode, "agent-coding") == 0) {
        return pk->builtin ? 1 : 0;
    }
    PackInfo *persona = profile_find_pack(p, mode);
    if (!persona || persona->builtin || !persona->is_persona) {
        return 0;
    }
    if (persona->force_enable_packs && *persona->force_enable_packs &&
        (csv_contains_ci(persona->force_enable_packs, pack_name) ||
         csv_contains_ci(persona->force_enable_packs, "all"))) {
        return 1;
    }
    if (persona->force_disable_packs && *persona->force_disable_packs &&
        (csv_contains_ci(persona->force_disable_packs, pack_name) ||
         csv_contains_ci(persona->force_disable_packs, "all"))) {
        return -1;
    }
    if (persona->preset_packs) {
        if (csv_contains_ci(persona->preset_packs, pack_name)) {
            return 1;
        }
        if (pk->builtin) {
            if (csv_contains_ci(persona->preset_packs, "all")) {
                return 1;
            }
            return -1;
        }
    }
    return 0;
}

bool profile_path_is_persona_dir(const char *path) {
    if (!path || !*path) {
        return false;
    }
    g_autofree char *base = g_path_get_basename(path);
    if (base && (g_ascii_strcasecmp(base, "persona.lua") == 0 ||
                 g_ascii_strcasecmp(base, "persona.ini") == 0)) {
        return true;
    }
    g_autofree char *dir = g_path_get_dirname(path);
    if (dir && *dir) {
        g_autofree char *dbase = g_path_get_basename(dir);
        if (dbase && g_ascii_strcasecmp(dbase, "personas") == 0) {
            return true;
        }
        g_autofree char *pdir = g_path_get_dirname(dir);
        if (pdir && *pdir) {
            g_autofree char *pbase = g_path_get_basename(pdir);
            if (pbase && g_ascii_strcasecmp(pbase, "personas") == 0) {
                return true;
            }
        }
    }
    return false;
}

static bool pack_has_bundled_skills(const ProtocolProfile *p, const char *pack_name) {
    if (!p || !p->addon_skills || !pack_name || !*pack_name) {
        return false;
    }
    for (guint i = 0; i < p->addon_skills->len; i++) {
        const AddonSkill *sk = p->addon_skills->pdata[i];
        if (sk->pack_name && g_ascii_strcasecmp(sk->pack_name, pack_name) == 0) {
            return true;
        }
    }
    return false;
}

bool profile_set_mode(ProtocolProfile *p, const char *mode_name) {
    if (!p || !mode_name || !*mode_name) {
        return false;
    }
    g_autofree char *mode = g_strstrip(g_strdup(mode_name));
    if (g_ascii_strcasecmp(mode, "agent-coding") == 0 ||
        g_ascii_strcasecmp(mode, "coding") == 0 ||
        g_ascii_strcasecmp(mode, "default") == 0) {
        // Disable any active persona addons and restore standard Agent Coding defaults.
        for (guint i = 0; p->packs && i < p->packs->len; i++) {
            PackInfo *pk = p->packs->pdata[i];
            if (!pk->builtin && pk->is_persona) {
                profile_set_pack_enabled(p, pk->name, false);
            }
        }
        g_free(p->active_mode);
        p->active_mode = g_strdup("agent-coding");
        p->plain_chat = false;
        profile_set_identity(p, "Colosseum", "a coding agent harness");
        profile_set_system_prompt(p, "", false);
        p->enable_status = true;
        p->enable_say = true;
        p->require_final_say = true;
        p->enable_plan = true;
        p->enable_todo = true;
        p->enable_ask = true;
        p->enable_scratch = true;
        p->vision = VISION_NATIVE;
        profile_set_packs(p, PACK_ALL);
        profile_set_command_enabled(p, "patch", true);
        profile_set_command_enabled(p, "report", false);
        return true;
    }
    if (g_ascii_strcasecmp(mode, "chat") == 0 || g_ascii_strcasecmp(mode, "plain-chat") == 0 ||
        g_ascii_strcasecmp(mode, "plain") == 0) {
        // Pure LLM chat mode: zero &-protocol, zero packs, verbatim user system prompt.
        for (guint i = 0; p->packs && i < p->packs->len; i++) {
            PackInfo *pk = p->packs->pdata[i];
            if (!pk->builtin) {
                profile_set_pack_enabled(p, pk->name, false);
            }
        }
        g_free(p->active_mode);
        p->active_mode = g_strdup("chat");
        p->plain_chat = true;
        p->enable_scratch = false;
        profile_set_packs(p, 0);
        return true;
    }
    if (g_ascii_strcasecmp(mode, "custom") == 0) {
        bool was_plain = p->plain_chat;
        for (guint i = 0; p->packs && i < p->packs->len; i++) {
            PackInfo *pk = p->packs->pdata[i];
            if (!pk->builtin && pk->is_persona) {
                profile_set_pack_enabled(p, pk->name, false);
            }
        }
        g_free(p->active_mode);
        p->active_mode = g_strdup("custom");
        p->plain_chat = false;
        if (was_plain) {
            p->enable_status = true;
            p->enable_say = true;
            p->require_final_say = true;
            p->enable_plan = true;
            p->enable_todo = true;
            p->enable_ask = true;
            p->enable_scratch = true;
            p->vision = VISION_NATIVE;
            profile_set_packs(p, PACK_ALL);
            profile_set_command_enabled(p, "patch", false);
            profile_set_command_enabled(p, "report", false);
        }
        return true;
    }

    PackInfo *target = profile_find_pack(p, mode);
    if (!target || target->builtin) {
        return false;
    }

    // Disable all other persona packs so only the active persona governs settings.
    for (guint i = 0; p->packs && i < p->packs->len; i++) {
        PackInfo *pk = p->packs->pdata[i];
        if (!pk->builtin && pk->is_persona && pk != target) {
            profile_set_pack_enabled(p, pk->name, false);
        }
    }

    g_free(p->active_mode);
    p->active_mode = g_strdup(target->name);
    p->plain_chat = false;

    // Reset identity & system prompt to baseline before applying the selected persona so
    // switching between personas never leaks fields from the previously active persona.
    profile_set_identity(p, "Colosseum", "a coding agent harness");
    profile_set_system_prompt(p, "", false);

    // Apply persona identity & system prompt.
    if (target->agent_name && *target->agent_name) {
        profile_set_identity(p, target->agent_name, NULL);
    }
    if (target->role_description && *target->role_description) {
        profile_set_identity(p, NULL, target->role_description);
    }
    if (target->system_prompt && *target->system_prompt) {
        profile_set_system_prompt(p, target->system_prompt, target->replace_system_prompt);
    } else if (target->replace_system_prompt) {
        p->replace_system_prompt = true;
    }
    if (target->has_scratch_override) {
        p->enable_scratch = target->scratch_enabled;
    } else if (target->is_persona) {
        p->enable_scratch = false;
    }

    // Apply legacy `packs` preset if declared (sets built-in mask AND enables listed custom packs).
    if (target->preset_packs) {
        bool ok = true;
        unsigned mask = profile_parse_pack_list(target->preset_packs, &ok);
        profile_set_packs(p, mask);
        profile_set_command_enabled(p, "report", false);
        apply_pack_csv(p, target->preset_packs, true);
    }
    // Apply explicit pack-level forced disables and forced enables (works for built-in & custom packs).
    apply_pack_csv(p, target->force_disable_packs, false);
    apply_pack_csv(p, target->force_enable_packs, true);
    // If the persona bundles its own skills, ensure `&skill` is available unless explicitly disabled.
    if (pack_has_bundled_skills(p, target->name) &&
        profile_pack_forced_state(p, "skills") != -1 &&
        !csv_contains_ci(target->preset_disable, "skill")) {
        profile_set_command_enabled(p, "skill", true);
    }
    // Apply command-level disables before enables so explicit enables win (e.g. exec off + timer,wait on).
    apply_command_csv(p, target->preset_disable, false);
    apply_command_csv(p, target->preset_enable, true);
    profile_set_pack_enabled(p, target->name, true);
    return true;
}

void profile_set_packs(ProtocolProfile *p, unsigned pack_mask) {
    for (guint i = 0; i < p->commands->len; i++) {
        CommandSpec *c = p->commands->pdata[i];
        if (!c->custom) {
            c->enabled = (c->pack & pack_mask) != 0;
        }
    }
    if (!(pack_mask & PACK_CORE)) {
        p->thoughts = THOUGHTS_OFF;
        p->enable_status = false;
        p->enable_say = false;
        p->require_final_say = false;
        p->enable_plan = false;
        p->enable_todo = false;
        p->enable_ask = false;
    }
    if (!(pack_mask & PACK_VISION)) {
        p->vision = VISION_NONE;
    } else if (p->vision == VISION_NONE) {
        p->vision = VISION_NATIVE;
    }
    sync_flags(p);
}

bool profile_set_pack_enabled(ProtocolProfile *p, const char *pack_name, bool enabled) {
    if (!p || !pack_name || !*pack_name) {
        return false;
    }
    PackInfo *pk = profile_find_pack(p, pack_name);
    if (!pk) {
        return false;
    }
    pk->enabled = enabled;
    if (pk->builtin) {
        if (pk->builtin_bit == PACK_CORE) {
            p->enable_status = enabled;
            p->enable_say = enabled;
            p->require_final_say = enabled;
            p->enable_plan = enabled;
            p->enable_todo = enabled;
            p->enable_ask = enabled;
            if (!enabled) {
                p->thoughts = THOUGHTS_OFF;
            }
        } else if (pk->builtin_bit == PACK_VISION) {
            p->vision = enabled ? (p->vision == VISION_NONE ? VISION_NATIVE : p->vision)
                                : VISION_NONE;
        }
        for (guint i = 0; i < p->commands->len; i++) {
            CommandSpec *c = p->commands->pdata[i];
            if (!c->custom && (c->pack & pk->builtin_bit)) {
                if (g_str_equal(c->name, "end")) {
                    c->enabled = true;
                } else if ((g_str_equal(c->name, "patch") || g_str_equal(c->name, "report")) &&
                           enabled) {
                    // Keep patch off by default when toggling fs on; &report is subagents-only
                    // (depth >= 1 always enables it explicitly in make_subagent_profile).
                    c->enabled = false;
                } else {
                    c->enabled = enabled;
                }
            }
        }
        sync_flags(p);
    } else {
        for (guint i = 0; i < p->commands->len; i++) {
            CommandSpec *c = p->commands->pdata[i];
            if (c->custom && c->pack_name && g_ascii_strcasecmp(c->pack_name, pk->name) == 0) {
                c->enabled = enabled;
            }
        }
    }
    return true;
}

bool profile_set_command_enabled(ProtocolProfile *p, const char *name, bool enabled) {
    CommandSpec *c = find_mut(p, name);
    if (!c) {
        return false;
    }
    if (g_str_equal(name, "thoughts")) {
        p->thoughts = enabled ? THOUGHTS_REQUIRED : THOUGHTS_OFF;
    } else if (g_str_equal(name, "status")) {
        p->enable_status = enabled;
    } else if (g_str_equal(name, "say")) {
        p->enable_say = enabled;
        if (!enabled) {
            p->require_final_say = false;
        }
    } else if (g_str_equal(name, "final")) {
        p->require_final_say = enabled;
        if (enabled) {
            p->enable_say = true;
        }
    } else if (g_str_equal(name, "plan")) {
        p->enable_plan = enabled;
    } else if (g_str_equal(name, "todo")) {
        p->enable_todo = enabled;
    } else if (g_str_equal(name, "ask")) {
        p->enable_ask = enabled;
    } else if (g_str_equal(name, "look")) {
        p->vision = enabled ? (p->vision == VISION_NONE ? VISION_NATIVE : p->vision) : VISION_NONE;
    }
    c->enabled = enabled;
    if (g_str_equal(name, "end")) {
        c->enabled = true;
    }
    refresh_builtin_pack_states(p);
    return true;
}

void profile_set_thoughts(ProtocolProfile *p, ThoughtsMode mode) {
    p->thoughts = mode;
    sync_flags(p);
}

void profile_set_status(ProtocolProfile *p, bool enabled) {
    p->enable_status = enabled;
    sync_flags(p);
}

void profile_set_say(ProtocolProfile *p, bool enabled, bool require_final) {
    p->enable_say = enabled;
    p->require_final_say = enabled && require_final;
    sync_flags(p);
}

void profile_set_plan(ProtocolProfile *p, bool enabled) {
    p->enable_plan = enabled;
    sync_flags(p);
}

void profile_set_todo(ProtocolProfile *p, bool enabled) {
    p->enable_todo = enabled;
    sync_flags(p);
}

void profile_set_vision(ProtocolProfile *p, VisionMode mode) {
    p->vision = mode;
    CommandSpec *c = find_mut(p, "look");
    if (c) {
        c->enabled = mode != VISION_NONE;
    }
    sync_flags(p);
}

PackInfo *profile_upsert_custom_pack(ProtocolProfile *p, const char *name, const char *description,
                                     const char *instructions, bool enabled,
                                     const char *source_path) {
    if (!p || !name || !*name) {
        return NULL;
    }
    PackInfo *pk = profile_find_pack(p, name);
    if (pk) {
        if (pk->builtin) {
            return NULL;
        }
        g_free(pk->description);
        g_free(pk->instructions);
        pk->description = g_strdup(description ? description : "");
        pk->instructions = g_strdup(instructions ? instructions : "");
        if (source_path && *source_path) {
            g_free(pk->source_path);
            pk->source_path = g_strdup(source_path);
        }
        pk->enabled = enabled;
        return pk;
    }
    pk = g_new0(PackInfo, 1);
    pk->name = g_strdup(name);
    pk->description = g_strdup(description ? description : "");
    pk->instructions = g_strdup(instructions ? instructions : "");
    pk->source_path = g_strdup(source_path ? source_path : "");
    pk->builtin = false;
    pk->builtin_bit = 0;
    pk->enabled = enabled;
    g_ptr_array_add(p->packs, pk);
    return pk;
}

void profile_set_pack_persona(PackInfo *pk, bool is_persona, const char *agent_name,
                              const char *role_description, const char *system_prompt,
                              bool replace_system_prompt, bool has_scratch_override,
                              bool scratch_enabled, const char *preset_packs,
                              const char *preset_enable, const char *preset_disable,
                              int wake_interval_sec, const char *wake_prompt, bool has_watcher,
                              int watch_interval_sec) {
    if (!pk || pk->builtin) {
        return;
    }
    pk->is_persona = is_persona;
    g_free(pk->agent_name);
    pk->agent_name = (agent_name && *agent_name) ? g_strdup(agent_name) : NULL;
    g_free(pk->role_description);
    pk->role_description =
        (role_description && *role_description) ? g_strdup(role_description) : NULL;
    g_free(pk->system_prompt);
    pk->system_prompt = (system_prompt && *system_prompt) ? g_strdup(system_prompt) : NULL;
    pk->replace_system_prompt = replace_system_prompt;
    pk->has_scratch_override = has_scratch_override;
    pk->scratch_enabled = scratch_enabled;
    g_free(pk->preset_packs);
    pk->preset_packs = preset_packs ? g_strdup(preset_packs) : NULL;
    g_free(pk->preset_enable);
    pk->preset_enable = (preset_enable && *preset_enable) ? g_strdup(preset_enable) : NULL;
    g_free(pk->preset_disable);
    pk->preset_disable = (preset_disable && *preset_disable) ? g_strdup(preset_disable) : NULL;
    pk->wake_interval_sec = wake_interval_sec > 0 ? wake_interval_sec : 0;
    g_free(pk->wake_prompt);
    pk->wake_prompt = (wake_prompt && *wake_prompt) ? g_strdup(wake_prompt) : NULL;
    pk->has_watcher = has_watcher;
    pk->watch_interval_sec = watch_interval_sec > 0 ? watch_interval_sec : (has_watcher ? 30 : 0);
}

void profile_set_pack_forced_packs(PackInfo *pk, const char *force_enable_packs,
                                   const char *force_disable_packs) {
    if (!pk || pk->builtin) {
        return;
    }
    g_free(pk->force_enable_packs);
    pk->force_enable_packs =
        (force_enable_packs && *force_enable_packs) ? g_strdup(force_enable_packs) : NULL;
    g_free(pk->force_disable_packs);
    pk->force_disable_packs =
        (force_disable_packs && *force_disable_packs) ? g_strdup(force_disable_packs) : NULL;
}

bool profile_valid_skill_name(const char *name) {
    if (!name || !*name) {
        return false;
    }
    size_t len = strlen(name);
    if (len > 64 || !g_ascii_isalnum(name[0])) {
        return false;
    }
    if (strstr(name, "..") != NULL) {
        return false;
    }
    for (const char *p = name; *p; p++) {
        if (!g_ascii_isalnum(*p) && *p != '-' && *p != '_' && *p != '.') {
            return false;
        }
    }
    return true;
}

static char *normalize_skill_desc_p(const char *raw) {
    if (!raw || !*raw) {
        return g_strdup("");
    }
    g_autofree char *valid = g_utf8_make_valid(raw, -1);
    GString *out = g_string_new(NULL);
    bool prev_ws = true;
    for (const char *p = valid; *p; p++) {
        unsigned char ch = (unsigned char)*p;
        if (ch == '\r' || ch == '\n' || ch == '\t' || ch == ' ') {
            if (!prev_ws) {
                g_string_append_c(out, ' ');
                prev_ws = true;
            }
        } else {
            g_string_append_c(out, (char)ch);
            prev_ws = false;
        }
    }
    while (out->len > 0 && out->str[out->len - 1] == ' ') {
        g_string_truncate(out, out->len - 1);
    }
    if (out->len > 300) {
        const char *end = out->str + 297;
        while (end > out->str && (((unsigned char)*end) & 0xC0) == 0x80) {
            end--;
        }
        g_string_truncate(out, (gsize)(end - out->str));
        while (out->len > 0 && out->str[out->len - 1] == ' ') {
            g_string_truncate(out, out->len - 1);
        }
        g_string_append(out, "...");
    }
    return g_string_free(out, false);
}

static char *unquote_yaml_scalar_p(const char *s) {
    if (!s) {
        return g_strdup("");
    }
    g_autofree char *trimmed = g_strstrip(g_strdup(s));
    size_t len = strlen(trimmed);
    if (len >= 2 && ((trimmed[0] == '"' && trimmed[len - 1] == '"') ||
                     (trimmed[0] == '\'' && trimmed[len - 1] == '\''))) {
        char q = trimmed[0];
        GString *out = g_string_new(NULL);
        for (size_t i = 1; i + 1 < len; i++) {
            if (q == '"' && trimmed[i] == '\\' && i + 2 < len) {
                char next = trimmed[++i];
                if (next == 'n' || next == 't') {
                    g_string_append_c(out, ' ');
                } else {
                    g_string_append_c(out, next);
                }
            } else if (q == '\'' && trimmed[i] == '\'' && i + 2 < len && trimmed[i + 1] == '\'') {
                g_string_append_c(out, '\'');
                i++;
            } else {
                g_string_append_c(out, trimmed[i]);
            }
        }
        return g_string_free(out, false);
    }
    return g_strdup(trimmed);
}

static bool is_yaml_delim_line_p(const char *line, size_t len, bool allow_dots) {
    while (len > 0 && (line[len - 1] == '\r' || line[len - 1] == ' ' || line[len - 1] == '\t')) {
        len--;
    }
    if (len == 3 && line[0] == '-' && line[1] == '-' && line[2] == '-') {
        return true;
    }
    if (allow_dots && len == 3 && line[0] == '.' && line[1] == '.' && line[2] == '.') {
        return true;
    }
    return false;
}

const char *profile_parse_skill_markdown(const char *raw, char **name_out, char **desc_out) {
    if (name_out) {
        *name_out = NULL;
    }
    if (desc_out) {
        *desc_out = NULL;
    }
    if (!raw || !*raw) {
        return raw ? raw : "";
    }
    const char *p = raw;
    if (g_str_has_prefix(p, "\xef\xbb\xbf")) {
        p += 3;
    }
    const char *start = p;
    const char *scan = p;
    while (*scan == ' ' || *scan == '\t' || *scan == '\r' || *scan == '\n') {
        scan++;
    }
    const char *first_nl = strchr(scan, '\n');
    size_t first_len = first_nl ? (size_t)(first_nl - scan) : strlen(scan);
    if (first_nl && is_yaml_delim_line_p(scan, first_len, false)) {
        const char *cur = first_nl + 1;
        const char *fm_start = cur;
        const char *fm_end = NULL;
        const char *after_fm = NULL;
        while (*cur) {
            const char *nl = strchr(cur, '\n');
            size_t llen = nl ? (size_t)(nl - cur) : strlen(cur);
            if (is_yaml_delim_line_p(cur, llen, true)) {
                fm_end = cur;
                after_fm = nl ? (nl + 1) : (cur + llen);
                break;
            }
            if (!nl) {
                break;
            }
            cur = nl + 1;
        }
        if (fm_end) {
            g_autofree char *fm_text = g_strndup(fm_start, (size_t)(fm_end - fm_start));
            g_auto(GStrv) lines = g_strsplit(fm_text, "\n", -1);
            g_autofree char *found_name = NULL;
            g_autofree char *found_desc = NULL;
            for (int i = 0; lines[i]; i++) {
                char *ln = lines[i];
                size_t ll = strlen(ln);
                if (ll > 0 && ln[ll - 1] == '\r') {
                    ln[--ll] = '\0';
                }
                if (ln[0] == ' ' || ln[0] == '\t' || ln[0] == '#' || !ln[0]) {
                    continue;
                }
                char *colon = strchr(ln, ':');
                if (!colon) {
                    continue;
                }
                g_autofree char *key = g_strstrip(g_strndup(ln, (size_t)(colon - ln)));
                const char *val = colon + 1;
                while (*val == ' ' || *val == '\t') {
                    val++;
                }
                if (g_ascii_strcasecmp(key, "name") == 0 && *val) {
                    g_free(found_name);
                    found_name = unquote_yaml_scalar_p(val);
                } else if (g_ascii_strcasecmp(key, "description") == 0) {
                    bool is_block = (!*val || g_str_equal(val, ">") || g_str_equal(val, ">-") ||
                                     g_str_equal(val, ">+") || g_str_equal(val, "|") ||
                                     g_str_equal(val, "|-") || g_str_equal(val, "|+"));
                    GString *acc = g_string_new(NULL);
                    if (!is_block) {
                        g_string_append(acc, val);
                    }
                    while (lines[i + 1]) {
                        char *nxt = lines[i + 1];
                        size_t nl2 = strlen(nxt);
                        if (nl2 > 0 && nxt[nl2 - 1] == '\r') {
                            nxt[--nl2] = '\0';
                        }
                        if (nxt[0] == ' ' || nxt[0] == '\t') {
                            const char *s = nxt;
                            while (*s == ' ' || *s == '\t') {
                                s++;
                            }
                            if (*s) {
                                if (acc->len > 0) {
                                    g_string_append_c(acc, ' ');
                                }
                                g_string_append(acc, s);
                            }
                            i++;
                        } else if (!*nxt && is_block) {
                            i++;
                        } else {
                            break;
                        }
                    }
                    g_autofree char *raw_d = g_string_free(acc, false);
                    g_autofree char *unq = is_block ? g_strdup(raw_d) : unquote_yaml_scalar_p(raw_d);
                    g_free(found_desc);
                    found_desc = normalize_skill_desc_p(unq);
                }
            }
            if (name_out && found_name && profile_valid_skill_name(found_name)) {
                *name_out = g_steal_pointer(&found_name);
            }
            if (desc_out && found_desc && *found_desc) {
                *desc_out = g_steal_pointer(&found_desc);
            }
            while (*after_fm == '\r' || *after_fm == '\n') {
                after_fm++;
            }
            if (desc_out && !*desc_out && *after_fm) {
                const char *bnl = strchr(after_fm, '\n');
                g_autofree char *fl =
                    g_strndup(after_fm, bnl ? (size_t)(bnl - after_fm) : strlen(after_fm));
                const char *d = g_strstrip(fl);
                while (*d == '#' || *d == ' ') {
                    d++;
                }
                if (*d) {
                    *desc_out = normalize_skill_desc_p(d);
                }
            }
            return *after_fm ? after_fm : start;
        }
    }

    const char *cur = start;
    while (*cur) {
        const char *nl = strchr(cur, '\n');
        size_t llen = nl ? (size_t)(nl - cur) : strlen(cur);
        g_autofree char *line = g_strndup(cur, llen);
        const char *d = g_strstrip(line);
        while (*d == '#' || *d == ' ') {
            d++;
        }
        if (*d) {
            if (desc_out) {
                *desc_out = normalize_skill_desc_p(d);
            }
            break;
        }
        if (!nl) {
            break;
        }
        cur = nl + 1;
    }
    return start;
}

void profile_add_addon_skill(ProtocolProfile *p, const char *pack_name, const char *name,
                             const char *summary, const char *body) {
    if (!p || !p->addon_skills || !body || !*body) {
        return;
    }
    g_autofree char *fm_name = NULL;
    g_autofree char *fm_desc = NULL;
    profile_parse_skill_markdown(body, &fm_name, &fm_desc);

    const char *resolved_name = (name && *name) ? name : fm_name;
    if (!resolved_name || !*resolved_name || !profile_valid_skill_name(resolved_name)) {
        return;
    }
    const char *resolved_sum =
        (summary && *summary) ? summary : ((fm_desc && *fm_desc) ? fm_desc : "");
    const char *pname = (pack_name && *pack_name) ? pack_name : "custom";
    for (guint i = 0; i < p->addon_skills->len; i++) {
        AddonSkill *ex = p->addon_skills->pdata[i];
        if (g_ascii_strcasecmp(ex->name, resolved_name) == 0) {
            g_free(ex->name);
            g_free(ex->summary);
            g_free(ex->body);
            g_free(ex->pack_name);
            ex->name = g_strdup(resolved_name);
            ex->summary = g_strdup(resolved_sum);
            ex->body = g_strdup(body);
            ex->pack_name = g_strdup(pname);
            return;
        }
    }
    AddonSkill *sk = g_new0(AddonSkill, 1);
    sk->name = g_strdup(resolved_name);
    sk->summary = g_strdup(resolved_sum);
    sk->body = g_strdup(body);
    sk->pack_name = g_strdup(pname);
    g_ptr_array_add(p->addon_skills, sk);
}

void profile_clear_pack_skills(ProtocolProfile *p, const char *pack_name) {
    if (!p || !p->addon_skills || !pack_name || !*pack_name) {
        return;
    }
    for (gint i = (gint)p->addon_skills->len - 1; i >= 0; i--) {
        AddonSkill *sk = p->addon_skills->pdata[i];
        if (sk->pack_name && g_ascii_strcasecmp(sk->pack_name, pack_name) == 0) {
            g_ptr_array_remove_index(p->addon_skills, (guint)i);
        }
    }
}

const AddonSkill *profile_find_addon_skill(const ProtocolProfile *p, const char *name) {
    if (!p || !p->addon_skills || !name || !*name) {
        return NULL;
    }
    for (guint i = 0; i < p->addon_skills->len; i++) {
        const AddonSkill *sk = p->addon_skills->pdata[i];
        if (g_str_equal(sk->name, name)) {
            PackInfo *pk = profile_find_pack(p, sk->pack_name);
            if (!pk || pk->enabled) {
                return sk;
            }
        }
    }
    return NULL;
}

void profile_clear_pack_commands(ProtocolProfile *p, const char *pack_name) {
    if (!p || !pack_name || !*pack_name) {
        return;
    }
    for (gint i = (gint)p->commands->len - 1; i >= 0; i--) {
        CommandSpec *c = p->commands->pdata[i];
        if (c->custom && c->pack_name && g_ascii_strcasecmp(c->pack_name, pack_name) == 0) {
            g_ptr_array_remove_index(p->commands, (guint)i);
        }
    }
}

bool profile_delete_custom_pack(ProtocolProfile *p, const char *pack_name, bool delete_file,
                                char *err, size_t err_size) {
    if (!p || !pack_name || !*pack_name) {
        if (err && err_size) {
            snprintf(err, err_size, "missing pack name");
        }
        return false;
    }
    for (guint i = 0; i < p->packs->len; i++) {
        PackInfo *pk = p->packs->pdata[i];
        if (g_ascii_strcasecmp(pk->name, pack_name) == 0) {
            if (pk->builtin) {
                if (err && err_size) {
                    snprintf(err, err_size, "cannot delete built-in pack '%s'", pack_name);
                }
                return false;
            }
            if (delete_file && pk->source_path && *pk->source_path) {
                g_autofree char *bname = g_path_get_basename(pk->source_path);
                if (g_ascii_strcasecmp(bname, "pack.lua") == 0 ||
                    g_ascii_strcasecmp(bname, "pack.ini") == 0 ||
                    g_ascii_strcasecmp(bname, "persona.lua") == 0 ||
                    g_ascii_strcasecmp(bname, "persona.ini") == 0) {
                    // Folder-based addon: remove all files inside the addon folder and the folder itself.
                    g_autofree char *adir = g_path_get_dirname(pk->source_path);
                    GDir *gd = g_dir_open(adir, 0, NULL);
                    if (gd) {
                        const char *fn;
                        while ((fn = g_dir_read_name(gd)) != NULL) {
                            g_autofree char *fp = g_build_filename(adir, fn, NULL);
                            g_unlink(fp);
                        }
                        g_dir_close(gd);
                    }
                    g_rmdir(adir);
                } else if (g_file_test(pk->source_path, G_FILE_TEST_EXISTS) &&
                           g_unlink(pk->source_path) != 0) {
                    if (err && err_size) {
                        snprintf(err, err_size, "failed to remove %s: %s", pk->source_path,
                                 g_strerror(errno));
                    }
                    return false;
                }
            }
            bool was_active_mode =
                p->active_mode && g_ascii_strcasecmp(p->active_mode, pk->name) == 0;
            profile_clear_pack_commands(p, pk->name);
            profile_clear_pack_skills(p, pk->name);
            g_ptr_array_remove_index(p->packs, i);
            if (was_active_mode) {
                profile_set_mode(p, "agent-coding");
            }
            return true;
        }
    }
    if (err && err_size) {
        snprintf(err, err_size, "pack '%s' not found", pack_name);
    }
    return false;
}

void profile_add_pack_command(ProtocolProfile *p, const char *pack_name, const char *name,
                              const char *signature, const char *description, bool takes_header,
                              bool takes_body, CustomCommandHandler handler_kind,
                              const char *handler_target, int timeout_sec, bool enabled) {
    if (!p || !name || !*name) {
        return;
    }
    const char *pname = (pack_name && *pack_name) ? pack_name : "custom";
    if (!profile_find_pack(p, pname)) {
        profile_upsert_custom_pack(p, pname, "Custom command pack", "", enabled, NULL);
    }
    if (timeout_sec <= 0) {
        timeout_sec = 30;
    }
    g_autofree char *default_sig = g_strdup_printf("&%s", name);
    const char *sig = (signature && *signature) ? signature : default_sig;

    CommandSpec *existing = find_mut(p, name);
    if (existing) {
        g_free(existing->signature);
        g_free(existing->description);
        g_free(existing->pack_name);
        g_free(existing->handler_target);
        existing->signature = g_strdup(sig);
        existing->description = g_strdup(description ? description : "");
        existing->pack_name = g_strdup(pname);
        existing->takes_header = takes_header;
        existing->takes_body = takes_body;
        existing->enabled = enabled;
        existing->custom = true;
        existing->handler_kind = handler_kind;
        existing->handler_target = g_strdup(handler_target ? handler_target : "");
        existing->timeout_sec = timeout_sec;
        return;
    }
    CommandSpec *c = g_new0(CommandSpec, 1);
    c->name = g_strdup(name);
    c->signature = g_strdup(sig);
    c->description = g_strdup(description ? description : "");
    c->pack_name = g_strdup(pname);
    c->group = CMD_GROUP_ACTION;
    c->pack = 0;
    c->takes_header = takes_header;
    c->takes_body = takes_body;
    c->enabled = enabled;
    c->custom = true;
    c->handler_kind = handler_kind;
    c->handler_target = g_strdup(handler_target ? handler_target : "");
    c->timeout_sec = timeout_sec;
    // Insert right before &end so &end stays last in command listing.
    if (p->commands->len > 0) {
        g_ptr_array_insert(p->commands, (gint)p->commands->len - 1, c);
    } else {
        g_ptr_array_add(p->commands, c);
    }
}

void profile_add_custom_command(ProtocolProfile *p, const char *name, const char *signature,
                                const char *description, bool takes_header, bool takes_body) {
    profile_add_pack_command(p, "custom", name, signature, description, takes_header, takes_body,
                             CMD_HANDLER_EXTERNAL, "", 30, true);
}

const CommandSpec *profile_find_command(const ProtocolProfile *p, const char *name, size_t len) {
    if (!p || !name || !len) {
        return NULL;
    }
    for (guint i = 0; i < p->commands->len; i++) {
        const CommandSpec *c = p->commands->pdata[i];
        if (strlen(c->name) == len && !memcmp(c->name, name, len)) {
            return c;
        }
    }
    return NULL;
}

bool profile_has_command(const ProtocolProfile *p, const char *name) {
    const CommandSpec *c = profile_find_command(p, name, strlen(name));
    return c && c->enabled;
}

bool profile_has_pack_enabled(const ProtocolProfile *p, unsigned pack) {
    for (guint i = 0; i < p->commands->len; i++) {
        const CommandSpec *c = p->commands->pdata[i];
        if (c->enabled && (c->pack & pack)) {
            return true;
        }
    }
    return false;
}

unsigned profile_parse_pack_list(const char *csv, bool *ok) {
    if (ok) {
        *ok = true;
    }
    if (!csv || !*csv) {
        return 0;
    }
    unsigned mask = 0;
    g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
    for (char **it = parts; *it; it++) {
        char *s = g_strstrip(*it);
        if (!*s || g_str_equal(s, "none")) {
            continue;
        }
        if (g_str_equal(s, "all")) {
            mask |= PACK_ALL;
        } else if (g_str_equal(s, "core")) {
            mask |= PACK_CORE;
        } else if (g_str_equal(s, "fs")) {
            mask |= PACK_FS;
        } else if (g_str_equal(s, "exec")) {
            mask |= PACK_EXEC;
        } else if (g_str_equal(s, "web")) {
            mask |= PACK_WEB;
        } else if (g_str_equal(s, "vision")) {
            mask |= PACK_VISION;
        } else if (g_str_equal(s, "subagents")) {
            mask |= PACK_SUBAGENTS;
        } else if (g_str_equal(s, "skills")) {
            mask |= PACK_SKILLS;
        } else if (g_str_equal(s, "mcp")) {
            mask |= PACK_MCP;
        } else if (ok) {
            *ok = false;
        }
    }
    return mask;
}

static void parse_command_group(GKeyFile *kf, const char *group, const char *cname,
                                ProtocolProfile *p, const char *default_pack, bool pack_enabled) {
    g_autofree char *sig = g_key_file_get_string(kf, group, "signature", NULL);
    g_autofree char *desc = g_key_file_get_string(kf, group, "description", NULL);
    g_autofree char *cpack = g_key_file_get_string(kf, group, "pack", NULL);
    g_autofree char *exec_cmd = g_key_file_get_string(kf, group, "exec", NULL);
    g_autofree char *webhook = g_key_file_get_string(kf, group, "webhook", NULL);
    g_autofree char *lua_code = g_key_file_get_string(kf, group, "lua", NULL);
    g_autofree char *lua_file = g_key_file_get_string(kf, group, "lua_file", NULL);
    g_autofree char *handler = g_key_file_get_string(kf, group, "handler", NULL);
    g_autofree char *reply = g_key_file_get_string(kf, group, "reply", NULL);
    bool hdr = g_key_file_has_key(kf, group, "header", NULL)
                   ? g_key_file_get_boolean(kf, group, "header", NULL)
                   : true;
    bool body = g_key_file_has_key(kf, group, "body", NULL)
                    ? g_key_file_get_boolean(kf, group, "body", NULL)
                    : false;
    bool enabled = pack_enabled;
    if (g_key_file_has_key(kf, group, "enabled", NULL)) {
        enabled = pack_enabled && g_key_file_get_boolean(kf, group, "enabled", NULL);
    }
    int timeout = 30;
    if (g_key_file_has_key(kf, group, "timeout", NULL)) {
        g_autoptr(GError) terr = NULL;
        int t = g_key_file_get_integer(kf, group, "timeout", &terr);
        if (!terr && t > 0 && t <= 600) {
            timeout = t;
        }
    }

    CustomCommandHandler hkind = CMD_HANDLER_EXTERNAL;
    g_autofree char *htarget_owned = NULL;
    const char *htarget = "";
    if (lua_file && *lua_file) {
        hkind = CMD_HANDLER_LUA;
        htarget_owned = g_strdup_printf("script:%s", lua_file);
        htarget = htarget_owned;
    } else if (lua_code && *lua_code) {
        hkind = CMD_HANDLER_LUA;
        htarget = lua_code;
    } else if (exec_cmd && *exec_cmd) {
        hkind = CMD_HANDLER_EXEC;
        htarget = exec_cmd;
    } else if (webhook && *webhook) {
        hkind = CMD_HANDLER_WEBHOOK;
        htarget = webhook;
    } else if (handler && (g_ascii_strcasecmp(handler, "event") == 0 ||
                           g_ascii_strcasecmp(handler, "log") == 0 ||
                           g_ascii_strcasecmp(handler, "none") == 0)) {
        hkind = CMD_HANDLER_EVENT;
        htarget = (reply && *reply) ? reply : "";
    } else if (handler && g_ascii_strcasecmp(handler, "external") == 0) {
        hkind = CMD_HANDLER_EXTERNAL;
        htarget = "";
    } else if (reply && *reply) {
        hkind = CMD_HANDLER_EVENT;
        htarget = reply;
    }

    const char *pname = (cpack && *cpack) ? cpack : default_pack;
    profile_add_pack_command(p, pname, cname, sig, desc, hdr, body, hkind, htarget, timeout,
                             enabled);
}

static char *normalize_native_path(char *path) {
#ifdef _WIN32
    if (path) {
        for (char *p = path; *p; p++) {
            if (*p == '/') {
                *p = '\\';
            }
        }
    }
#endif
    return path;
}

char *profile_packs_dir(void) {
    const char *xdg = g_getenv("XDG_CONFIG_HOME");
    const char *base = (xdg && *xdg) ? xdg : g_get_user_config_dir();
    return normalize_native_path(g_build_filename(base, "colosseum", "packs", NULL));
}

char *profile_workspace_packs_dir(const char *workspace_root) {
    if (!workspace_root || !*workspace_root) {
        return NULL;
    }
    return normalize_native_path(g_build_filename(workspace_root, ".colosseum", "packs", NULL));
}

char *profile_personas_dir(void) {
    const char *xdg = g_getenv("XDG_CONFIG_HOME");
    const char *base = (xdg && *xdg) ? xdg : g_get_user_config_dir();
    return normalize_native_path(g_build_filename(base, "colosseum", "personas", NULL));
}

char *profile_workspace_personas_dir(const char *workspace_root) {
    if (!workspace_root || !*workspace_root) {
        return NULL;
    }
    return normalize_native_path(g_build_filename(workspace_root, ".colosseum", "personas", NULL));
}

char *profile_skills_dir(void) {
    const char *xdg = g_getenv("XDG_CONFIG_HOME");
    const char *base = (xdg && *xdg) ? xdg : g_get_user_config_dir();
    return normalize_native_path(g_build_filename(base, "colosseum", "skills", NULL));
}

char *profile_workspace_skills_dir(const char *workspace_root) {
    if (!workspace_root || !*workspace_root) {
        return NULL;
    }
    return normalize_native_path(g_build_filename(workspace_root, ".colosseum", "skills", NULL));
}

static void append_gkeyfile_escaped(GString *dst, const char *s) {
    for (const char *p = s; p && *p; p++) {
        if (*p == '\\') {
            g_string_append(dst, "\\\\");
        } else if (*p == '\n') {
            g_string_append(dst, "\\n");
        } else if (*p == '\r') {
            // strip CR
        } else {
            g_string_append_c(dst, *p);
        }
    }
}

// Preprocess INI multiline blocks (`key = |` followed by indented lines, or `key = first` followed
// by indented continuation lines) into standard GKeyFile single-line `\n`-escaped entries.
static char *preprocess_ini_multiline(const char *raw) {
    if (!raw) {
        return g_strdup("");
    }
    const char *src = g_str_has_prefix(raw, "\xef\xbb\xbf") ? (raw + 3) : raw;
    g_auto(GStrv) lines = g_strsplit(src, "\n", -1);
    GString *out = g_string_new(NULL);
    for (int i = 0; lines[i]; i++) {
        char *ln = lines[i];
        size_t ll = strlen(ln);
        if (ll > 0 && ln[ll - 1] == '\r') {
            ln[--ll] = '\0';
        }
        char *eq = (ln[0] && ln[0] != ' ' && ln[0] != '\t' && ln[0] != '[' && ln[0] != '#' &&
                    ln[0] != ';')
                       ? strchr(ln, '=')
                       : NULL;
        if (!eq) {
            g_string_append(out, ln);
            g_string_append_c(out, '\n');
            continue;
        }
        const char *val = eq + 1;
        while (*val == ' ' || *val == '\t') {
            val++;
        }
        bool is_pipe = (g_str_equal(val, "|") || g_str_equal(val, "|-") || g_str_equal(val, ">") ||
                        g_str_equal(val, ">-"));
        bool has_indented_next = false;
        if (lines[i + 1]) {
            char c0 = lines[i + 1][0];
            has_indented_next = (c0 == ' ' || c0 == '\t');
        }
        if (!is_pipe && !has_indented_next) {
            g_string_append(out, ln);
            g_string_append_c(out, '\n');
            continue;
        }

        int start_j = i + 1;
        int end_j = start_j;
        int j = start_j;
        while (lines[j]) {
            char *nxt = lines[j];
            size_t nl = strlen(nxt);
            if (nl > 0 && nxt[nl - 1] == '\r') {
                nxt[--nl] = '\0';
            }
            if (nxt[0] == ' ' || nxt[0] == '\t') {
                j++;
                end_j = j;
            } else if (nxt[0] == '\0') {
                int k = j + 1;
                while (lines[k] && (lines[k][0] == '\0' ||
                                    (lines[k][0] == '\r' && lines[k][1] == '\0'))) {
                    k++;
                }
                if (lines[k] && (lines[k][0] == ' ' || lines[k][0] == '\t')) {
                    j++;
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        gsize min_indent = G_MAXSIZE;
        for (int k = start_j; k < end_j; k++) {
            const char *s = lines[k];
            if (!s[0]) {
                continue;
            }
            gsize ind = 0;
            while (s[ind] == ' ' || s[ind] == '\t') {
                ind++;
            }
            if (s[ind] && ind < min_indent) {
                min_indent = ind;
            }
        }
        if (min_indent == G_MAXSIZE) {
            min_indent = 0;
        }

        g_string_append_len(out, ln, (gssize)(eq - ln));
        g_string_append(out, "= ");
        bool first_out = true;
        if (!is_pipe && *val) {
            append_gkeyfile_escaped(out, val);
            first_out = false;
        }
        for (int k = start_j; k < end_j; k++) {
            const char *s = lines[k];
            gsize slen = strlen(s);
            const char *trimmed = (slen >= min_indent) ? (s + min_indent) : "";
            if (!first_out) {
                g_string_append(out, "\\n");
            }
            append_gkeyfile_escaped(out, trimmed);
            first_out = false;
        }
        g_string_append_c(out, '\n');
        i = end_j - 1;
    }
    return g_string_free(out, false);
}

bool profile_load_pack_file(ProtocolProfile *p, const char *path, char *err, size_t err_size) {
    if (!p || !path || !*path) {
        if (err && err_size) {
            snprintf(err, err_size, "invalid pack path");
        }
        return false;
    }
    if (g_file_test(path, G_FILE_TEST_IS_DIR)) {
        const char *const candidates[] = {"persona.lua", "persona.ini", "pack.lua", "pack.ini"};
        for (size_t i = 0; i < G_N_ELEMENTS(candidates); i++) {
            g_autofree char *fp = g_build_filename(path, candidates[i], NULL);
            if (g_file_test(fp, G_FILE_TEST_IS_REGULAR)) {
                return g_str_has_suffix(fp, ".lua") ? lua_pack_load_file(p, fp, err, err_size)
                                                    : profile_load_pack_file(p, fp, err, err_size);
            }
        }
        if (err && err_size) {
            snprintf(err, err_size,
                     "directory '%s' has no pack.lua, pack.ini, persona.lua, or persona.ini", path);
        }
        return false;
    }
    if (g_str_has_suffix(path, ".lua")) {
        return lua_pack_load_file(p, path, err, err_size);
    }
    g_autofree char *raw_ini = NULL;
    g_autoptr(GError) gerr = NULL;
    if (!g_file_get_contents(path, &raw_ini, NULL, &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr ? gerr->message : "failed to read INI file");
        }
        return false;
    }
    g_autofree char *norm_ini = preprocess_ini_multiline(raw_ini);
    g_autoptr(GKeyFile) kf = g_key_file_new();
    if (!g_key_file_load_from_data(kf, norm_ini, -1, G_KEY_FILE_NONE, &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr->message);
        }
        return false;
    }

    bool has_persona_grp = g_key_file_has_group(kf, "persona");
    const char *meta_grp = has_persona_grp ? "persona" : "pack";

    g_autofree char *name = g_key_file_get_string(kf, meta_grp, "name", NULL);
    if (!name || !*name) {
        g_autofree char *base = g_path_get_basename(path);
        if (g_ascii_strcasecmp(base, "pack.ini") == 0 ||
            g_ascii_strcasecmp(base, "persona.ini") == 0) {
            g_autofree char *pdir = g_path_get_dirname(path);
            g_free(name);
            name = g_path_get_basename(pdir);
        } else {
            char *dot = strrchr(base, '.');
            if (dot) {
                *dot = '\0';
            }
            g_free(name);
            name = g_strdup(base);
        }
    }
    g_strstrip(name);
    if (!profile_valid_slug(name)) {
        if (err && err_size) {
            snprintf(err, err_size, "invalid pack name '%s'", name);
        }
        return false;
    }
    PackInfo *existing = profile_find_pack(p, name);
    if (existing && existing->builtin) {
        if (err && err_size) {
            snprintf(err, err_size, "custom pack cannot reuse built-in name '%s'", name);
        }
        return false;
    }

    g_autofree char *desc = g_key_file_get_string(kf, meta_grp, "description", NULL);
    g_autofree char *instr = g_key_file_get_string(kf, meta_grp, "instructions", NULL);
    bool default_persona = has_persona_grp || profile_path_is_persona_dir(path);
    bool is_persona = g_key_file_has_key(kf, meta_grp, "persona", NULL)
                          ? g_key_file_get_boolean(kf, meta_grp, "persona", NULL)
                          : default_persona;
    bool enabled = g_key_file_has_key(kf, meta_grp, "enabled", NULL)
                       ? g_key_file_get_boolean(kf, meta_grp, "enabled", NULL)
                       : !is_persona;

    PackInfo *pk =
        profile_upsert_custom_pack(p, name, desc ? desc : "", instr ? instr : "", enabled, path);
    if (pk) {
        g_autofree char *aname = g_key_file_get_string(kf, meta_grp, "agent_name", NULL);
        g_autofree char *arole = g_key_file_get_string(kf, meta_grp, "role", NULL);
        g_autofree char *sprompt = g_key_file_get_string(kf, meta_grp, "system_prompt", NULL);
        bool rprompt = g_key_file_has_key(kf, meta_grp, "replace_prompt", NULL)
                           ? g_key_file_get_boolean(kf, meta_grp, "replace_prompt", NULL)
                           : false;
        bool has_scr = g_key_file_has_key(kf, meta_grp, "scratch", NULL);
        bool scr_en = has_scr ? g_key_file_get_boolean(kf, meta_grp, "scratch", NULL) : false;
        g_autofree char *ppacks = g_key_file_get_string(kf, meta_grp, "packs", NULL);
        g_autofree char *fen = g_key_file_get_string(kf, meta_grp, "enable_packs", NULL);
        if (!fen) {
            fen = g_key_file_get_string(kf, meta_grp, "force_enable_packs", NULL);
        }
        g_autofree char *fdis = g_key_file_get_string(kf, meta_grp, "disable_packs", NULL);
        if (!fdis) {
            fdis = g_key_file_get_string(kf, meta_grp, "force_disable_packs", NULL);
        }
        g_autofree char *penable = g_key_file_get_string(kf, meta_grp, "enable", NULL);
        g_autofree char *pdisable = g_key_file_get_string(kf, meta_grp, "disable", NULL);
        int wake_iv = g_key_file_has_key(kf, meta_grp, "wake_interval", NULL)
                          ? g_key_file_get_integer(kf, meta_grp, "wake_interval", NULL)
                          : 0;
        g_autofree char *wprompt = g_key_file_get_string(kf, meta_grp, "wake_prompt", NULL);
        profile_set_pack_persona(pk, is_persona, aname, arole, sprompt, rprompt, has_scr, scr_en,
                                 ppacks, penable, pdisable, wake_iv, wprompt, false, 0);
        profile_set_pack_forced_packs(pk, fen, fdis);
    }
    profile_clear_pack_commands(p, name);
    profile_clear_pack_skills(p, name);

    g_autofree char *pack_dir = g_path_get_dirname(path);
    g_auto(GStrv) groups = g_key_file_get_groups(kf, NULL);
    for (char **g = groups; groups && *g; g++) {
        if (g_str_has_prefix(*g, "command.")) {
            const char *cname = *g + strlen("command.");
            if (!*cname || !profile_valid_slug(cname)) {
                continue;
            }
            parse_command_group(kf, *g, cname, p, name, enabled);
        } else if (g_str_equal(*g, "skill") || g_str_has_prefix(*g, "skill.")) {
            const char *sname = g_str_has_prefix(*g, "skill.") ? (*g + strlen("skill.")) : "";
            g_autofree char *sum = g_key_file_get_string(kf, *g, "summary", NULL);
            g_autofree char *sbody = g_key_file_get_string(kf, *g, "body", NULL);
            g_autofree char *sfile = g_key_file_get_string(kf, *g, "file", NULL);
            if ((!sbody || !*sbody) && sfile && *sfile) {
                g_autofree char *fp =
                    g_path_is_absolute(sfile) ? g_strdup(sfile)
                                              : g_build_filename(pack_dir, sfile, NULL);
                g_free(sbody);
                sbody = NULL;
                g_file_get_contents(fp, &sbody, NULL, NULL);
            }
            if (sbody && *sbody) {
                g_autofree char *fm_name = NULL;
                profile_parse_skill_markdown(sbody, &fm_name, NULL);
                const char *use_name =
                    (fm_name && *fm_name) ? fm_name : (profile_valid_skill_name(sname) ? sname : NULL);
                if (use_name && *use_name) {
                    profile_add_addon_skill(p, name, use_name, sum ? sum : "", sbody);
                }
            }
        }
    }
    return true;
}

bool profile_save_pack_file(ProtocolProfile *p, const char *pack_name, const char *path,
                            char *err, size_t err_size) {
    PackInfo *pk = profile_find_pack(p, pack_name);
    if (!pk || pk->builtin) {
        if (err && err_size) {
            snprintf(err, err_size, "custom pack '%s' not found", pack_name ? pack_name : "");
        }
        return false;
    }
    g_autofree char *target = NULL;
    if (path && *path) {
        target = g_strdup(path);
    } else if (pk->source_path && *pk->source_path) {
        target = g_strdup(pk->source_path);
    } else {
        g_autofree char *dir = profile_packs_dir();
        target = g_strdup_printf("%s%c%s.ini", dir, G_DIR_SEPARATOR, pk->name);
    }
    if (g_str_has_suffix(target, ".lua")) {
        lua_pack_set_file_enabled(target, pk->enabled);
        return true;
    }
    g_autofree char *dir = g_path_get_dirname(target);
    if (g_mkdir_with_parents(dir, 0700) < 0) {
        if (err && err_size) {
            snprintf(err, err_size, "could not create pack directory: %s", g_strerror(errno));
        }
        return false;
    }

    g_autoptr(GKeyFile) kf = g_key_file_new();
    g_key_file_set_string(kf, "pack", "name", pk->name);
    g_key_file_set_string(kf, "pack", "description", pk->description ? pk->description : "");
    if (pk->instructions && *pk->instructions) {
        g_key_file_set_string(kf, "pack", "instructions", pk->instructions);
    }
    g_key_file_set_boolean(kf, "pack", "enabled", pk->enabled);
    if (pk->is_persona) {
        g_key_file_set_boolean(kf, "pack", "persona", TRUE);
    }
    if (pk->agent_name && *pk->agent_name) {
        g_key_file_set_string(kf, "pack", "agent_name", pk->agent_name);
    }
    if (pk->role_description && *pk->role_description) {
        g_key_file_set_string(kf, "pack", "role", pk->role_description);
    }
    if (pk->system_prompt && *pk->system_prompt) {
        g_key_file_set_string(kf, "pack", "system_prompt", pk->system_prompt);
    }
    if (pk->replace_system_prompt) {
        g_key_file_set_boolean(kf, "pack", "replace_prompt", TRUE);
    }
    if (pk->has_scratch_override) {
        g_key_file_set_boolean(kf, "pack", "scratch", pk->scratch_enabled);
    }
    if (pk->preset_packs) {
        g_key_file_set_string(kf, "pack", "packs", pk->preset_packs);
    }
    if (pk->force_enable_packs && *pk->force_enable_packs) {
        g_key_file_set_string(kf, "pack", "enable_packs", pk->force_enable_packs);
    }
    if (pk->force_disable_packs && *pk->force_disable_packs) {
        g_key_file_set_string(kf, "pack", "disable_packs", pk->force_disable_packs);
    }
    if (pk->preset_enable && *pk->preset_enable) {
        g_key_file_set_string(kf, "pack", "enable", pk->preset_enable);
    }
    if (pk->preset_disable && *pk->preset_disable) {
        g_key_file_set_string(kf, "pack", "disable", pk->preset_disable);
    }
    if (pk->wake_interval_sec > 0) {
        g_key_file_set_integer(kf, "pack", "wake_interval", pk->wake_interval_sec);
    }
    if (pk->wake_prompt && *pk->wake_prompt) {
        g_key_file_set_string(kf, "pack", "wake_prompt", pk->wake_prompt);
    }

    for (guint i = 0; i < p->commands->len; i++) {
        const CommandSpec *c = p->commands->pdata[i];
        if (!c->custom || !c->pack_name || g_ascii_strcasecmp(c->pack_name, pk->name) != 0) {
            continue;
        }
        g_autofree char *grp = g_strdup_printf("command.%s", c->name);
        g_key_file_set_string(kf, grp, "signature", c->signature ? c->signature : "");
        g_key_file_set_string(kf, grp, "description", c->description ? c->description : "");
        g_key_file_set_boolean(kf, grp, "header", c->takes_header);
        g_key_file_set_boolean(kf, grp, "body", c->takes_body);
        g_key_file_set_boolean(kf, grp, "enabled", c->enabled);
        if (c->timeout_sec > 0 && c->timeout_sec != 30) {
            g_key_file_set_integer(kf, grp, "timeout", c->timeout_sec);
        }
        if (c->handler_kind == CMD_HANDLER_LUA && c->handler_target && *c->handler_target) {
            if (g_str_has_prefix(c->handler_target, "script:")) {
                g_key_file_set_string(kf, grp, "lua_file", c->handler_target + 7);
            } else {
                g_key_file_set_string(kf, grp, "lua", c->handler_target);
            }
        } else if (c->handler_kind == CMD_HANDLER_EXEC && c->handler_target && *c->handler_target) {
            g_key_file_set_string(kf, grp, "exec", c->handler_target);
        } else if (c->handler_kind == CMD_HANDLER_WEBHOOK && c->handler_target &&
                   *c->handler_target) {
            g_key_file_set_string(kf, grp, "webhook", c->handler_target);
        } else if (c->handler_kind == CMD_HANDLER_EVENT) {
            g_key_file_set_string(kf, grp, "handler", "event");
            if (c->handler_target && *c->handler_target) {
                g_key_file_set_string(kf, grp, "reply", c->handler_target);
            }
        } else {
            g_key_file_set_string(kf, grp, "handler", "external");
        }
    }
    for (guint i = 0; p->addon_skills && i < p->addon_skills->len; i++) {
        const AddonSkill *sk = p->addon_skills->pdata[i];
        if (!sk->pack_name || g_ascii_strcasecmp(sk->pack_name, pk->name) != 0) {
            continue;
        }
        g_autofree char *grp = g_strdup_printf("skill.%s", sk->name);
        if (sk->summary && *sk->summary) {
            g_key_file_set_string(kf, grp, "summary", sk->summary);
        }
        g_key_file_set_string(kf, grp, "body", sk->body ? sk->body : "");
    }

    g_autoptr(GError) gerr = NULL;
    gsize len = 0;
    g_autofree char *data = g_key_file_to_data(kf, &len, &gerr);
    if (!data ||
        !g_file_set_contents_full(target, data, (gssize)len, G_FILE_SET_CONTENTS_CONSISTENT, 0600,
                                  &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr ? gerr->message : "failed to save pack");
        }
        return false;
    }
    g_free(pk->source_path);
    pk->source_path = g_strdup(target);
    return true;
}

static gint cmp_str_ptr(gconstpointer a, gconstpointer b) {
    const char *sa = *(const char *const *)a;
    const char *sb = *(const char *const *)b;
    return g_strcmp0(sa, sb);
}

int profile_load_packs_dir(ProtocolProfile *p, const char *dir) {
    if (!p || !dir || !*dir || !g_file_test(dir, G_FILE_TEST_IS_DIR)) {
        return 0;
    }
    GDir *d = g_dir_open(dir, 0, NULL);
    if (!d) {
        return 0;
    }
    g_autoptr(GPtrArray) files = g_ptr_array_new_with_free_func(g_free);
    const char *entry;
    while ((entry = g_dir_read_name(d)) != NULL) {
        g_autofree char *full = g_build_filename(dir, entry, NULL);
        if (g_str_has_suffix(entry, ".ini") || g_str_has_suffix(entry, ".lua")) {
            g_ptr_array_add(files, g_steal_pointer(&full));
        } else if (g_file_test(full, G_FILE_TEST_IS_DIR)) {
            const char *const candidates[] = {"persona.lua", "persona.ini", "pack.lua", "pack.ini"};
            for (size_t ci = 0; ci < G_N_ELEMENTS(candidates); ci++) {
                g_autofree char *fp = g_build_filename(full, candidates[ci], NULL);
                if (g_file_test(fp, G_FILE_TEST_IS_REGULAR)) {
                    g_ptr_array_add(files, g_steal_pointer(&fp));
                    break;
                }
            }
        }
    }
    g_dir_close(d);
    g_ptr_array_sort(files, cmp_str_ptr);
    int loaded = 0;
    for (guint i = 0; i < files->len; i++) {
        if (profile_load_pack_file(p, files->pdata[i], NULL, 0)) {
            loaded++;
        }
    }
    return loaded;
}

void profile_load_default_packs(ProtocolProfile *p, const char *workspace_root) {
    if (!p) {
        return;
    }
    g_autofree char *global_dir = profile_packs_dir();
    profile_load_packs_dir(p, global_dir);
    g_autofree char *global_personas = profile_personas_dir();
    profile_load_packs_dir(p, global_personas);
    if (workspace_root && *workspace_root) {
        g_autofree char *ws_dir = profile_workspace_packs_dir(workspace_root);
        profile_load_packs_dir(p, ws_dir);
        g_autofree char *ws_personas = profile_workspace_personas_dir(workspace_root);
        profile_load_packs_dir(p, ws_personas);
    }
    if (p->active_mode && *p->active_mode &&
        g_ascii_strcasecmp(p->active_mode, "agent-coding") != 0 &&
        g_ascii_strcasecmp(p->active_mode, "chat") != 0 &&
        g_ascii_strcasecmp(p->active_mode, "custom") != 0) {
        PackInfo *ap = profile_find_pack(p, p->active_mode);
        if (ap && !ap->builtin && ap->is_persona) {
            profile_set_mode(p, ap->name);
        }
    }
}

static size_t pack_dl_cb(char *ptr, size_t size, size_t nmemb, void *ud) {
    GString *buf = ud;
    size_t n = size * nmemb;
    if (buf->len + n <= 2 * 1024 * 1024) {
        g_string_append_len(buf, ptr, (gssize)n);
    }
    return n;
}

static bool copy_dir_recursive(const char *src_dir, const char *dst_dir, char *err,
                               size_t err_size) {
    if (g_mkdir_with_parents(dst_dir, 0700) < 0) {
        if (err && err_size) {
            snprintf(err, err_size, "failed to create %s: %s", dst_dir, g_strerror(errno));
        }
        return false;
    }
    g_autoptr(GError) gerr = NULL;
    GDir *d = g_dir_open(src_dir, 0, &gerr);
    if (!d) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr ? gerr->message : "cannot open addon directory");
        }
        return false;
    }
    const char *fn;
    bool ok = true;
    while (ok && (fn = g_dir_read_name(d)) != NULL) {
        if (g_str_equal(fn, ".git")) {
            continue;
        }
        g_autofree char *sp = g_build_filename(src_dir, fn, NULL);
        g_autofree char *dp = g_build_filename(dst_dir, fn, NULL);
        if (g_file_test(sp, G_FILE_TEST_IS_DIR)) {
            ok = copy_dir_recursive(sp, dp, err, err_size);
        } else if (g_file_test(sp, G_FILE_TEST_IS_REGULAR)) {
            g_autofree char *data = NULL;
            gsize len = 0;
            g_autoptr(GError) ferr = NULL;
            if (!g_file_get_contents(sp, &data, &len, &ferr) ||
                !g_file_set_contents_full(dp, data, (gssize)len, G_FILE_SET_CONTENTS_CONSISTENT,
                                          0600, &ferr)) {
                if (err && err_size) {
                    snprintf(err, err_size, "%s", ferr ? ferr->message : "copy failed");
                }
                ok = false;
            }
        }
    }
    g_dir_close(d);
    return ok;
}

static char *sanitize_pack_filename(const char *raw_name, bool *is_lua_out) {
    g_autofree char *base = g_path_get_basename(raw_name ? raw_name : "addon.lua");
    bool is_lua = g_str_has_suffix(base, ".lua");
    bool is_ini = g_str_has_suffix(base, ".ini");
    if (!is_lua && !is_ini) {
        is_lua = true;
    }
    if (is_lua_out) {
        *is_lua_out = is_lua;
    }
    char *dot = strrchr(base, '.');
    if (dot) {
        *dot = '\0';
    }
    GString *slug = g_string_new(NULL);
    for (const char *c = base; *c && slug->len < 40; c++) {
        if (g_ascii_isalnum(*c) || *c == '_' || *c == '-') {
            g_string_append_c(slug, *c);
        } else if (slug->len > 0 && slug->str[slug->len - 1] != '-') {
            g_string_append_c(slug, '-');
        }
    }
    while (slug->len > 0 && !g_ascii_isalnum(slug->str[0])) {
        g_string_erase(slug, 0, 1);
    }
    if (!slug->len) {
        g_string_assign(slug, "addon");
    }
    g_string_append(slug, is_lua ? ".lua" : ".ini");
    return g_string_free(slug, false);
}

static bool install_content_internal(ProtocolProfile *p, const char *filename, const char *content,
                                     const char *workspace_root_or_null, bool force_persona,
                                     bool reject_persona, char **installed_name_out, char *err,
                                     size_t err_size) {
    if (!content || !*content) {
        if (err && err_size) {
            snprintf(err, err_size, "%s content is empty", force_persona ? "persona" : "pack");
        }
        return false;
    }
    bool is_lua = false;
    g_autofree char *safe_fn = sanitize_pack_filename(filename, &is_lua);

    // Validate in a scratch profile before installing permanently!
    g_autofree char *tmp_dir = g_dir_make_tmp("colo-pack-check-XXXXXX", NULL);
    if (!tmp_dir) {
        if (err && err_size) {
            snprintf(err, err_size, "failed to create temp validation dir");
        }
        return false;
    }
    g_autofree char *check_dir =
        force_persona ? g_build_filename(tmp_dir, "personas", NULL) : g_strdup(tmp_dir);
    if (force_persona && g_mkdir_with_parents(check_dir, 0700) < 0) {
        if (err && err_size) {
            snprintf(err, err_size, "failed to create temp personas dir");
        }
        g_rmdir(tmp_dir);
        return false;
    }
    g_autofree char *tmp_file = g_build_filename(check_dir, safe_fn, NULL);
    g_autoptr(GError) gerr = NULL;
    if (!g_file_set_contents(tmp_file, content, -1, &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr ? gerr->message : "write temp failed");
        }
        if (force_persona) {
            g_rmdir(check_dir);
        }
        g_rmdir(tmp_dir);
        return false;
    }

    ProtocolProfile *probe = profile_new_default();
    guint before_n = probe->packs->len;
    bool valid = profile_load_pack_file(probe, tmp_file, err, err_size);
    g_autofree char *pack_name = NULL;
    bool actually_persona = force_persona;
    if (valid && probe->packs->len > before_n) {
        PackInfo *added = probe->packs->pdata[probe->packs->len - 1];
        pack_name = g_strdup(added->name);
        actually_persona = added->is_persona;
    }
    profile_free(probe);
    g_unlink(tmp_file);
    if (force_persona) {
        g_rmdir(check_dir);
    }
    g_rmdir(tmp_dir);
    if (!valid || !pack_name) {
        if (err && err_size && !*err) {
            snprintf(err, err_size, "addon validation failed");
        }
        return false;
    }
    if (reject_persona && actually_persona) {
        if (err && err_size) {
            snprintf(err, err_size,
                     "manifest defines a persona (persona = true); save personas with "
                     "persona_save instead (personas are never activated live)");
        }
        return false;
    }
    if (force_persona && !actually_persona) {
        if (err && err_size) {
            snprintf(err, err_size,
                     "file explicitly sets persona = false; install it under Packs instead");
        }
        return false;
    }

    g_autofree char *dest_dir = NULL;
    if (actually_persona) {
        dest_dir = (workspace_root_or_null && *workspace_root_or_null)
                       ? profile_workspace_personas_dir(workspace_root_or_null)
                       : profile_personas_dir();
    } else {
        dest_dir = (workspace_root_or_null && *workspace_root_or_null)
                       ? profile_workspace_packs_dir(workspace_root_or_null)
                       : profile_packs_dir();
    }
    if (!dest_dir || g_mkdir_with_parents(dest_dir, 0700) < 0) {
        if (err && err_size) {
            snprintf(err, err_size, "failed to create destination dir: %s", g_strerror(errno));
        }
        return false;
    }

    g_autofree char *old_path = NULL;
    if (p) {
        PackInfo *prev = profile_find_pack(p, pack_name);
        if (prev && !prev->builtin && prev->source_path && *prev->source_path) {
            old_path = g_strdup(prev->source_path);
        }
    }

    g_autofree char *final_path =
        g_strdup_printf("%s%c%s.%s", dest_dir, G_DIR_SEPARATOR, pack_name, is_lua ? "lua" : "ini");
    if (!g_file_set_contents_full(final_path, content, -1, G_FILE_SET_CONTENTS_CONSISTENT, 0600,
                                  &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr ? gerr->message : "failed to save addon");
        }
        return false;
    }
    // If migrating between packs/ and personas/ or between .ini and .lua, clean up the old path.
    if (old_path && !g_str_equal(old_path, final_path) &&
        g_file_test(old_path, G_FILE_TEST_IS_REGULAR)) {
        g_unlink(old_path);
    }
    if (p) {
        if (!profile_load_pack_file(p, final_path, err, err_size)) {
            return false;
        }
        if (p->active_mode && *p->active_mode &&
            g_ascii_strcasecmp(p->active_mode, "agent-coding") != 0 &&
            g_ascii_strcasecmp(p->active_mode, "chat") != 0 &&
            g_ascii_strcasecmp(p->active_mode, "custom") != 0) {
            PackInfo *ap = profile_find_pack(p, p->active_mode);
            if (ap && !ap->builtin && ap->is_persona) {
                profile_set_mode(p, ap->name);
            }
        }
    }
    if (installed_name_out) {
        *installed_name_out = g_steal_pointer(&pack_name);
    }
    return true;
}

bool profile_install_pack_content(ProtocolProfile *p, const char *filename, const char *content,
                                  const char *workspace_root_or_null, char **installed_name_out,
                                  char *err, size_t err_size) {
    return install_content_internal(p, filename, content, workspace_root_or_null, false, false,
                                    installed_name_out, err, err_size);
}

bool profile_install_pack_only_content(ProtocolProfile *p, const char *filename, const char *content,
                                       const char *workspace_root_or_null,
                                       char **installed_name_out, char *err, size_t err_size) {
    return install_content_internal(p, filename, content, workspace_root_or_null, false, true,
                                    installed_name_out, err, err_size);
}

bool profile_install_persona_content(ProtocolProfile *p, const char *filename, const char *content,
                                     const char *workspace_root_or_null, char **installed_name_out,
                                     char *err, size_t err_size) {
    return install_content_internal(p, filename, content, workspace_root_or_null, true, false,
                                    installed_name_out, err, err_size);
}

static bool install_addon_internal(ProtocolProfile *p, const char *source_path_or_url,
                                   const char *workspace_root_or_null, bool force_persona,
                                   char **installed_name_out, char *err, size_t err_size) {
    if (!source_path_or_url || !*source_path_or_url) {
        if (err && err_size) {
            snprintf(err, err_size, "missing addon source path or URL");
        }
        return false;
    }
    g_autofree char *src = g_strdup(source_path_or_url);
    g_strstrip(src);
    if (src[0] == '~' && (src[1] == '/' || src[1] == '\\')) {
        const char *home = g_get_home_dir();
        if (home && *home) {
            char *exp = g_strconcat(home, src + 1, NULL);
            g_free(src);
            src = exp;
        }
    }

    // Remote URL download (.lua or .ini)
    if (g_str_has_prefix(src, "http://") || g_str_has_prefix(src, "https://")) {
        CURL *curl = curl_easy_init();
        if (!curl) {
            if (err && err_size) snprintf(err, err_size, "curl init failed");
            return false;
        }
        llm_configure_curl_ssl(curl);
        g_autoptr(GString) buf = g_string_new(NULL);
        curl_easy_setopt(curl, CURLOPT_URL, src);
        curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
        curl_easy_setopt(curl, CURLOPT_TIMEOUT, 20L);
        curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, pack_dl_cb);
        curl_easy_setopt(curl, CURLOPT_WRITEDATA, buf);
        CURLcode rc = curl_easy_perform(curl);
        long status = 0;
        curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
        curl_easy_cleanup(curl);
        if (rc != CURLE_OK || status < 200 || status >= 300) {
            if (err && err_size) {
                snprintf(err, err_size, "failed to download addon (HTTP %ld, %s)", status,
                         curl_easy_strerror(rc));
            }
            return false;
        }
        const char *slash = strrchr(src, '/');
        const char *fname = (slash && slash[1]) ? slash + 1 : "addon.lua";
        return install_content_internal(p, fname, buf->str, workspace_root_or_null, force_persona,
                                        false, installed_name_out, err, err_size);
    }

    // Local folder addon (must contain pack.lua/pack.ini/persona.lua/persona.ini)
    if (g_file_test(src, G_FILE_TEST_IS_DIR)) {
        ProtocolProfile *probe = profile_new_default();
        guint before_n = probe->packs->len;
        bool valid = profile_load_pack_file(probe, src, err, err_size);
        g_autofree char *pack_name = NULL;
        bool actually_persona = force_persona;
        if (valid && probe->packs->len > before_n) {
            PackInfo *added = probe->packs->pdata[probe->packs->len - 1];
            pack_name = g_strdup(added->name);
            actually_persona = force_persona || added->is_persona;
        }
        profile_free(probe);
        if (!valid || !pack_name) {
            return false;
        }
        g_autofree char *dest_base =
            actually_persona
                ? ((workspace_root_or_null && *workspace_root_or_null)
                       ? profile_workspace_personas_dir(workspace_root_or_null)
                       : profile_personas_dir())
                : ((workspace_root_or_null && *workspace_root_or_null)
                       ? profile_workspace_packs_dir(workspace_root_or_null)
                       : profile_packs_dir());
        g_autofree char *dest_dir = g_build_filename(dest_base, pack_name, NULL);
        if (!copy_dir_recursive(src, dest_dir, err, err_size)) {
            return false;
        }
        if (p && !profile_load_pack_file(p, dest_dir, err, err_size)) {
            return false;
        }
        if (installed_name_out) {
            *installed_name_out = g_steal_pointer(&pack_name);
        }
        return true;
    }

    // Local single file (.lua or .ini)
    if (!g_file_test(src, G_FILE_TEST_IS_REGULAR)) {
        if (err && err_size) {
            snprintf(err, err_size, "addon path not found: %s", src);
        }
        return false;
    }
    g_autofree char *content = NULL;
    g_autoptr(GError) gerr = NULL;
    if (!g_file_get_contents(src, &content, NULL, &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr ? gerr->message : "failed to read addon file");
        }
        return false;
    }
    return install_content_internal(p, src, content, workspace_root_or_null, force_persona, false,
                                    installed_name_out, err, err_size);
}

bool profile_install_pack_addon(ProtocolProfile *p, const char *source_path_or_url,
                                const char *workspace_root_or_null, char **installed_name_out,
                                char *err, size_t err_size) {
    return install_addon_internal(p, source_path_or_url, workspace_root_or_null, false,
                                  installed_name_out, err, err_size);
}

bool profile_install_persona_addon(ProtocolProfile *p, const char *source_path_or_url,
                                   const char *workspace_root_or_null, char **installed_name_out,
                                   char *err, size_t err_size) {
    return install_addon_internal(p, source_path_or_url, workspace_root_or_null, true,
                                  installed_name_out, err, err_size);
}

bool profile_load_file(ProtocolProfile *p, const char *path, char *err, size_t err_size) {
    g_autoptr(GKeyFile) kf = g_key_file_new();
    g_autoptr(GError) gerr = NULL;
    if (!g_key_file_load_from_file(kf, path, G_KEY_FILE_NONE, &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "%s", gerr->message);
        }
        return false;
    }
    if (g_key_file_has_group(kf, "profile")) {
        g_autofree char *mode = g_key_file_get_string(kf, "profile", "mode", NULL);
        if (mode && *mode) {
            profile_set_mode(p, mode);
        }
        g_autofree char *name = g_key_file_get_string(kf, "profile", "name", NULL);
        g_autofree char *role = g_key_file_get_string(kf, "profile", "role", NULL);
        profile_set_identity(p, name, role);
        g_autofree char *sprompt = g_key_file_get_string(kf, "profile", "system_prompt", NULL);
        bool rprompt = g_key_file_has_key(kf, "profile", "replace_prompt", NULL)
                           ? g_key_file_get_boolean(kf, "profile", "replace_prompt", NULL)
                           : p->replace_system_prompt;
        if (sprompt || g_key_file_has_key(kf, "profile", "replace_prompt", NULL)) {
            profile_set_system_prompt(p, sprompt, rprompt);
        }

        g_autofree char *packs = g_key_file_get_string(kf, "profile", "packs", NULL);
        if (packs) {
            bool ok = true;
            unsigned mask = profile_parse_pack_list(packs, &ok);
            if (!ok) {
                if (err && err_size) {
                    snprintf(err, err_size, "unknown pack in packs=%s", packs);
                }
                return false;
            }
            profile_set_packs(p, mask);
        }

        g_autofree char *thoughts = g_key_file_get_string(kf, "profile", "thoughts", NULL);
        if (thoughts) {
            if (g_str_equal(thoughts, "off")) {
                profile_set_thoughts(p, THOUGHTS_OFF);
            } else if (g_str_equal(thoughts, "optional")) {
                profile_set_thoughts(p, THOUGHTS_OPTIONAL);
            } else if (g_str_equal(thoughts, "required")) {
                profile_set_thoughts(p, THOUGHTS_REQUIRED);
            }
        }
        if (g_key_file_has_key(kf, "profile", "status", NULL)) {
            profile_set_status(p, g_key_file_get_boolean(kf, "profile", "status", NULL));
        }
        if (g_key_file_has_key(kf, "profile", "say", NULL)) {
            bool say_on = g_key_file_get_boolean(kf, "profile", "say", NULL);
            bool req = g_key_file_has_key(kf, "profile", "require_final_say", NULL)
                           ? g_key_file_get_boolean(kf, "profile", "require_final_say", NULL)
                           : say_on;
            profile_set_say(p, say_on, req);
        } else if (g_key_file_has_key(kf, "profile", "require_final_say", NULL)) {
            profile_set_say(p, p->enable_say,
                            g_key_file_get_boolean(kf, "profile", "require_final_say", NULL));
        }
        if (g_key_file_has_key(kf, "profile", "plan", NULL)) {
            profile_set_plan(p, g_key_file_get_boolean(kf, "profile", "plan", NULL));
        }
        if (g_key_file_has_key(kf, "profile", "todo", NULL)) {
            profile_set_todo(p, g_key_file_get_boolean(kf, "profile", "todo", NULL));
        }
        if (g_key_file_has_key(kf, "profile", "ask", NULL)) {
            profile_set_command_enabled(p, "ask",
                                        g_key_file_get_boolean(kf, "profile", "ask", NULL));
        }
        if (g_key_file_has_key(kf, "profile", "scratch", NULL)) {
            p->enable_scratch = g_key_file_get_boolean(kf, "profile", "scratch", NULL);
        }
        g_autofree char *vision = g_key_file_get_string(kf, "profile", "vision", NULL);
        if (vision) {
            if (g_str_equal(vision, "native")) {
                profile_set_vision(p, VISION_NATIVE);
            } else if (g_str_equal(vision, "proxy")) {
                profile_set_vision(p, VISION_PROXY);
            } else if (g_str_equal(vision, "none")) {
                profile_set_vision(p, VISION_NONE);
            }
        }
        g_autofree char *pm = g_key_file_get_string(kf, "profile", "parse", NULL);
        if (pm) {
            p->parse_mode = g_str_equal(pm, "strict") ? PARSE_STRICT : PARSE_LENIENT;
        }
        g_autofree char *disable = g_key_file_get_string(kf, "profile", "disable", NULL);
        if (disable) {
            g_auto(GStrv) parts = g_strsplit(disable, ",", -1);
            for (char **it = parts; *it; it++) {
                char *s = g_strstrip(*it);
                if (*s) {
                    profile_set_command_enabled(p, s, false);
                }
            }
        }
        g_autofree char *enable = g_key_file_get_string(kf, "profile", "enable", NULL);
        if (enable) {
            g_auto(GStrv) parts = g_strsplit(enable, ",", -1);
            for (char **it = parts; *it; it++) {
                char *s = g_strstrip(*it);
                if (*s) {
                    profile_set_command_enabled(p, s, true);
                }
            }
        }
    }
    // Custom packs declared inline: [pack.<name>]
    g_auto(GStrv) groups = g_key_file_get_groups(kf, NULL);
    for (char **g = groups; groups && *g; g++) {
        if (!g_str_has_prefix(*g, "pack.")) {
            continue;
        }
        const char *pname = *g + strlen("pack.");
        if (!*pname || !profile_valid_slug(pname)) {
            continue;
        }
        g_autofree char *desc = g_key_file_get_string(kf, *g, "description", NULL);
        g_autofree char *instr = g_key_file_get_string(kf, *g, "instructions", NULL);
        bool en = g_key_file_has_key(kf, *g, "enabled", NULL)
                      ? g_key_file_get_boolean(kf, *g, "enabled", NULL)
                      : true;
        profile_upsert_custom_pack(p, pname, desc ? desc : "", instr ? instr : "", en, NULL);
    }
    // Custom commands: [command.<name>]
    for (char **g = groups; groups && *g; g++) {
        if (!g_str_has_prefix(*g, "command.")) {
            continue;
        }
        const char *cname = *g + strlen("command.");
        if (!*cname) {
            continue;
        }
        g_autofree char *cpack = g_key_file_get_string(kf, *g, "pack", NULL);
        const char *pname = (cpack && *cpack) ? cpack : "custom";
        PackInfo *pk = profile_find_pack(p, pname);
        bool pen = pk ? pk->enabled : true;
        parse_command_group(kf, *g, cname, p, pname, pen);
    }
    return true;
}
