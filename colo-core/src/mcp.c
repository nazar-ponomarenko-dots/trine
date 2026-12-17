#include "mcp.h"
#include "llm.h"
#include "profile.h"
#include "tools.h"
#include <curl/curl.h>
#include <errno.h>
#include <glib/gstdio.h>
#include <json-glib/json-glib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#else
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>
#endif

#ifndef COLOSSEUM_VERSION
#define COLOSSEUM_VERSION "1.5.0"
#endif

#define MCP_PROTO_VERSION "2025-03-26"
#define MCP_CALL_TIMEOUT_MS 30000

typedef struct {
    McpServerInfo cfg;
    GMutex io_lock;
    int next_id;
    bool initialized;
    char *http_session_id;
    char *last_error;
    int tool_count;
#ifdef _WIN32
    HANDLE proc;
    HANDLE h_stdin_w;
    HANDLE h_stdout_r;
#else
    pid_t pid;
    int fd_stdin_w;
    int fd_stdout_r;
#endif
    GString *read_buf;
} McpServerEntry;

static GMutex g_mcp_lock;
static GPtrArray *g_mcp_servers = NULL; // McpServerEntry*
static char *g_mcp_cfg_base = NULL;
static char *g_mcp_ws_root = NULL;
static bool g_mcp_loaded = false;

static const char *mcp_config_base(void) {
    const char *xdg = g_getenv("XDG_CONFIG_HOME");
    return (xdg && *xdg) ? xdg : g_get_user_config_dir();
}

char *mcp_user_config_path(void) {
    return g_build_filename(mcp_config_base(), "colosseum", "mcp.json", NULL);
}

char *mcp_workspace_config_path(const char *workspace_root) {
    if (!workspace_root || !*workspace_root) {
        return NULL;
    }
    return g_build_filename(workspace_root, ".colosseum", "mcp.json", NULL);
}

static void mcp_server_info_clear(McpServerInfo *s) {
    if (!s) {
        return;
    }
    g_clear_pointer(&s->name, g_free);
    g_clear_pointer(&s->description, g_free);
    g_clear_pointer(&s->command, g_free);
    g_clear_pointer(&s->args, g_ptr_array_unref);
    g_clear_pointer(&s->env, g_hash_table_unref);
    g_clear_pointer(&s->url, g_free);
    g_clear_pointer(&s->headers, g_hash_table_unref);
    g_clear_pointer(&s->source_path, g_free);
    g_clear_pointer(&s->last_error, g_free);
}

void mcp_server_info_free(gpointer data) {
    McpServerInfo *s = data;
    if (!s) {
        return;
    }
    mcp_server_info_clear(s);
    g_free(s);
}

static void mcp_info_copy(McpServerInfo *dst, const McpServerInfo *src) {
    memset(dst, 0, sizeof *dst);
    dst->name = g_strdup(src->name ? src->name : "");
    dst->description = g_strdup(src->description ? src->description : "");
    dst->transport = src->transport;
    dst->command = g_strdup(src->command ? src->command : "");
    dst->args = g_ptr_array_new_with_free_func(g_free);
    for (guint i = 0; src->args && i < src->args->len; i++) {
        g_ptr_array_add(dst->args, g_strdup(src->args->pdata[i]));
    }
    dst->env = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);
    if (src->env) {
        GHashTableIter it;
        gpointer k, v;
        g_hash_table_iter_init(&it, src->env);
        while (g_hash_table_iter_next(&it, &k, &v)) {
            g_hash_table_replace(dst->env, g_strdup(k), g_strdup(v));
        }
    }
    dst->url = g_strdup(src->url ? src->url : "");
    dst->headers = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);
    if (src->headers) {
        GHashTableIter it;
        gpointer k, v;
        g_hash_table_iter_init(&it, src->headers);
        while (g_hash_table_iter_next(&it, &k, &v)) {
            g_hash_table_replace(dst->headers, g_strdup(k), g_strdup(v));
        }
    }
    dst->enabled = src->enabled;
    dst->from_workspace = src->from_workspace;
    dst->source_path = g_strdup(src->source_path ? src->source_path : "");
    dst->connected = src->connected;
    dst->tool_count = src->tool_count;
    dst->last_error = g_strdup(src->last_error ? src->last_error : "");
}

static void stdio_close_locked(McpServerEntry *ent) {
    if (!ent) {
        return;
    }
#ifdef _WIN32
    if (ent->h_stdin_w) {
        CloseHandle(ent->h_stdin_w);
        ent->h_stdin_w = NULL;
    }
    if (ent->h_stdout_r) {
        CloseHandle(ent->h_stdout_r);
        ent->h_stdout_r = NULL;
    }
    if (ent->proc) {
        if (WaitForSingleObject(ent->proc, 250) == WAIT_TIMEOUT) {
            TerminateProcess(ent->proc, 1);
            WaitForSingleObject(ent->proc, 500);
        }
        CloseHandle(ent->proc);
        ent->proc = NULL;
    }
#else
    if (ent->fd_stdin_w >= 0) {
        close(ent->fd_stdin_w);
        ent->fd_stdin_w = -1;
    }
    if (ent->fd_stdout_r >= 0) {
        close(ent->fd_stdout_r);
        ent->fd_stdout_r = -1;
    }
    if (ent->pid > 0) {
        kill(ent->pid, SIGTERM);
        int st = 0;
        for (int i = 0; i < 10; i++) {
            if (waitpid(ent->pid, &st, WNOHANG) != 0) {
                ent->pid = -1;
                break;
            }
            g_usleep(25000);
        }
        if (ent->pid > 0) {
            kill(ent->pid, SIGKILL);
            waitpid(ent->pid, &st, 0);
            ent->pid = -1;
        }
    }
#endif
    ent->initialized = false;
    if (ent->read_buf) {
        g_string_set_size(ent->read_buf, 0);
    }
}

static void mcp_entry_free(gpointer data) {
    McpServerEntry *ent = data;
    if (!ent) {
        return;
    }
    g_mutex_lock(&ent->io_lock);
    stdio_close_locked(ent);
    g_clear_pointer(&ent->http_session_id, g_free);
    g_clear_pointer(&ent->last_error, g_free);
    if (ent->read_buf) {
        g_string_free(ent->read_buf, TRUE);
    }
    g_mutex_unlock(&ent->io_lock);
    g_mutex_clear(&ent->io_lock);
    mcp_server_info_clear(&ent->cfg);
    g_free(ent);
}

static McpServerEntry *mcp_entry_new(const McpServerInfo *cfg) {
    McpServerEntry *ent = g_new0(McpServerEntry, 1);
    mcp_info_copy(&ent->cfg, cfg);
    g_mutex_init(&ent->io_lock);
    ent->next_id = 1;
    ent->read_buf = g_string_new(NULL);
#ifndef _WIN32
    ent->pid = -1;
    ent->fd_stdin_w = -1;
    ent->fd_stdout_r = -1;
#endif
    return ent;
}

// ---------- JSON Config Parsing & Saving ----------

static const char *jstr_opt(JsonObject *obj, const char *key) {
    if (!obj || !json_object_has_member(obj, key) || json_object_get_null_member(obj, key)) {
        return NULL;
    }
    JsonNode *n = json_object_get_member(obj, key);
    return JSON_NODE_HOLDS_VALUE(n) ? json_object_get_string_member(obj, key) : NULL;
}

static bool jbool_opt(JsonObject *obj, const char *key, bool def) {
    if (!obj || !json_object_has_member(obj, key) || json_object_get_null_member(obj, key)) {
        return def;
    }
    JsonNode *n = json_object_get_member(obj, key);
    return JSON_NODE_HOLDS_VALUE(n) ? json_object_get_boolean_member(obj, key) : def;
}

static bool parse_server_obj(const char *name, JsonObject *obj, bool from_workspace,
                             const char *source_path, McpServerInfo *out) {
    if (!name || !profile_valid_slug(name) || !obj) {
        return false;
    }
    memset(out, 0, sizeof *out);
    out->name = g_strdup(name);
    const char *desc = jstr_opt(obj, "description");
    out->description = g_strdup(desc ? desc : "");
    out->enabled = jbool_opt(obj, "enabled", true);
    if (json_object_has_member(obj, "disabled") && jbool_opt(obj, "disabled", false)) {
        out->enabled = false;
    }
    out->from_workspace = from_workspace;
    out->source_path = g_strdup(source_path ? source_path : "");
    out->args = g_ptr_array_new_with_free_func(g_free);
    out->env = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);
    out->headers = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);

    const char *url = jstr_opt(obj, "url");
    if (!url) {
        url = jstr_opt(obj, "serverUrl");
    }
    const char *cmd = jstr_opt(obj, "command");
    const char *type = jstr_opt(obj, "type");
    if (!type) {
        type = jstr_opt(obj, "transport");
    }

    if ((url && *url) || (type && (g_ascii_strcasecmp(type, "http") == 0 ||
                                   g_ascii_strcasecmp(type, "streamable-http") == 0 ||
                                   g_ascii_strcasecmp(type, "sse") == 0))) {
        out->transport = MCP_TRANSPORT_HTTP;
        out->url = g_strdup(url ? url : "");
        out->command = g_strdup("");
        if (!*out->url) {
            mcp_server_info_clear(out);
            return false;
        }
    } else if (cmd && *cmd) {
        out->transport = MCP_TRANSPORT_STDIO;
        out->command = g_strdup(cmd);
        out->url = g_strdup("");
    } else {
        mcp_server_info_clear(out);
        return false;
    }

    if (json_object_has_member(obj, "args") && !json_object_get_null_member(obj, "args")) {
        JsonNode *an = json_object_get_member(obj, "args");
        if (JSON_NODE_HOLDS_ARRAY(an)) {
            JsonArray *arr = json_node_get_array(an);
            guint n = json_array_get_length(arr);
            for (guint i = 0; i < n; i++) {
                const char *a = json_array_get_string_element(arr, i);
                if (a) {
                    g_ptr_array_add(out->args, g_strdup(a));
                }
            }
        }
    }
    if (json_object_has_member(obj, "env") && !json_object_get_null_member(obj, "env")) {
        JsonNode *en = json_object_get_member(obj, "env");
        if (JSON_NODE_HOLDS_OBJECT(en)) {
            JsonObject *eo = json_node_get_object(en);
            GList *keys = json_object_get_members(eo);
            for (GList *it = keys; it; it = it->next) {
                const char *k = it->data;
                const char *v = jstr_opt(eo, k);
                if (k && v) {
                    g_hash_table_replace(out->env, g_strdup(k), g_strdup(v));
                }
            }
            g_list_free(keys);
        }
    }
    if (json_object_has_member(obj, "headers") && !json_object_get_null_member(obj, "headers")) {
        JsonNode *hn = json_object_get_member(obj, "headers");
        if (JSON_NODE_HOLDS_OBJECT(hn)) {
            JsonObject *ho = json_node_get_object(hn);
            GList *keys = json_object_get_members(ho);
            for (GList *it = keys; it; it = it->next) {
                const char *k = it->data;
                const char *v = jstr_opt(ho, k);
                if (k && v) {
                    g_hash_table_replace(out->headers, g_strdup(k), g_strdup(v));
                }
            }
            g_list_free(keys);
        }
    }
    return true;
}

static void upsert_entry_locked(const McpServerInfo *info) {
    for (guint i = 0; i < g_mcp_servers->len; i++) {
        McpServerEntry *cur = g_mcp_servers->pdata[i];
        if (g_ascii_strcasecmp(cur->cfg.name, info->name) == 0) {
            mcp_entry_free(cur);
            g_mcp_servers->pdata[i] = mcp_entry_new(info);
            return;
        }
    }
    g_ptr_array_add(g_mcp_servers, mcp_entry_new(info));
}

static void load_mcp_file_locked(const char *path, bool from_workspace) {
    if (!path || !*path || !g_file_test(path, G_FILE_TEST_IS_REGULAR)) {
        return;
    }
    g_autofree char *raw = NULL;
    if (!g_file_get_contents(path, &raw, NULL, NULL) || !raw) {
        return;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!json_parser_load_from_data(parser, raw, -1, NULL)) {
        return;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        return;
    }
    JsonObject *obj = json_node_get_object(root);
    JsonObject *map = obj;
    if (json_object_has_member(obj, "mcpServers") &&
        JSON_NODE_HOLDS_OBJECT(json_object_get_member(obj, "mcpServers"))) {
        map = json_object_get_object_member(obj, "mcpServers");
    } else if (json_object_has_member(obj, "servers") &&
               JSON_NODE_HOLDS_OBJECT(json_object_get_member(obj, "servers"))) {
        map = json_object_get_object_member(obj, "servers");
    }
    GList *keys = json_object_get_members(map);
    for (GList *it = keys; it; it = it->next) {
        const char *name = it->data;
        JsonNode *sn = json_object_get_member(map, name);
        if (!sn || !JSON_NODE_HOLDS_OBJECT(sn)) {
            continue;
        }
        McpServerInfo info;
        if (parse_server_obj(name, json_node_get_object(sn), from_workspace, path, &info)) {
            upsert_entry_locked(&info);
            mcp_server_info_clear(&info);
        }
    }
    g_list_free(keys);
}

static void reload_locked(const char *workspace_root) {
    if (!g_mcp_servers) {
        g_mcp_servers = g_ptr_array_new_with_free_func(mcp_entry_free);
    } else {
        g_ptr_array_set_size(g_mcp_servers, 0);
    }
    g_free(g_mcp_cfg_base);
    g_mcp_cfg_base = g_strdup(mcp_config_base());
    if (workspace_root) {
        g_free(g_mcp_ws_root);
        g_mcp_ws_root = g_strdup(workspace_root);
    }
    g_autofree char *upath = g_build_filename(g_mcp_cfg_base, "colosseum", "mcp.json", NULL);
    load_mcp_file_locked(upath, false);
    if (g_mcp_ws_root && *g_mcp_ws_root) {
        g_autofree char *wpath =
            g_build_filename(g_mcp_ws_root, ".colosseum", "mcp.json", NULL);
        load_mcp_file_locked(wpath, true);
    }
    g_mcp_loaded = true;
}

static void ensure_loaded_locked(void) {
    const char *cur = mcp_config_base();
    if (!g_mcp_loaded || !g_mcp_cfg_base || !g_str_equal(g_mcp_cfg_base, cur)) {
        reload_locked(NULL);
    }
}

static bool save_scope_file(const char *path, bool workspace_scope, const McpServerInfo *upsert,
                            const char *remove_name, char *err, size_t err_size) {
    g_autoptr(GPtrArray) items = g_ptr_array_new_with_free_func(mcp_server_info_free);

    // Read existing servers in this file so we preserve them cleanly.
    if (g_file_test(path, G_FILE_TEST_IS_REGULAR)) {
        g_autofree char *raw = NULL;
        if (g_file_get_contents(path, &raw, NULL, NULL) && raw) {
            g_autoptr(JsonParser) parser = json_parser_new();
            if (json_parser_load_from_data(parser, raw, -1, NULL)) {
                JsonNode *root = json_parser_get_root(parser);
                if (root && JSON_NODE_HOLDS_OBJECT(root)) {
                    JsonObject *obj = json_node_get_object(root);
                    JsonObject *map =
                        (json_object_has_member(obj, "mcpServers") &&
                         JSON_NODE_HOLDS_OBJECT(json_object_get_member(obj, "mcpServers")))
                            ? json_object_get_object_member(obj, "mcpServers")
                            : obj;
                    GList *keys = json_object_get_members(map);
                    for (GList *it = keys; it; it = it->next) {
                        const char *k = it->data;
                        if (remove_name && g_ascii_strcasecmp(k, remove_name) == 0) {
                            continue;
                        }
                        if (upsert && g_ascii_strcasecmp(k, upsert->name) == 0) {
                            continue;
                        }
                        JsonNode *sn = json_object_get_member(map, k);
                        if (sn && JSON_NODE_HOLDS_OBJECT(sn)) {
                            McpServerInfo *copy = g_new0(McpServerInfo, 1);
                            if (parse_server_obj(k, json_node_get_object(sn), workspace_scope, path,
                                                 copy)) {
                                g_ptr_array_add(items, copy);
                            } else {
                                g_free(copy);
                            }
                        }
                    }
                    g_list_free(keys);
                }
            }
        }
    }

    if (upsert) {
        McpServerInfo *copy = g_new0(McpServerInfo, 1);
        mcp_info_copy(copy, upsert);
        g_ptr_array_add(items, copy);
    }

    g_autofree char *dir = g_path_get_dirname(path);
    if (g_mkdir_with_parents(dir, 0700) < 0) {
        if (err && err_size) {
            snprintf(err, err_size, "Failed to create directory: %s", g_strerror(errno));
        }
        return false;
    }

    g_autoptr(JsonBuilder) b = json_builder_new();
    json_builder_begin_object(b);
    json_builder_set_member_name(b, "mcpServers");
    json_builder_begin_object(b);
    for (guint i = 0; i < items->len; i++) {
        const McpServerInfo *s = items->pdata[i];
        json_builder_set_member_name(b, s->name);
        json_builder_begin_object(b);
        json_builder_set_member_name(b, "transport");
        json_builder_add_string_value(b, s->transport == MCP_TRANSPORT_HTTP ? "http" : "stdio");
        if (s->description && *s->description) {
            json_builder_set_member_name(b, "description");
            json_builder_add_string_value(b, s->description);
        }
        json_builder_set_member_name(b, "enabled");
        json_builder_add_boolean_value(b, s->enabled);
        if (s->transport == MCP_TRANSPORT_HTTP) {
            json_builder_set_member_name(b, "url");
            json_builder_add_string_value(b, s->url ? s->url : "");
            if (s->headers && g_hash_table_size(s->headers) > 0) {
                json_builder_set_member_name(b, "headers");
                json_builder_begin_object(b);
                GHashTableIter it;
                gpointer k, v;
                g_hash_table_iter_init(&it, s->headers);
                while (g_hash_table_iter_next(&it, &k, &v)) {
                    json_builder_set_member_name(b, k);
                    json_builder_add_string_value(b, v);
                }
                json_builder_end_object(b);
            }
        } else {
            json_builder_set_member_name(b, "command");
            json_builder_add_string_value(b, s->command ? s->command : "");
            if (s->args && s->args->len > 0) {
                json_builder_set_member_name(b, "args");
                json_builder_begin_array(b);
                for (guint j = 0; j < s->args->len; j++) {
                    json_builder_add_string_value(b, s->args->pdata[j]);
                }
                json_builder_end_array(b);
            }
            if (s->env && g_hash_table_size(s->env) > 0) {
                json_builder_set_member_name(b, "env");
                json_builder_begin_object(b);
                GHashTableIter it;
                gpointer k, v;
                g_hash_table_iter_init(&it, s->env);
                while (g_hash_table_iter_next(&it, &k, &v)) {
                    json_builder_set_member_name(b, k);
                    json_builder_add_string_value(b, v);
                }
                json_builder_end_object(b);
            }
        }
        json_builder_end_object(b);
    }
    json_builder_end_object(b);
    json_builder_end_object(b);

    g_autoptr(JsonGenerator) gen = json_generator_new();
    json_generator_set_pretty(gen, TRUE);
    g_autoptr(JsonNode) root = json_builder_get_root(b);
    json_generator_set_root(gen, root);
    g_autofree char *out_js = json_generator_to_data(gen, NULL);

    g_autoptr(GError) gerr = NULL;
    if (!g_file_set_contents_full(path, out_js, -1, G_FILE_SET_CONTENTS_CONSISTENT, 0600, &gerr)) {
        if (err && err_size) {
            g_strlcpy(err, gerr ? gerr->message : "Failed to save mcp.json", err_size);
        }
        return false;
    }
    return true;
}

int mcp_reload(const char *workspace_root) {
    g_mutex_lock(&g_mcp_lock);
    reload_locked(workspace_root);
    int n = g_mcp_servers ? (int)g_mcp_servers->len : 0;
    g_mutex_unlock(&g_mcp_lock);
    return n;
}

GPtrArray *mcp_snapshot_servers(void) {
    GPtrArray *out = g_ptr_array_new_with_free_func(mcp_server_info_free);
    g_mutex_lock(&g_mcp_lock);
    ensure_loaded_locked();
    for (guint i = 0; g_mcp_servers && i < g_mcp_servers->len; i++) {
        McpServerEntry *ent = g_mcp_servers->pdata[i];
        McpServerInfo *copy = g_new0(McpServerInfo, 1);
        mcp_info_copy(copy, &ent->cfg);
        copy->connected = ent->initialized;
        copy->tool_count = ent->tool_count;
        g_free(copy->last_error);
        copy->last_error = g_strdup(ent->last_error ? ent->last_error : "");
        g_ptr_array_add(out, copy);
    }
    g_mutex_unlock(&g_mcp_lock);
    return out;
}

bool mcp_upsert_server(const McpServerInfo *cfg, const char *workspace_root_or_null, char *err,
                       size_t err_size) {
    if (!cfg || !cfg->name || !profile_valid_slug(cfg->name)) {
        if (err && err_size) {
            g_strlcpy(err, "Server name must start with alphanumeric and use [a-zA-Z0-9_-]",
                      err_size);
        }
        return false;
    }
    if (cfg->transport == MCP_TRANSPORT_HTTP) {
        if (!cfg->url || !*cfg->url) {
            if (err && err_size) {
                g_strlcpy(err, "HTTP MCP server requires a URL", err_size);
            }
            return false;
        }
    } else if (!cfg->command || !*cfg->command) {
        if (err && err_size) {
            g_strlcpy(err, "Stdio MCP server requires a command", err_size);
        }
        return false;
    }
    bool ws = workspace_root_or_null && *workspace_root_or_null;
    g_autofree char *path =
        ws ? mcp_workspace_config_path(workspace_root_or_null) : mcp_user_config_path();
    if (!save_scope_file(path, ws, cfg, NULL, err, err_size)) {
        return false;
    }
    mcp_reload(ws ? workspace_root_or_null : NULL);
    return true;
}

bool mcp_set_enabled(const char *name, bool enabled, char *err, size_t err_size) {
    if (!name || !*name) {
        if (err && err_size) {
            g_strlcpy(err, "Server name required", err_size);
        }
        return false;
    }
    McpServerInfo copy = {0};
    bool found = false;
    g_mutex_lock(&g_mcp_lock);
    ensure_loaded_locked();
    for (guint i = 0; g_mcp_servers && i < g_mcp_servers->len; i++) {
        McpServerEntry *ent = g_mcp_servers->pdata[i];
        if (g_ascii_strcasecmp(ent->cfg.name, name) == 0) {
            mcp_info_copy(&copy, &ent->cfg);
            found = true;
            break;
        }
    }
    g_mutex_unlock(&g_mcp_lock);
    if (!found) {
        if (err && err_size) {
            snprintf(err, err_size, "MCP server '%s' not found", name);
        }
        return false;
    }
    copy.enabled = enabled;
    g_autofree char *path =
        (copy.source_path && *copy.source_path) ? g_strdup(copy.source_path) : mcp_user_config_path();
    bool ok = save_scope_file(path, copy.from_workspace, &copy, NULL, err, err_size);
    mcp_server_info_clear(&copy);
    if (ok) {
        mcp_reload(NULL);
    }
    return ok;
}

bool mcp_delete_server(const char *name, char *err, size_t err_size) {
    if (!name || !*name) {
        if (err && err_size) {
            g_strlcpy(err, "Server name required", err_size);
        }
        return false;
    }
    g_autofree char *path = NULL;
    bool from_ws = false;
    g_mutex_lock(&g_mcp_lock);
    ensure_loaded_locked();
    for (guint i = 0; g_mcp_servers && i < g_mcp_servers->len; i++) {
        McpServerEntry *ent = g_mcp_servers->pdata[i];
        if (g_ascii_strcasecmp(ent->cfg.name, name) == 0) {
            path = g_strdup(ent->cfg.source_path);
            from_ws = ent->cfg.from_workspace;
            break;
        }
    }
    g_mutex_unlock(&g_mcp_lock);
    if (!path || !*path) {
        if (err && err_size) {
            snprintf(err, err_size, "MCP server '%s' not found", name);
        }
        return false;
    }
    if (!save_scope_file(path, from_ws, NULL, name, err, err_size)) {
        return false;
    }
    mcp_reload(NULL);
    return true;
}

int mcp_import_json(const char *json_text, const char *workspace_root_or_null, char *err,
                    size_t err_size) {
    if (!json_text || !*json_text) {
        if (err && err_size) {
            g_strlcpy(err, "Empty JSON input", err_size);
        }
        return -1;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    g_autoptr(GError) gerr = NULL;
    if (!json_parser_load_from_data(parser, json_text, -1, &gerr)) {
        if (err && err_size) {
            snprintf(err, err_size, "Invalid JSON: %s", gerr ? gerr->message : "parse error");
        }
        return -1;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        if (err && err_size) {
            g_strlcpy(err, "JSON root must be an object", err_size);
        }
        return -1;
    }
    JsonObject *obj = json_node_get_object(root);
    JsonObject *map = obj;
    if (json_object_has_member(obj, "mcpServers") &&
        JSON_NODE_HOLDS_OBJECT(json_object_get_member(obj, "mcpServers"))) {
        map = json_object_get_object_member(obj, "mcpServers");
    } else if (json_object_has_member(obj, "servers") &&
               JSON_NODE_HOLDS_OBJECT(json_object_get_member(obj, "servers"))) {
        map = json_object_get_object_member(obj, "servers");
    }
    bool ws = workspace_root_or_null && *workspace_root_or_null;
    g_autofree char *path =
        ws ? mcp_workspace_config_path(workspace_root_or_null) : mcp_user_config_path();
    int count = 0;
    GList *keys = json_object_get_members(map);
    for (GList *it = keys; it; it = it->next) {
        const char *name = it->data;
        JsonNode *sn = json_object_get_member(map, name);
        if (!sn || !JSON_NODE_HOLDS_OBJECT(sn)) {
            continue;
        }
        McpServerInfo info;
        if (parse_server_obj(name, json_node_get_object(sn), ws, path, &info)) {
            if (save_scope_file(path, ws, &info, NULL, err, err_size)) {
                count++;
            }
            mcp_server_info_clear(&info);
        }
    }
    g_list_free(keys);
    if (count == 0) {
        if (err && err_size && !*err) {
            g_strlcpy(err, "No valid MCP server definitions found in JSON", err_size);
        }
        return -1;
    }
    mcp_reload(ws ? workspace_root_or_null : NULL);
    return count;
}

void mcp_shutdown_all(void) {
    g_mutex_lock(&g_mcp_lock);
    if (g_mcp_servers) {
        g_ptr_array_set_size(g_mcp_servers, 0);
    }
    g_mutex_unlock(&g_mcp_lock);
}

char *mcp_prompt_summary(void) {
    g_autoptr(GPtrArray) list = mcp_snapshot_servers();
    if (!list || !list->len) {
        return NULL;
    }
    g_autoptr(GString) g = g_string_new(NULL);
    int n = 0;
    for (guint i = 0; i < list->len; i++) {
        const McpServerInfo *s = list->pdata[i];
        if (!s->enabled) {
            continue;
        }
        if (n > 0) {
            g_string_append(g, ", ");
        }
        g_string_append_printf(g, "`%s` (%s%s%s)", s->name,
                               s->transport == MCP_TRANSPORT_HTTP ? "http" : "stdio",
                               (s->description && *s->description) ? ": " : "",
                               (s->description && *s->description) ? s->description : "");
        n++;
    }
    if (n == 0) {
        return NULL;
    }
    return g_strdup_printf(
        "Configured MCP servers: %s. Inspect a server's tools with `&mcp tools <server>` before "
        "invoking `&mcp call <server> <tool>` (JSON arguments in body).",
        g->str);
}

// ---------- JSON-RPC 2.0 Transport Layer (stdio & Streamable HTTP) ----------

static char *build_jsonrpc_frame(int id, const char *method, const char *params_json,
                                 bool notification) {
    const char *p = (params_json && *params_json) ? params_json : "{}";
    if (notification) {
        return g_strdup_printf("{\"jsonrpc\":\"2.0\",\"method\":\"%s\",\"params\":%s}", method, p);
    }
    return g_strdup_printf("{\"jsonrpc\":\"2.0\",\"id\":%d,\"method\":\"%s\",\"params\":%s}", id,
                           method, p);
}

#ifdef _WIN32
static void append_win_arg(GString *cmd, const char *arg) {
    if (cmd->len > 0) {
        g_string_append_c(cmd, ' ');
    }
    bool need_q = !*arg || strpbrk(arg, " \t\n\v\"") != NULL;
    if (!need_q) {
        g_string_append(cmd, arg);
        return;
    }
    g_string_append_c(cmd, '"');
    for (const char *p = arg; *p; p++) {
        int bs = 0;
        while (*p == '\\') {
            bs++;
            p++;
        }
        if (!*p) {
            for (int i = 0; i < bs * 2; i++) g_string_append_c(cmd, '\\');
            break;
        } else if (*p == '"') {
            for (int i = 0; i < bs * 2 + 1; i++) g_string_append_c(cmd, '\\');
            g_string_append_c(cmd, '"');
        } else {
            for (int i = 0; i < bs; i++) g_string_append_c(cmd, '\\');
            g_string_append_c(cmd, *p);
        }
    }
    g_string_append_c(cmd, '"');
}

static wchar_t *build_win_env_block(GHashTable *extra_env) {
    if (!extra_env || g_hash_table_size(extra_env) == 0) {
        return NULL;
    }
    g_autoptr(GHashTable) merged = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);
    g_auto(GStrv) cur = g_get_environ();
    for (char **e = cur; cur && *e; e++) {
        const char *eq = strchr(*e, '=');
        if (eq && eq > *e) {
            g_hash_table_replace(merged, g_strndup(*e, (size_t)(eq - *e)), g_strdup(eq + 1));
        }
    }
    GHashTableIter it;
    gpointer k, v;
    g_hash_table_iter_init(&it, extra_env);
    while (g_hash_table_iter_next(&it, &k, &v)) {
        g_hash_table_replace(merged, g_strdup(k), g_strdup(v));
    }
    GArray *wbuf = g_array_new(FALSE, FALSE, sizeof(wchar_t));
    g_hash_table_iter_init(&it, merged);
    while (g_hash_table_iter_next(&it, &k, &v)) {
        g_autofree char *pair = g_strdup_printf("%s=%s", (const char *)k, (const char *)v);
        int wlen = MultiByteToWideChar(CP_UTF8, 0, pair, -1, NULL, 0);
        if (wlen > 0) {
            guint old_len = wbuf->len;
            g_array_set_size(wbuf, old_len + (guint)wlen);
            MultiByteToWideChar(CP_UTF8, 0, pair, -1,
                                &g_array_index(wbuf, wchar_t, old_len), wlen);
        }
    }
    wchar_t z = 0;
    g_array_append_val(wbuf, z);
    return (wchar_t *)(void *)g_array_free(wbuf, FALSE);
}

static bool stdio_spawn_locked(McpServerEntry *ent, const char *root_path, char **err_out) {
    if (ent->proc) {
        DWORD code = 0;
        if (GetExitCodeProcess(ent->proc, &code) && code == STILL_ACTIVE) {
            return true;
        }
        stdio_close_locked(ent);
    }

    SECURITY_ATTRIBUTES sa = {.nLength = sizeof sa, .bInheritHandle = TRUE};
    HANDLE in_r = NULL, in_w = NULL, out_r = NULL, out_w = NULL, err_nul = NULL;
    if (!CreatePipe(&in_r, &in_w, &sa, 0) || !CreatePipe(&out_r, &out_w, &sa, 0)) {
        if (in_r) CloseHandle(in_r);
        if (in_w) CloseHandle(in_w);
        if (out_r) CloseHandle(out_r);
        if (out_w) CloseHandle(out_w);
        *err_out = g_strdup("CreatePipe failed");
        return false;
    }
    SetHandleInformation(in_w, HANDLE_FLAG_INHERIT, 0);
    SetHandleInformation(out_r, HANDLE_FLAG_INHERIT, 0);
    err_nul = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa,
                          OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);

    g_autoptr(GString) cmdline = g_string_new(NULL);
    append_win_arg(cmdline, ent->cfg.command);
    for (guint i = 0; ent->cfg.args && i < ent->cfg.args->len; i++) {
        append_win_arg(cmdline, ent->cfg.args->pdata[i]);
    }
    // Resolve .cmd / .bat wrappers cleanly via cmd.exe /c if needed
    g_autofree char *resolved = g_find_program_in_path(ent->cfg.command);
    g_autofree char *final_cmd = NULL;
    if (resolved && (g_str_has_suffix(resolved, ".cmd") || g_str_has_suffix(resolved, ".bat") ||
                     g_str_has_suffix(resolved, ".CMD") || g_str_has_suffix(resolved, ".BAT"))) {
        final_cmd = g_strdup_printf("cmd.exe /c %s", cmdline->str);
    } else {
        final_cmd = g_strdup(cmdline->str);
    }

    int wlen = MultiByteToWideChar(CP_UTF8, 0, final_cmd, -1, NULL, 0);
    g_autofree wchar_t *wcmd = g_new0(wchar_t, (size_t)wlen + 1);
    MultiByteToWideChar(CP_UTF8, 0, final_cmd, -1, wcmd, wlen);

    g_autofree wchar_t *wcwd = NULL;
    if (root_path && *root_path) {
        int clen = MultiByteToWideChar(CP_UTF8, 0, root_path, -1, NULL, 0);
        wcwd = g_new0(wchar_t, (size_t)clen + 1);
        MultiByteToWideChar(CP_UTF8, 0, root_path, -1, wcwd, clen);
    }
    g_autofree wchar_t *wenv = build_win_env_block(ent->cfg.env);

    STARTUPINFOW si = {.cb = sizeof si,
                       .dwFlags = STARTF_USESTDHANDLES,
                       .hStdInput = in_r,
                       .hStdOutput = out_w,
                       .hStdError = err_nul ? err_nul : out_w};
    PROCESS_INFORMATION pi = {0};
    BOOL ok = CreateProcessW(NULL, wcmd, NULL, NULL, TRUE,
                             CREATE_NO_WINDOW | (wenv ? CREATE_UNICODE_ENVIRONMENT : 0), wenv,
                             wcwd, &si, &pi);
    CloseHandle(in_r);
    CloseHandle(out_w);
    if (err_nul) CloseHandle(err_nul);
    if (!ok) {
        DWORD le = GetLastError();
        CloseHandle(in_w);
        CloseHandle(out_r);
        *err_out = g_strdup_printf("Failed to start MCP server '%s' (%s): win32 error %lu",
                                   ent->cfg.name, ent->cfg.command, (unsigned long)le);
        return false;
    }
    CloseHandle(pi.hThread);
    ent->proc = pi.hProcess;
    ent->h_stdin_w = in_w;
    ent->h_stdout_r = out_r;
    ent->initialized = false;
    g_string_set_size(ent->read_buf, 0);
    return true;
}

static bool stdio_write_line_locked(McpServerEntry *ent, const char *json) {
    g_autofree char *line = g_strdup_printf("%s\n", json);
    size_t len = strlen(line), off = 0;
    while (off < len) {
        DWORD written = 0;
        if (!WriteFile(ent->h_stdin_w, line + off, (DWORD)(len - off), &written, NULL) ||
            written == 0) {
            return false;
        }
        off += written;
    }
    return true;
}

static char *stdio_read_line_locked(McpServerEntry *ent, int timeout_ms, char **err_out) {
    gint64 deadline = g_get_monotonic_time() + (gint64)timeout_ms * 1000;
    for (;;) {
        char *nl = strchr(ent->read_buf->str, '\n');
        if (nl) {
            size_t len = (size_t)(nl - ent->read_buf->str);
            char *line = g_strndup(ent->read_buf->str, len);
            g_string_erase(ent->read_buf, 0, (gssize)(len + 1));
            g_strstrip(line);
            return line;
        }
        DWORD avail = 0;
        if (!PeekNamedPipe(ent->h_stdout_r, NULL, 0, NULL, &avail, NULL)) {
            *err_out = g_strdup("MCP server closed stdout unexpectedly");
            return NULL;
        }
        if (avail > 0) {
            char chunk[4096];
            DWORD to_read = avail < sizeof chunk ? avail : (DWORD)sizeof chunk;
            DWORD got = 0;
            if (!ReadFile(ent->h_stdout_r, chunk, to_read, &got, NULL) || got == 0) {
                *err_out = g_strdup("MCP server stdout EOF");
                return NULL;
            }
            g_string_append_len(ent->read_buf, chunk, (gssize)got);
            continue;
        }
        if (g_get_monotonic_time() >= deadline) {
            *err_out = g_strdup("MCP server timed out waiting for response");
            return NULL;
        }
        Sleep(10);
    }
}
#else
static bool stdio_spawn_locked(McpServerEntry *ent, const char *root_path, char **err_out) {
    if (ent->pid > 0) {
        int st = 0;
        if (waitpid(ent->pid, &st, WNOHANG) == 0) {
            return true;
        }
        ent->pid = -1;
        stdio_close_locked(ent);
    }
    int pin[2], pout[2];
    if (pipe(pin) != 0) {
        *err_out = g_strdup_printf("pipe failed: %s", g_strerror(errno));
        return false;
    }
    if (pipe(pout) != 0) {
        close(pin[0]);
        close(pin[1]);
        *err_out = g_strdup_printf("pipe failed: %s", g_strerror(errno));
        return false;
    }
    pid_t pid = fork();
    if (pid < 0) {
        close(pin[0]);
        close(pin[1]);
        close(pout[0]);
        close(pout[1]);
        *err_out = g_strdup_printf("fork failed: %s", g_strerror(errno));
        return false;
    }
    if (pid == 0) {
        dup2(pin[0], STDIN_FILENO);
        dup2(pout[1], STDOUT_FILENO);
        int devnull = open("/dev/null", O_WRONLY);
        if (devnull >= 0) {
            dup2(devnull, STDERR_FILENO);
            close(devnull);
        }
        close(pin[0]);
        close(pin[1]);
        close(pout[0]);
        close(pout[1]);
        if (root_path && *root_path) {
            if (chdir(root_path) != 0) {
                /* keep inherited cwd if target unavailable */
            }
        }
        if (ent->cfg.env) {
            GHashTableIter it;
            gpointer k, v;
            g_hash_table_iter_init(&it, ent->cfg.env);
            while (g_hash_table_iter_next(&it, &k, &v)) {
                setenv((const char *)k, (const char *)v, 1);
            }
        }
        guint nargs = ent->cfg.args ? ent->cfg.args->len : 0;
        char **argv = g_new0(char *, nargs + 2);
        argv[0] = ent->cfg.command;
        for (guint i = 0; i < nargs; i++) {
            argv[i + 1] = ent->cfg.args->pdata[i];
        }
        execvp(ent->cfg.command, argv);
        _exit(127);
    }
    close(pin[0]);
    close(pout[1]);
    ent->pid = pid;
    ent->fd_stdin_w = pin[1];
    ent->fd_stdout_r = pout[0];
    ent->initialized = false;
    g_string_set_size(ent->read_buf, 0);
    return true;
}

static bool stdio_write_line_locked(McpServerEntry *ent, const char *json) {
    g_autofree char *line = g_strdup_printf("%s\n", json);
    size_t len = strlen(line), off = 0;
    while (off < len) {
        ssize_t n = write(ent->fd_stdin_w, line + off, len - off);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            return false;
        }
        off += (size_t)n;
    }
    return true;
}

static char *stdio_read_line_locked(McpServerEntry *ent, int timeout_ms, char **err_out) {
    gint64 deadline = g_get_monotonic_time() + (gint64)timeout_ms * 1000;
    for (;;) {
        char *nl = strchr(ent->read_buf->str, '\n');
        if (nl) {
            size_t len = (size_t)(nl - ent->read_buf->str);
            char *line = g_strndup(ent->read_buf->str, len);
            g_string_erase(ent->read_buf, 0, (gssize)(len + 1));
            g_strstrip(line);
            return line;
        }
        gint64 rem = (deadline - g_get_monotonic_time()) / 1000;
        if (rem <= 0) {
            *err_out = g_strdup("MCP server timed out waiting for response");
            return NULL;
        }
        struct pollfd pfd = {.fd = ent->fd_stdout_r, .events = POLLIN};
        int pr = poll(&pfd, 1, (int)MIN(rem, 500));
        if (pr < 0 && errno == EINTR) {
            continue;
        }
        if (pr < 0) {
            *err_out = g_strdup("MCP poll error");
            return NULL;
        }
        if (pr == 0) {
            continue;
        }
        char chunk[4096];
        ssize_t got = read(ent->fd_stdout_r, chunk, sizeof chunk);
        if (got <= 0) {
            *err_out = g_strdup("MCP server closed stdout unexpectedly");
            return NULL;
        }
        g_string_append_len(ent->read_buf, chunk, got);
    }
}
#endif

static JsonParser *stdio_rpc_locked(McpServerEntry *ent, int id, const char *method,
                                    const char *params_json, char **err_out) {
    g_autofree char *req = build_jsonrpc_frame(id, method, params_json, false);
    if (!stdio_write_line_locked(ent, req)) {
        stdio_close_locked(ent);
        *err_out = g_strdup("Failed to write request to MCP stdio server");
        return NULL;
    }
    // Read lines until we get the JSON-RPC response matching `id` (skip notifications / noise).
    for (int guard = 0; guard < 200; guard++) {
        g_autofree char *line = stdio_read_line_locked(ent, MCP_CALL_TIMEOUT_MS, err_out);
        if (!line) {
            stdio_close_locked(ent);
            return NULL;
        }
        if (!*line || line[0] != '{') {
            continue;
        }
        g_autoptr(JsonParser) parser = json_parser_new();
        if (!json_parser_load_from_data(parser, line, -1, NULL)) {
            continue;
        }
        JsonNode *root = json_parser_get_root(parser);
        if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
            continue;
        }
        JsonObject *obj = json_node_get_object(root);
        if (json_object_has_member(obj, "id") && !json_object_get_null_member(obj, "id")) {
            gint64 rid = json_object_get_int_member(obj, "id");
            if (rid == id) {
                return g_steal_pointer(&parser);
            }
        }
    }
    *err_out = g_strdup("MCP server did not return matching JSON-RPC response");
    return NULL;
}

typedef struct {
    GString *body;
    char *session_id;
    char *content_type;
} HttpMcpResp;

static size_t mcp_http_write_cb(char *ptr, size_t size, size_t nmemb, void *ud) {
    HttpMcpResp *r = ud;
    size_t n = size * nmemb;
    if (r->body->len + n <= 4 * 1024 * 1024) {
        g_string_append_len(r->body, ptr, (gssize)n);
    }
    return n;
}

static size_t mcp_http_header_cb(char *buf, size_t size, size_t nitems, void *ud) {
    HttpMcpResp *r = ud;
    size_t n = size * nitems;
    g_autofree char *line = g_strndup(buf, n);
    g_strstrip(line);
    const char *colon = strchr(line, ':');
    if (colon) {
        g_autofree char *k = g_strndup(line, (size_t)(colon - line));
        g_autofree char *v = g_strdup(colon + 1);
        g_strstrip(k);
        g_strstrip(v);
        if (g_ascii_strcasecmp(k, "Mcp-Session-Id") == 0 && *v) {
            g_free(r->session_id);
            r->session_id = g_strdup(v);
        } else if (g_ascii_strcasecmp(k, "Content-Type") == 0 && *v) {
            g_free(r->content_type);
            r->content_type = g_strdup(v);
        }
    }
    return n;
}

static JsonParser *extract_http_jsonrpc(const HttpMcpResp *resp, int expected_id, char **err_out) {
    const char *raw = resp->body->str;
    if (!raw || !*raw) {
        *err_out = g_strdup("Empty HTTP response from MCP server");
        return NULL;
    }
    bool is_sse = (resp->content_type && strstr(resp->content_type, "text/event-stream")) ||
                  g_str_has_prefix(raw, "event:") || g_str_has_prefix(raw, "data:");
    if (!is_sse) {
        g_autoptr(JsonParser) parser = json_parser_new();
        g_autoptr(GError) gerr = NULL;
        if (!json_parser_load_from_data(parser, raw, -1, &gerr)) {
            *err_out = g_strdup_printf("Invalid JSON from MCP HTTP server: %s",
                                       gerr ? gerr->message : "parse error");
            return NULL;
        }
        return g_steal_pointer(&parser);
    }
    // Parse SSE frames (`data: {...}`) and return the JSON-RPC object matching expected_id (or last JSON-RPC object).
    JsonParser *fallback = NULL;
    g_auto(GStrv) lines = g_strsplit(raw, "\n", -1);
    g_autoptr(GString) acc = g_string_new(NULL);
    for (char **it = lines; lines && *it; it++) {
        char *ln = *it;
        size_t l = strlen(ln);
        if (l > 0 && ln[l - 1] == '\r') {
            ln[l - 1] = '\0';
        }
        if (g_str_has_prefix(ln, "data:")) {
            const char *d = ln + 5;
            while (*d == ' ') d++;
            if (acc->len > 0) g_string_append_c(acc, '\n');
            g_string_append(acc, d);
        } else if (!*ln && acc->len > 0) {
            g_autoptr(JsonParser) p = json_parser_new();
            if (json_parser_load_from_data(p, acc->str, (gssize)acc->len, NULL)) {
                JsonNode *rt = json_parser_get_root(p);
                if (rt && JSON_NODE_HOLDS_OBJECT(rt)) {
                    JsonObject *o = json_node_get_object(rt);
                    if (json_object_has_member(o, "id") &&
                        json_object_get_int_member(o, "id") == expected_id) {
                        g_clear_object(&fallback);
                        return g_steal_pointer(&p);
                    }
                    g_clear_object(&fallback);
                    fallback = g_steal_pointer(&p);
                }
            }
            g_string_set_size(acc, 0);
        }
    }
    if (acc->len > 0) {
        g_autoptr(JsonParser) p = json_parser_new();
        if (json_parser_load_from_data(p, acc->str, (gssize)acc->len, NULL)) {
            g_clear_object(&fallback);
            return g_steal_pointer(&p);
        }
    }
    if (fallback) {
        return fallback;
    }
    *err_out = g_strdup("No JSON-RPC payload found in MCP SSE response");
    return NULL;
}

static JsonParser *http_rpc_locked(McpServerEntry *ent, int id, const char *method,
                                   const char *params_json, const char *tool_name,
                                   bool notification, long *status_out, char **err_out) {
    CURL *curl = curl_easy_init();
    if (!curl) {
        *err_out = g_strdup("curl_easy_init failed");
        return NULL;
    }
    llm_configure_curl_ssl(curl);
    g_autofree char *payload = build_jsonrpc_frame(id, method, params_json, notification);
    HttpMcpResp resp = {.body = g_string_new(NULL)};
    struct curl_slist *hdrs = NULL;
    hdrs = curl_slist_append(hdrs, "Content-Type: application/json");
    hdrs = curl_slist_append(hdrs, "Accept: application/json, text/event-stream");
    hdrs = curl_slist_append(hdrs, "MCP-Protocol-Version: " MCP_PROTO_VERSION);
    if (ent->http_session_id && *ent->http_session_id) {
        g_autofree char *sh = g_strdup_printf("Mcp-Session-Id: %s", ent->http_session_id);
        hdrs = curl_slist_append(hdrs, sh);
    }
    if (tool_name && *tool_name) {
        g_autofree char *tn = g_strdup_printf("Mcp-Name: %s", tool_name);
        hdrs = curl_slist_append(hdrs, tn);
    }
    if (ent->cfg.headers) {
        GHashTableIter it;
        gpointer k, v;
        g_hash_table_iter_init(&it, ent->cfg.headers);
        while (g_hash_table_iter_next(&it, &k, &v)) {
            g_autofree char *h = g_strdup_printf("%s: %s", (const char *)k, (const char *)v);
            hdrs = curl_slist_append(hdrs, h);
        }
    }

    curl_easy_setopt(curl, CURLOPT_URL, ent->cfg.url);
    curl_easy_setopt(curl, CURLOPT_POST, 1L);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDS, payload);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)strlen(payload));
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, hdrs);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT_MS, (long)MCP_CALL_TIMEOUT_MS);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, mcp_http_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &resp);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, mcp_http_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &resp);

    CURLcode rc = curl_easy_perform(curl);
    long status = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    if (status_out) {
        *status_out = status;
    }
    curl_slist_free_all(hdrs);
    curl_easy_cleanup(curl);

    if (resp.session_id && *resp.session_id) {
        g_free(ent->http_session_id);
        ent->http_session_id = g_strdup(resp.session_id);
    }

    JsonParser *parsed = NULL;
    if (rc != CURLE_OK) {
        *err_out = g_strdup_printf("HTTP request failed: %s", curl_easy_strerror(rc));
    } else if (notification && (status == 202 || status == 204 || status == 200)) {
        // Notification accepted.
    } else if (status < 200 || status >= 300) {
        g_autofree char *snip = g_strndup(resp.body->str, 300);
        *err_out = g_strdup_printf("MCP HTTP %ld: %s", status, snip);
    } else {
        parsed = extract_http_jsonrpc(&resp, id, err_out);
    }

    g_string_free(resp.body, TRUE);
    g_free(resp.session_id);
    g_free(resp.content_type);
    return parsed;
}

static bool mcp_ensure_initialized_locked(McpServerEntry *ent, const char *root_path,
                                          char **err_out) {
    if (ent->cfg.transport == MCP_TRANSPORT_STDIO) {
        if (!stdio_spawn_locked(ent, root_path, err_out)) {
            return false;
        }
        if (ent->initialized) {
            return true;
        }
        g_autofree char *init_params = g_strdup_printf(
            "{\"protocolVersion\":\"%s\",\"capabilities\":{},\"clientInfo\":{\"name\":\"colosseum\","
            "\"version\":\"%s\"}}",
            MCP_PROTO_VERSION, COLOSSEUM_VERSION);
        g_autoptr(JsonParser) resp =
            stdio_rpc_locked(ent, ent->next_id++, "initialize", init_params, err_out);
        if (!resp) {
            return false;
        }
        g_autofree char *notif = build_jsonrpc_frame(0, "notifications/initialized", "{}", true);
        stdio_write_line_locked(ent, notif);
        ent->initialized = true;
        return true;
    }

    // Streamable HTTP: perform initialize once to support stateful servers; tolerate stateless servers.
    if (ent->initialized) {
        return true;
    }
    g_autofree char *init_params = g_strdup_printf(
        "{\"protocolVersion\":\"%s\",\"capabilities\":{},\"clientInfo\":{\"name\":\"colosseum\","
        "\"version\":\"%s\"}}",
        MCP_PROTO_VERSION, COLOSSEUM_VERSION);
    long st = 0;
    g_autofree char *ierr = NULL;
    g_autoptr(JsonParser) resp =
        http_rpc_locked(ent, ent->next_id++, "initialize", init_params, NULL, false, &st, &ierr);
    if (resp) {
        g_autofree char *nerr = NULL;
        g_autoptr(JsonParser) nr =
            http_rpc_locked(ent, 0, "notifications/initialized", "{}", NULL, true, NULL, &nerr);
        (void)nr;
        ent->initialized = true;
        return true;
    }
    // If the server is stateless (2026-07-28 spec) and rejected `initialize` with method-not-found,
    // allow proceeding directly to tools/list or tools/call.
    if (st >= 200 && st < 500 && st != 401 && st != 403 && st != 404) {
        ent->initialized = true;
        return true;
    }
    *err_out = ierr ? g_steal_pointer(&ierr) : g_strdup("Failed to connect to MCP HTTP server");
    return false;
}

static JsonParser *mcp_rpc_call(McpServerEntry *ent, const char *root_path, const char *method,
                                const char *params_json, const char *tool_name, char **err_out) {
    g_mutex_lock(&ent->io_lock);
    JsonParser *res = NULL;
    for (int attempt = 0; attempt < 2; attempt++) {
        g_clear_pointer(err_out, g_free);
        if (!mcp_ensure_initialized_locked(ent, root_path, err_out)) {
            break;
        }
        if (ent->cfg.transport == MCP_TRANSPORT_STDIO) {
            res = stdio_rpc_locked(ent, ent->next_id++, method, params_json, err_out);
            if (res) {
                break;
            }
            // Retry once on unexpected stdio crash/EOF.
            stdio_close_locked(ent);
        } else {
            long st = 0;
            res = http_rpc_locked(ent, ent->next_id++, method, params_json, tool_name, false, &st,
                                  err_out);
            if (res) {
                break;
            }
            // HTTP 404 with stale session -> reset session and retry once.
            if (st == 404 && ent->http_session_id) {
                g_clear_pointer(&ent->http_session_id, g_free);
                ent->initialized = false;
                continue;
            }
            break;
        }
    }
    if (res) {
        JsonNode *root = json_parser_get_root(res);
        if (root && JSON_NODE_HOLDS_OBJECT(root)) {
            JsonObject *obj = json_node_get_object(root);
            if (json_object_has_member(obj, "error") && !json_object_get_null_member(obj, "error")) {
                JsonNode *en = json_object_get_member(obj, "error");
                if (JSON_NODE_HOLDS_OBJECT(en)) {
                    const char *msg = jstr_opt(json_node_get_object(en), "message");
                    *err_out = g_strdup(msg ? msg : "MCP JSON-RPC error");
                } else {
                    *err_out = g_strdup("MCP JSON-RPC error");
                }
                g_clear_object(&res);
            }
        }
    }
    g_free(ent->last_error);
    ent->last_error = *err_out ? g_strdup(*err_out) : NULL;
    g_mutex_unlock(&ent->io_lock);
    return res;
}

static McpServerEntry *find_entry_locked(const char *name) {
    ensure_loaded_locked();
    for (guint i = 0; g_mcp_servers && i < g_mcp_servers->len; i++) {
        McpServerEntry *ent = g_mcp_servers->pdata[i];
        if (g_ascii_strcasecmp(ent->cfg.name, name) == 0) {
            return ent;
        }
    }
    return NULL;
}

static char *format_schema_compact(JsonNode *schema_node) {
    if (!schema_node || !JSON_NODE_HOLDS_OBJECT(schema_node)) {
        return g_strdup("{}");
    }
    JsonObject *so = json_node_get_object(schema_node);
    if (!json_object_has_member(so, "properties") ||
        !JSON_NODE_HOLDS_OBJECT(json_object_get_member(so, "properties"))) {
        return g_strdup("{}");
    }
    JsonObject *props = json_object_get_object_member(so, "properties");
    g_autoptr(GHashTable) req = g_hash_table_new(g_str_hash, g_str_equal);
    if (json_object_has_member(so, "required") &&
        JSON_NODE_HOLDS_ARRAY(json_object_get_member(so, "required"))) {
        JsonArray *ra = json_object_get_array_member(so, "required");
        for (guint i = 0; i < json_array_get_length(ra); i++) {
            const char *rk = json_array_get_string_element(ra, i);
            if (rk) g_hash_table_add(req, (gpointer)rk);
        }
    }
    g_autoptr(GString) g = g_string_new("{");
    GList *keys = json_object_get_members(props);
    int n = 0;
    for (GList *it = keys; it; it = it->next) {
        const char *k = it->data;
        JsonNode *pn = json_object_get_member(props, k);
        const char *ptype =
            (pn && JSON_NODE_HOLDS_OBJECT(pn)) ? jstr_opt(json_node_get_object(pn), "type") : NULL;
        if (n++ > 0) g_string_append(g, ", ");
        g_string_append_printf(g, "%s%s: %s", k, g_hash_table_contains(req, k) ? "*" : "",
                               ptype ? ptype : "any");
    }
    g_list_free(keys);
    g_string_append_c(g, '}');
    return g_string_free(g_steal_pointer(&g), false);
}

// ---------- Test API for WebUI / TUI ----------

char *mcp_test_server_json(const char *name, const char *root_path, bool *ok_out) {
    if (ok_out) {
        *ok_out = false;
    }
    g_mutex_lock(&g_mcp_lock);
    McpServerEntry *ent = find_entry_locked(name);
    g_mutex_unlock(&g_mcp_lock);

    g_autoptr(JsonBuilder) b = json_builder_new();
    json_builder_begin_object(b);
    json_builder_set_member_name(b, "server");
    json_builder_add_string_value(b, name ? name : "");
    if (!ent) {
        json_builder_set_member_name(b, "ok");
        json_builder_add_boolean_value(b, FALSE);
        json_builder_set_member_name(b, "error");
        json_builder_add_string_value(b, "MCP server not found");
        json_builder_end_object(b);
        g_autoptr(JsonGenerator) gen = json_generator_new();
        g_autoptr(JsonNode) rt = json_builder_get_root(b);
        json_generator_set_root(gen, rt);
        return json_generator_to_data(gen, NULL);
    }

    g_autofree char *err = NULL;
    g_autoptr(JsonParser) resp = mcp_rpc_call(ent, root_path, "tools/list", "{}", NULL, &err);
    if (!resp) {
        json_builder_set_member_name(b, "ok");
        json_builder_add_boolean_value(b, FALSE);
        json_builder_set_member_name(b, "error");
        json_builder_add_string_value(b, err ? err : "Failed to query tools/list");
        json_builder_end_object(b);
        g_autoptr(JsonGenerator) gen = json_generator_new();
        g_autoptr(JsonNode) rt = json_builder_get_root(b);
        json_generator_set_root(gen, rt);
        return json_generator_to_data(gen, NULL);
    }

    JsonNode *root = json_parser_get_root(resp);
    JsonObject *ro = JSON_NODE_HOLDS_OBJECT(root) ? json_node_get_object(root) : NULL;
    JsonObject *result =
        (ro && json_object_has_member(ro, "result") &&
         JSON_NODE_HOLDS_OBJECT(json_object_get_member(ro, "result")))
            ? json_object_get_object_member(ro, "result")
            : NULL;
    JsonArray *tools = (result && json_object_has_member(result, "tools") &&
                        JSON_NODE_HOLDS_ARRAY(json_object_get_member(result, "tools")))
                           ? json_object_get_array_member(result, "tools")
                           : NULL;
    guint ntools = tools ? json_array_get_length(tools) : 0;
    ent->tool_count = (int)ntools;

    json_builder_set_member_name(b, "ok");
    json_builder_add_boolean_value(b, TRUE);
    json_builder_set_member_name(b, "tool_count");
    json_builder_add_int_value(b, (gint64)ntools);
    json_builder_set_member_name(b, "tools");
    json_builder_begin_array(b);
    for (guint i = 0; i < ntools; i++) {
        JsonNode *tn = json_array_get_element(tools, i);
        if (!tn || !JSON_NODE_HOLDS_OBJECT(tn)) {
            continue;
        }
        JsonObject *to = json_node_get_object(tn);
        const char *tname = jstr_opt(to, "name");
        const char *tdesc = jstr_opt(to, "description");
        g_autofree char *sig = format_schema_compact(
            json_object_has_member(to, "inputSchema") ? json_object_get_member(to, "inputSchema")
                                                      : NULL);
        json_builder_begin_object(b);
        json_builder_set_member_name(b, "name");
        json_builder_add_string_value(b, tname ? tname : "");
        json_builder_set_member_name(b, "description");
        json_builder_add_string_value(b, tdesc ? tdesc : "");
        json_builder_set_member_name(b, "schema");
        json_builder_add_string_value(b, sig ? sig : "{}");
        json_builder_end_object(b);
    }
    json_builder_end_array(b);
    json_builder_end_object(b);

    if (ok_out) {
        *ok_out = true;
    }
    g_autoptr(JsonGenerator) gen = json_generator_new();
    g_autoptr(JsonNode) rt = json_builder_get_root(b);
    json_generator_set_root(gen, rt);
    return json_generator_to_data(gen, NULL);
}

// ---------- Agent Harness Command: `&mcp ...` ----------

char *mcp_execute_command(const char *root_path, const char *argument, const char *body,
                          const char **kind) {
    *kind = "err";
    g_autoptr(GPtrArray) toks = tools_tokenize(argument ? argument : "");
    if (!toks || toks->len == 0) {
        return g_strdup(
            "mcp usage: &mcp list | &mcp tools <server> [filter] | &mcp call <server> <tool> "
            "(JSON body) | &mcp resources <server> | &mcp read <server> <uri> | &mcp prompts "
            "<server> | &mcp prompt <server> <name>");
    }
    const char *sub = toks->pdata[0];

    if (g_ascii_strcasecmp(sub, "list") == 0 || g_ascii_strcasecmp(sub, "servers") == 0) {
        g_autoptr(GPtrArray) list = mcp_snapshot_servers();
        *kind = "out";
        if (!list || !list->len) {
            return g_strdup("mcp list\nNo MCP servers configured. Add servers via MCP settings or "
                            "mcp.json.");
        }
        g_autoptr(GString) out = g_string_new("mcp list\n");
        for (guint i = 0; i < list->len; i++) {
            const McpServerInfo *s = list->pdata[i];
            g_string_append_printf(out, "- %s [%s, %s%s]%s%s\n", s->name,
                                   s->transport == MCP_TRANSPORT_HTTP ? "http" : "stdio",
                                   s->enabled ? "enabled" : "disabled",
                                   s->connected ? ", connected" : "",
                                   (s->description && *s->description) ? " — " : "",
                                   (s->description && *s->description) ? s->description : "");
        }
        return tools_escape_sigils(out->str);
    }

    if (toks->len < 2) {
        return g_strdup_printf("mcp %s: missing <server> name", sub);
    }
    const char *server_name = toks->pdata[1];

    g_mutex_lock(&g_mcp_lock);
    McpServerEntry *ent = find_entry_locked(server_name);
    g_mutex_unlock(&g_mcp_lock);
    if (!ent) {
        return g_strdup_printf("mcp %s: unknown server '%s' (run &mcp list)", sub, server_name);
    }
    if (!ent->cfg.enabled) {
        return g_strdup_printf("mcp %s: server '%s' is disabled", sub, server_name);
    }

    if (g_ascii_strcasecmp(sub, "tools") == 0) {
        const char *filter = toks->len >= 3 ? toks->pdata[2] : NULL;
        g_autofree char *filter_low = filter ? g_ascii_strdown(filter, -1) : NULL;
        g_autofree char *err = NULL;
        g_autoptr(JsonParser) resp = mcp_rpc_call(ent, root_path, "tools/list", "{}", NULL, &err);
        if (!resp) {
            return g_strdup_printf("mcp tools %s: %s", server_name, err ? err : "failed");
        }
        JsonObject *ro = json_node_get_object(json_parser_get_root(resp));
        JsonObject *result = json_object_has_member(ro, "result")
                                 ? json_object_get_object_member(ro, "result")
                                 : NULL;
        JsonArray *tools = (result && json_object_has_member(result, "tools"))
                               ? json_object_get_array_member(result, "tools")
                               : NULL;
        guint n = tools ? json_array_get_length(tools) : 0;
        ent->tool_count = (int)n;
        g_autoptr(GString) out = g_string_new(NULL);
        g_string_append_printf(out, "mcp tools %s (%u tools)\n", server_name, n);
        guint shown = 0;
        for (guint i = 0; i < n; i++) {
            JsonObject *to = json_node_get_object(json_array_get_element(tools, i));
            const char *tname = jstr_opt(to, "name");
            const char *tdesc = jstr_opt(to, "description");
            if (filter_low) {
                g_autofree char *nl = g_ascii_strdown(tname ? tname : "", -1);
                g_autofree char *dl = g_ascii_strdown(tdesc ? tdesc : "", -1);
                if (!strstr(nl, filter_low) && !strstr(dl, filter_low)) {
                    continue;
                }
            }
            g_autofree char *sig = format_schema_compact(
                json_object_has_member(to, "inputSchema") ? json_object_get_member(to, "inputSchema")
                                                          : NULL);
            g_string_append_printf(out, "- %s %s", tname ? tname : "", sig);
            if (tdesc && *tdesc) {
                g_autofree char *one = g_strndup(tdesc, 160);
                for (char *c = one; *c; c++) {
                    if (*c == '\n' || *c == '\r') *c = ' ';
                }
                g_string_append_printf(out, " — %s", one);
            }
            g_string_append_c(out, '\n');
            shown++;
        }
        if (shown == 0) {
            g_string_append(out, "(no matching tools)\n");
        }
        *kind = "out";
        g_autofree char *esc = tools_escape_sigils(out->str);
        return g_strdup(esc);
    }

    if (g_ascii_strcasecmp(sub, "call") == 0) {
        if (toks->len < 3) {
            return g_strdup("mcp call: usage: &mcp call <server> <tool> (JSON object in body)");
        }
        const char *tool_name = toks->pdata[2];
        const char *args_raw = (body && *body) ? body : "{}";
        g_autofree char *args_trim = g_strdup(args_raw);
        g_strstrip(args_trim);
        if (!*args_trim) {
            g_free(args_trim);
            args_trim = g_strdup("{}");
        }
        // Validate arguments JSON cleanly before sending
        g_autoptr(JsonParser) ap = json_parser_new();
        g_autoptr(GError) aerr = NULL;
        if (!json_parser_load_from_data(ap, args_trim, -1, &aerr) ||
            !JSON_NODE_HOLDS_OBJECT(json_parser_get_root(ap))) {
            return g_strdup_printf("mcp call %s %s: body must be a JSON object (%s)", server_name,
                                   tool_name, aerr ? aerr->message : "expected {...}");
        }

        g_autoptr(JsonBuilder) pb = json_builder_new();
        json_builder_begin_object(pb);
        json_builder_set_member_name(pb, "name");
        json_builder_add_string_value(pb, tool_name);
        json_builder_set_member_name(pb, "arguments");
        json_builder_add_value(pb, json_node_copy(json_parser_get_root(ap)));
        json_builder_end_object(pb);
        g_autoptr(JsonGenerator) pgen = json_generator_new();
        g_autoptr(JsonNode) proot = json_builder_get_root(pb);
        json_generator_set_root(pgen, proot);
        g_autofree char *params_js = json_generator_to_data(pgen, NULL);

        g_autofree char *err = NULL;
        g_autoptr(JsonParser) resp =
            mcp_rpc_call(ent, root_path, "tools/call", params_js, tool_name, &err);
        if (!resp) {
            return g_strdup_printf("mcp call %s %s: %s", server_name, tool_name,
                                   err ? err : "failed");
        }
        JsonObject *ro = json_node_get_object(json_parser_get_root(resp));
        JsonObject *result =
            (json_object_has_member(ro, "result") &&
             JSON_NODE_HOLDS_OBJECT(json_object_get_member(ro, "result")))
                ? json_object_get_object_member(ro, "result")
                : NULL;
        bool is_err = result ? jbool_opt(result, "isError", false) : false;
        g_autoptr(GString) out = g_string_new(NULL);
        g_string_append_printf(out, "mcp call %s %s\n", server_name, tool_name);
        if (result && json_object_has_member(result, "content") &&
            JSON_NODE_HOLDS_ARRAY(json_object_get_member(result, "content"))) {
            JsonArray *arr = json_object_get_array_member(result, "content");
            for (guint i = 0; i < json_array_get_length(arr); i++) {
                JsonNode *cn = json_array_get_element(arr, i);
                if (!cn || !JSON_NODE_HOLDS_OBJECT(cn)) continue;
                JsonObject *co = json_node_get_object(cn);
                const char *ct = jstr_opt(co, "type");
                if (ct && g_str_equal(ct, "text")) {
                    const char *tx = jstr_opt(co, "text");
                    if (tx) {
                        g_string_append(out, tx);
                        if (!g_str_has_suffix(tx, "\n")) g_string_append_c(out, '\n');
                    }
                } else if (ct && g_str_equal(ct, "resource") &&
                           json_object_has_member(co, "resource") &&
                           JSON_NODE_HOLDS_OBJECT(json_object_get_member(co, "resource"))) {
                    JsonObject *res_o = json_object_get_object_member(co, "resource");
                    const char *uri = jstr_opt(res_o, "uri");
                    const char *tx = jstr_opt(res_o, "text");
                    g_string_append_printf(out, "[resource %s]\n%s\n", uri ? uri : "",
                                           tx ? tx : "(binary)");
                } else if (ct && g_str_equal(ct, "image")) {
                    const char *mime = jstr_opt(co, "mimeType");
                    g_string_append_printf(out, "[image %s]\n", mime ? mime : "image/*");
                }
            }
        } else if (result && json_object_has_member(result, "structuredContent")) {
            g_autoptr(JsonGenerator) sg = json_generator_new();
            json_generator_set_root(sg, json_object_get_member(result, "structuredContent"));
            g_autofree char *sjs = json_generator_to_data(sg, NULL);
            if (sjs) g_string_append_printf(out, "%s\n", sjs);
        }
        *kind = is_err ? "err" : "out";
        g_autofree char *esc = tools_escape_sigils(out->str);
        return g_strdup(esc);
    }

    if (g_ascii_strcasecmp(sub, "resources") == 0) {
        g_autofree char *err = NULL;
        g_autoptr(JsonParser) resp =
            mcp_rpc_call(ent, root_path, "resources/list", "{}", NULL, &err);
        if (!resp) {
            return g_strdup_printf("mcp resources %s: %s", server_name, err ? err : "failed");
        }
        JsonObject *ro = json_node_get_object(json_parser_get_root(resp));
        JsonObject *result = json_object_has_member(ro, "result")
                                 ? json_object_get_object_member(ro, "result")
                                 : NULL;
        JsonArray *arr = (result && json_object_has_member(result, "resources"))
                             ? json_object_get_array_member(result, "resources")
                             : NULL;
        g_autoptr(GString) out = g_string_new(NULL);
        g_string_append_printf(out, "mcp resources %s\n", server_name);
        for (guint i = 0; arr && i < json_array_get_length(arr); i++) {
            JsonObject *r = json_node_get_object(json_array_get_element(arr, i));
            const char *uri = jstr_opt(r, "uri");
            const char *rname = jstr_opt(r, "name");
            const char *desc = jstr_opt(r, "description");
            g_string_append_printf(out, "- %s (%s)%s%s\n", uri ? uri : "", rname ? rname : "",
                                   (desc && *desc) ? " — " : "", (desc && *desc) ? desc : "");
        }
        *kind = "out";
        g_autofree char *esc = tools_escape_sigils(out->str);
        return g_strdup(esc);
    }

    if (g_ascii_strcasecmp(sub, "read") == 0) {
        if (toks->len < 3) {
            return g_strdup("mcp read: usage: &mcp read <server> <uri>");
        }
        const char *uri = toks->pdata[2];
        g_autoptr(JsonBuilder) pb = json_builder_new();
        json_builder_begin_object(pb);
        json_builder_set_member_name(pb, "uri");
        json_builder_add_string_value(pb, uri);
        json_builder_end_object(pb);
        g_autoptr(JsonGenerator) pg = json_generator_new();
        g_autoptr(JsonNode) pr = json_builder_get_root(pb);
        json_generator_set_root(pg, pr);
        g_autofree char *pjs = json_generator_to_data(pg, NULL);

        g_autofree char *err = NULL;
        g_autoptr(JsonParser) resp =
            mcp_rpc_call(ent, root_path, "resources/read", pjs, NULL, &err);
        if (!resp) {
            return g_strdup_printf("mcp read %s %s: %s", server_name, uri, err ? err : "failed");
        }
        JsonObject *ro = json_node_get_object(json_parser_get_root(resp));
        JsonObject *result = json_object_has_member(ro, "result")
                                 ? json_object_get_object_member(ro, "result")
                                 : NULL;
        JsonArray *arr = (result && json_object_has_member(result, "contents"))
                             ? json_object_get_array_member(result, "contents")
                             : NULL;
        g_autoptr(GString) out = g_string_new(NULL);
        g_string_append_printf(out, "mcp read %s %s\n", server_name, uri);
        for (guint i = 0; arr && i < json_array_get_length(arr); i++) {
            JsonObject *c = json_node_get_object(json_array_get_element(arr, i));
            const char *tx = jstr_opt(c, "text");
            if (tx) {
                g_string_append(out, tx);
                if (!g_str_has_suffix(tx, "\n")) g_string_append_c(out, '\n');
            }
        }
        *kind = "out";
        g_autofree char *esc = tools_escape_sigils(out->str);
        return g_strdup(esc);
    }

    if (g_ascii_strcasecmp(sub, "prompts") == 0) {
        g_autofree char *err = NULL;
        g_autoptr(JsonParser) resp =
            mcp_rpc_call(ent, root_path, "prompts/list", "{}", NULL, &err);
        if (!resp) {
            return g_strdup_printf("mcp prompts %s: %s", server_name, err ? err : "failed");
        }
        JsonObject *ro = json_node_get_object(json_parser_get_root(resp));
        JsonObject *result = json_object_has_member(ro, "result")
                                 ? json_object_get_object_member(ro, "result")
                                 : NULL;
        JsonArray *arr = (result && json_object_has_member(result, "prompts"))
                             ? json_object_get_array_member(result, "prompts")
                             : NULL;
        g_autoptr(GString) out = g_string_new(NULL);
        g_string_append_printf(out, "mcp prompts %s\n", server_name);
        for (guint i = 0; arr && i < json_array_get_length(arr); i++) {
            JsonObject *p = json_node_get_object(json_array_get_element(arr, i));
            const char *pname = jstr_opt(p, "name");
            const char *desc = jstr_opt(p, "description");
            g_string_append_printf(out, "- %s%s%s\n", pname ? pname : "",
                                   (desc && *desc) ? " — " : "", (desc && *desc) ? desc : "");
        }
        *kind = "out";
        g_autofree char *esc = tools_escape_sigils(out->str);
        return g_strdup(esc);
    }

    if (g_ascii_strcasecmp(sub, "prompt") == 0) {
        if (toks->len < 3) {
            return g_strdup("mcp prompt: usage: &mcp prompt <server> <name> (optional JSON body)");
        }
        const char *pname = toks->pdata[2];
        g_autoptr(JsonBuilder) pb = json_builder_new();
        json_builder_begin_object(pb);
        json_builder_set_member_name(pb, "name");
        json_builder_add_string_value(pb, pname);
        if (body && *body) {
            g_autoptr(JsonParser) ap = json_parser_new();
            if (json_parser_load_from_data(ap, body, -1, NULL) &&
                JSON_NODE_HOLDS_OBJECT(json_parser_get_root(ap))) {
                json_builder_set_member_name(pb, "arguments");
                json_builder_add_value(pb, json_node_copy(json_parser_get_root(ap)));
            }
        }
        json_builder_end_object(pb);
        g_autoptr(JsonGenerator) pg = json_generator_new();
        g_autoptr(JsonNode) pr = json_builder_get_root(pb);
        json_generator_set_root(pg, pr);
        g_autofree char *pjs = json_generator_to_data(pg, NULL);

        g_autofree char *err = NULL;
        g_autoptr(JsonParser) resp =
            mcp_rpc_call(ent, root_path, "prompts/get", pjs, NULL, &err);
        if (!resp) {
            return g_strdup_printf("mcp prompt %s %s: %s", server_name, pname,
                                   err ? err : "failed");
        }
        JsonObject *ro = json_node_get_object(json_parser_get_root(resp));
        JsonObject *result = json_object_has_member(ro, "result")
                                 ? json_object_get_object_member(ro, "result")
                                 : NULL;
        JsonArray *msgs = (result && json_object_has_member(result, "messages"))
                              ? json_object_get_array_member(result, "messages")
                              : NULL;
        g_autoptr(GString) out = g_string_new(NULL);
        g_string_append_printf(out, "mcp prompt %s %s\n", server_name, pname);
        for (guint i = 0; msgs && i < json_array_get_length(msgs); i++) {
            JsonObject *m = json_node_get_object(json_array_get_element(msgs, i));
            const char *role = jstr_opt(m, "role");
            JsonNode *cn = json_object_has_member(m, "content")
                               ? json_object_get_member(m, "content")
                               : NULL;
            const char *tx =
                (cn && JSON_NODE_HOLDS_OBJECT(cn)) ? jstr_opt(json_node_get_object(cn), "text") : NULL;
            g_string_append_printf(out, "[%s] %s\n", role ? role : "user", tx ? tx : "");
        }
        *kind = "out";
        g_autofree char *esc = tools_escape_sigils(out->str);
        return g_strdup(esc);
    }

    return g_strdup_printf("mcp: unknown subcommand '%s' (use list, tools, call, resources, read, "
                           "prompts, prompt)",
                           sub);
}
