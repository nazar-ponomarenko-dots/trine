#include "lua_pack.h"
#include "llm.h"
#include "tools.h"
#include <curl/curl.h>
#include <errno.h>
#include <glib/gstdio.h>
#include <json-glib/json-glib.h>
#include <lauxlib.h>
#include <lua.h>
#include <lualib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    ToolContext *tc;
    const char *root_path;
    const char *pack_dir;
    const char *pack_name;
    gint64 deadline_us;
    volatile gint *cancel_flag;
} LuaExecCtx;

static const char REG_CTX_KEY = 'C';

static LuaExecCtx *get_exec_ctx(lua_State *L) {
    lua_pushlightuserdata(L, (void *)&REG_CTX_KEY);
    lua_rawget(L, LUA_REGISTRYINDEX);
    LuaExecCtx *ctx = (LuaExecCtx *)lua_touserdata(L, -1);
    lua_pop(L, 1);
    return ctx;
}

static void lua_watchdog_hook(lua_State *L, lua_Debug *ar) {
    (void)ar;
    LuaExecCtx *ctx = get_exec_ctx(L);
    if (!ctx) {
        return;
    }
    if (ctx->cancel_flag && g_atomic_int_get(ctx->cancel_flag)) {
        luaL_error(L, "execution cancelled");
    }
    if (ctx->deadline_us > 0 && g_get_monotonic_time() >= ctx->deadline_us) {
        luaL_error(L, "execution timed out");
    }
}

static char *resolve_lua_path(const LuaExecCtx *ctx, const char *p) {
    if (!p || !*p) {
        return g_strdup(ctx && ctx->root_path ? ctx->root_path : ".");
    }
    if (p[0] == '~' && (p[1] == '\0' || p[1] == '/' || p[1] == '\\')) {
        const char *home = g_get_home_dir();
        if (home && *home) {
            return g_strconcat(home, p + 1, NULL);
        }
    }
    if (g_path_is_absolute(p)) {
        return g_strdup(p);
    }
#ifdef _WIN32
    if (g_ascii_isalpha(p[0]) && p[1] == ':') {
        return g_strdup(p);
    }
#endif
    return g_build_filename(ctx && ctx->root_path ? ctx->root_path : ".", p, NULL);
}

// ---------- JSON <-> Lua conversion ----------

static void push_json_node(lua_State *L, JsonNode *node) {
    if (!node || JSON_NODE_HOLDS_NULL(node)) {
        lua_pushnil(L);
        return;
    }
    if (JSON_NODE_HOLDS_VALUE(node)) {
        GType vt = json_node_get_value_type(node);
        if (vt == G_TYPE_BOOLEAN) {
            lua_pushboolean(L, json_node_get_boolean(node) ? 1 : 0);
        } else if (vt == G_TYPE_INT64) {
            lua_pushnumber(L, (lua_Number)json_node_get_int(node));
        } else if (vt == G_TYPE_DOUBLE) {
            lua_pushnumber(L, (lua_Number)json_node_get_double(node));
        } else if (vt == G_TYPE_STRING) {
            const char *s = json_node_get_string(node);
            lua_pushstring(L, s ? s : "");
        } else {
            lua_pushnil(L);
        }
        return;
    }
    if (JSON_NODE_HOLDS_ARRAY(node)) {
        JsonArray *arr = json_node_get_array(node);
        guint n = json_array_get_length(arr);
        lua_createtable(L, (int)n, 0);
        for (guint i = 0; i < n; i++) {
            push_json_node(L, json_array_get_element(arr, i));
            lua_rawseti(L, -2, (int)(i + 1));
        }
        return;
    }
    if (JSON_NODE_HOLDS_OBJECT(node)) {
        JsonObject *obj = json_node_get_object(node);
        GList *members = json_object_get_members(obj);
        lua_newtable(L);
        for (GList *it = members; it; it = it->next) {
            const char *k = it->data;
            push_json_node(L, json_object_get_member(obj, k));
            lua_setfield(L, -2, k);
        }
        g_list_free(members);
        return;
    }
    lua_pushnil(L);
}

static void lua_to_json_builder(lua_State *L, int idx, JsonBuilder *b, int depth) {
    if (depth > 32) {
        json_builder_add_null_value(b);
        return;
    }
    if (idx < 0) {
        idx = lua_gettop(L) + idx + 1;
    }
    int t = lua_type(L, idx);
    switch (t) {
    case LUA_TNIL:
        json_builder_add_null_value(b);
        return;
    case LUA_TBOOLEAN:
        json_builder_add_boolean_value(b, lua_toboolean(L, idx) != 0);
        return;
    case LUA_TNUMBER: {
        double d = lua_tonumber(L, idx);
        gint64 iv = (gint64)d;
        if ((double)iv == d) {
            json_builder_add_int_value(b, iv);
        } else {
            json_builder_add_double_value(b, d);
        }
        return;
    }
    case LUA_TSTRING: {
        size_t len = 0;
        const char *s = lua_tolstring(L, idx, &len);
        g_autofree char *valid = g_utf8_make_valid(s ? s : "", (gssize)len);
        json_builder_add_string_value(b, valid);
        return;
    }
    case LUA_TTABLE: {
        // Detect dense 1..N array vs object
        size_t max_k = 0;
        size_t count = 0;
        bool is_array = true;
        lua_pushnil(L);
        while (lua_next(L, idx) != 0) {
            count++;
            if (lua_type(L, -2) == LUA_TNUMBER) {
                double k = lua_tonumber(L, -2);
                if (k >= 1 && k == (double)(size_t)k) {
                    if ((size_t)k > max_k) {
                        max_k = (size_t)k;
                    }
                } else {
                    is_array = false;
                }
            } else {
                is_array = false;
            }
            lua_pop(L, 1);
        }
        if (count == 0) {
            json_builder_begin_object(b);
            json_builder_end_object(b);
            return;
        }
        if (is_array && max_k == count) {
            json_builder_begin_array(b);
            for (size_t i = 1; i <= max_k; i++) {
                lua_rawgeti(L, idx, (int)i);
                lua_to_json_builder(L, -1, b, depth + 1);
                lua_pop(L, 1);
            }
            json_builder_end_array(b);
            return;
        }
        json_builder_begin_object(b);
        lua_pushnil(L);
        while (lua_next(L, idx) != 0) {
            g_autofree char *kstr = NULL;
            if (lua_type(L, -2) == LUA_TSTRING) {
                kstr = g_strdup(lua_tostring(L, -2));
            } else if (lua_type(L, -2) == LUA_TNUMBER) {
                kstr = g_strdup_printf("%g", lua_tonumber(L, -2));
            }
            if (kstr) {
                json_builder_set_member_name(b, kstr);
                lua_to_json_builder(L, -1, b, depth + 1);
            }
            lua_pop(L, 1);
        }
        json_builder_end_object(b);
        return;
    }
    default:
        json_builder_add_null_value(b);
        return;
    }
}

// ---------- `colo.*` Host Library ----------

static int l_colo_ok(lua_State *L) {
    const char *msg = luaL_optstring(L, 1, "");
    lua_createtable(L, 0, 2);
    lua_pushboolean(L, 1);
    lua_setfield(L, -2, "ok");
    lua_pushstring(L, msg);
    lua_setfield(L, -2, "output");
    return 1;
}

static int l_colo_err(lua_State *L) {
    const char *msg = luaL_optstring(L, 1, "error");
    lua_createtable(L, 0, 2);
    lua_pushboolean(L, 0);
    lua_setfield(L, -2, "ok");
    lua_pushstring(L, msg);
    lua_setfield(L, -2, "output");
    return 1;
}

static int l_colo_read(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *path = luaL_checkstring(L, 1);
    g_autofree char *full = resolve_lua_path(ctx, path);
    g_autofree char *contents = NULL;
    gsize len = 0;
    g_autoptr(GError) gerr = NULL;
    if (!g_file_get_contents(full, &contents, &len, &gerr)) {
        lua_pushnil(L);
        lua_pushstring(L, gerr ? gerr->message : "failed to read file");
        return 2;
    }
    lua_pushlstring(L, contents, len);
    return 1;
}

static int l_colo_write(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *path = luaL_checkstring(L, 1);
    size_t len = 0;
    const char *data = luaL_checklstring(L, 2, &len);
    g_autofree char *full = resolve_lua_path(ctx, path);
    g_autofree char *dir = g_path_get_dirname(full);
    if (dir && *dir) {
        g_mkdir_with_parents(dir, 0755);
    }
    g_autoptr(GError) gerr = NULL;
    if (!g_file_set_contents(full, data, (gssize)len, &gerr)) {
        lua_pushnil(L);
        lua_pushstring(L, gerr ? gerr->message : "failed to write file");
        return 2;
    }
    lua_pushboolean(L, 1);
    return 1;
}

static int l_colo_exists(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *path = luaL_checkstring(L, 1);
    g_autofree char *full = resolve_lua_path(ctx, path);
    lua_pushboolean(L, g_file_test(full, G_FILE_TEST_EXISTS) ? 1 : 0);
    return 1;
}

static int l_colo_list_dir(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *path = luaL_optstring(L, 1, ".");
    g_autofree char *full = resolve_lua_path(ctx, path);
    g_autoptr(GError) gerr = NULL;
    GDir *d = g_dir_open(full, 0, &gerr);
    if (!d) {
        lua_pushnil(L);
        lua_pushstring(L, gerr ? gerr->message : "cannot open directory");
        return 2;
    }
    lua_newtable(L);
    int idx = 1;
    const char *name;
    while ((name = g_dir_read_name(d)) != NULL) {
        lua_pushstring(L, name);
        lua_rawseti(L, -2, idx++);
    }
    g_dir_close(d);
    return 1;
}

static int l_colo_env(lua_State *L) {
    const char *key = luaL_checkstring(L, 1);
    const char *val = g_getenv(key);
    if (val) {
        lua_pushstring(L, val);
    } else {
        lua_pushnil(L);
    }
    return 1;
}

static int l_colo_exec(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *cmd = luaL_checkstring(L, 1);
    const char *cwd = (ctx && ctx->root_path && *ctx->root_path) ? ctx->root_path : ".";
#ifdef _WIN32
    char *argv[] = {"cmd.exe", "/c", (char *)cmd, NULL};
#else
    char *argv[] = {"/bin/sh", "-c", (char *)cmd, NULL};
#endif
    g_autofree char *out = NULL;
    g_autofree char *err = NULL;
    gint status = 0;
    g_autoptr(GError) gerr = NULL;
    bool spawned = g_spawn_sync(cwd, argv, NULL, G_SPAWN_SEARCH_PATH, NULL, NULL, &out, &err,
                                &status, &gerr);
    int exit_code = -1;
    if (spawned) {
        g_autoptr(GError) werr = NULL;
        if (g_spawn_check_wait_status(status, &werr)) {
            exit_code = 0;
        } else {
            exit_code = werr ? werr->code : 1;
        }
    }
    g_autoptr(GString) combined = g_string_new(NULL);
    if (out && *out) {
        g_string_append(combined, out);
    }
    if (err && *err) {
        if (combined->len && combined->str[combined->len - 1] != '\n') {
            g_string_append_c(combined, '\n');
        }
        g_string_append(combined, err);
    }
    if (!spawned && gerr) {
        g_string_append(combined, gerr->message);
    }

    lua_createtable(L, 0, 4);
    lua_pushinteger(L, exit_code);
    lua_setfield(L, -2, "exit_code");
    lua_pushboolean(L, exit_code == 0 ? 1 : 0);
    lua_setfield(L, -2, "ok");
    lua_pushstring(L, combined->str);
    lua_setfield(L, -2, "output");
    lua_pushstring(L, out ? out : "");
    lua_setfield(L, -2, "stdout");
    lua_pushstring(L, err ? err : "");
    lua_setfield(L, -2, "stderr");
    return 1;
}

static size_t lua_curl_write_cb(char *ptr, size_t size, size_t nmemb, void *ud) {
    GString *buf = ud;
    size_t n = size * nmemb;
    if (buf->len + n > 1024 * 1024) {
        n = buf->len < 1024 * 1024 ? (1024 * 1024 - buf->len) : 0;
    }
    if (n > 0) {
        g_string_append_len(buf, ptr, (gssize)n);
    }
    return size * nmemb;
}

static int l_colo_http(lua_State *L) {
    const char *method = luaL_checkstring(L, 1);
    const char *url = luaL_checkstring(L, 2);
    size_t body_len = 0;
    const char *body = lua_isstring(L, 3) ? lua_tolstring(L, 3, &body_len) : NULL;

    CURL *curl = curl_easy_init();
    if (!curl) {
        lua_createtable(L, 0, 3);
        lua_pushinteger(L, 0);
        lua_setfield(L, -2, "status");
        lua_pushboolean(L, 0);
        lua_setfield(L, -2, "ok");
        lua_pushstring(L, "curl init failed");
        lua_setfield(L, -2, "error");
        return 1;
    }

    llm_configure_curl_ssl(curl);
    g_autoptr(GString) resp = g_string_new(NULL);
    struct curl_slist *hdrs = NULL;
    if (lua_istable(L, 4)) {
        lua_pushnil(L);
        while (lua_next(L, 4) != 0) {
            if (lua_type(L, -2) == LUA_TSTRING && lua_type(L, -1) == LUA_TSTRING) {
                g_autofree char *line =
                    g_strdup_printf("%s: %s", lua_tostring(L, -2), lua_tostring(L, -1));
                hdrs = curl_slist_append(hdrs, line);
            }
            lua_pop(L, 1);
        }
    }

    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, method);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 25L);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, lua_curl_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, resp);
    if (hdrs) {
        curl_easy_setopt(curl, CURLOPT_HTTPHEADER, hdrs);
    }
    if (body) {
        curl_easy_setopt(curl, CURLOPT_POSTFIELDS, body);
        curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)body_len);
    }

    CURLcode rc = curl_easy_perform(curl);
    long status = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    if (hdrs) {
        curl_slist_free_all(hdrs);
    }
    curl_easy_cleanup(curl);

    lua_createtable(L, 0, 4);
    lua_pushinteger(L, (lua_Integer)status);
    lua_setfield(L, -2, "status");
    lua_pushboolean(L, (rc == CURLE_OK && status >= 200 && status < 300) ? 1 : 0);
    lua_setfield(L, -2, "ok");
    lua_pushlstring(L, resp->str, resp->len);
    lua_setfield(L, -2, "body");
    if (rc != CURLE_OK) {
        lua_pushstring(L, curl_easy_strerror(rc));
        lua_setfield(L, -2, "error");
    }
    return 1;
}

// Convert any Lua value (including bare scalars) into an owned JsonNode.
// JsonBuilder refuses top-level scalars, so wrap the value in a temporary array.
static JsonNode *lua_value_to_json_node(lua_State *L, int idx) {
    g_autoptr(JsonBuilder) b = json_builder_new();
    json_builder_begin_array(b);
    lua_to_json_builder(L, idx, b, 0);
    json_builder_end_array(b);
    g_autoptr(JsonNode) root = json_builder_get_root(b);
    if (!root || !JSON_NODE_HOLDS_ARRAY(root)) {
        return json_node_new(JSON_NODE_NULL);
    }
    JsonArray *arr = json_node_get_array(root);
    if (json_array_get_length(arr) == 0) {
        return json_node_new(JSON_NODE_NULL);
    }
    return json_node_copy(json_array_get_element(arr, 0));
}

static int l_colo_json_encode(lua_State *L) {
    g_autoptr(JsonGenerator) gen = json_generator_new();
    g_autoptr(JsonNode) root = lua_value_to_json_node(L, 1);
    json_generator_set_root(gen, root);
    g_autofree char *s = json_generator_to_data(gen, NULL);
    lua_pushstring(L, s ? s : "null");
    return 1;
}

static int l_colo_json_decode(lua_State *L) {
    size_t len = 0;
    const char *s = luaL_checklstring(L, 1, &len);
    g_autoptr(JsonParser) parser = json_parser_new();
    g_autoptr(GError) gerr = NULL;
    if (!json_parser_load_from_data(parser, s, (gssize)len, &gerr)) {
        lua_pushnil(L);
        lua_pushstring(L, gerr ? gerr->message : "invalid JSON");
        return 2;
    }
    push_json_node(L, json_parser_get_root(parser));
    return 1;
}

static char *pack_state_path(const LuaExecCtx *ctx) {
    const char *pname = (ctx && ctx->pack_name && *ctx->pack_name) ? ctx->pack_name : "default";
    g_autofree char *safe = g_strdup(pname);
    for (char *p = safe; *p; p++) {
        if (!g_ascii_isalnum(*p) && *p != '_' && *p != '-') {
            *p = '_';
        }
    }
    const char *xdg_state = g_getenv("XDG_STATE_HOME");
    const char *state_base = (xdg_state && *xdg_state) ? xdg_state : g_get_user_state_dir();
    g_autofree char *dir = g_build_filename(state_base, "colosseum", "pack-state", NULL);
    g_mkdir_with_parents(dir, 0700);
    return g_strdup_printf("%s/%s.json", dir, safe);
}

static int l_colo_state_get(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *key = luaL_checkstring(L, 1);
    g_autofree char *path = pack_state_path(ctx);
    g_autofree char *data = NULL;
    gsize len = 0;
    if (!g_file_get_contents(path, &data, &len, NULL) || !data || !len) {
        lua_pushnil(L);
        return 1;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!json_parser_load_from_data(parser, data, (gssize)len, NULL)) {
        lua_pushnil(L);
        return 1;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        lua_pushnil(L);
        return 1;
    }
    JsonObject *obj = json_node_get_object(root);
    if (!json_object_has_member(obj, key)) {
        lua_pushnil(L);
        return 1;
    }
    push_json_node(L, json_object_get_member(obj, key));
    return 1;
}

static int l_colo_state_set(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *key = luaL_checkstring(L, 1);
    g_autofree char *path = pack_state_path(ctx);

    g_autoptr(JsonParser) parser = json_parser_new();
    JsonObject *obj = NULL;
    g_autofree char *data = NULL;
    gsize len = 0;
    if (g_file_get_contents(path, &data, &len, NULL) && data && len > 0 &&
        json_parser_load_from_data(parser, data, (gssize)len, NULL)) {
        JsonNode *root = json_parser_get_root(parser);
        if (root && JSON_NODE_HOLDS_OBJECT(root)) {
            obj = json_object_ref(json_node_get_object(root));
        }
    }
    if (!obj) {
        obj = json_object_new();
    }

    if (lua_isnoneornil(L, 2)) {
        json_object_remove_member(obj, key);
    } else {
        json_object_set_member(obj, key, lua_value_to_json_node(L, 2));
    }

    JsonNode *out_root = json_node_new(JSON_NODE_OBJECT);
    json_node_take_object(out_root, obj);
    g_autoptr(JsonGenerator) gen = json_generator_new();
    json_generator_set_root(gen, out_root);
    g_autofree char *serialized = json_generator_to_data(gen, NULL);
    json_node_free(out_root);

    bool ok = serialized && g_file_set_contents_full(path, serialized, -1,
                                                     G_FILE_SET_CONTENTS_CONSISTENT, 0600, NULL);
    lua_pushboolean(L, ok ? 1 : 0);
    return 1;
}

static int l_colo_attach_image(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    const char *src = luaL_checkstring(L, 1);
    const char *detail = lua_isstring(L, 2) ? lua_tostring(L, 2) : NULL;
    if (!ctx || !ctx->tc) {
        lua_pushnil(L);
        lua_pushstring(L, "image attachment unavailable in this context");
        return 2;
    }
    g_autofree char *resolved = NULL;
    const char *target = src;
    if (!g_str_has_prefix(src, "data:image/") && !g_str_has_prefix(src, "https://") &&
        !g_str_has_prefix(src, "http://")) {
        resolved = resolve_lua_path(ctx, src);
        target = resolved;
    }
    char err[256] = {0};
    if (!tool_context_attach_image(ctx->tc, target, detail, err, sizeof err)) {
        lua_pushnil(L);
        lua_pushstring(L, *err ? err : "failed to attach image");
        return 2;
    }
    lua_pushboolean(L, 1);
    return 1;
}

static int l_colo_attach_image_bytes(lua_State *L) {
    LuaExecCtx *ctx = get_exec_ctx(L);
    size_t len = 0;
    const char *data = luaL_checklstring(L, 1, &len);
    const char *hint = lua_isstring(L, 2) ? lua_tostring(L, 2) : "image/png";
    const char *detail = lua_isstring(L, 3) ? lua_tostring(L, 3) : NULL;
    if (!ctx || !ctx->tc) {
        lua_pushnil(L);
        lua_pushstring(L, "image attachment unavailable in this context");
        return 2;
    }
    char err[256] = {0};
    if (!tool_context_attach_image_bytes(ctx->tc, (const unsigned char *)data, len, hint, detail,
                                         err, sizeof err)) {
        lua_pushnil(L);
        lua_pushstring(L, *err ? err : "failed to attach image bytes");
        return 2;
    }
    lua_pushboolean(L, 1);
    return 1;
}

static void register_colo_lib(lua_State *L, LuaExecCtx *ctx) {
    lua_pushlightuserdata(L, (void *)&REG_CTX_KEY);
    lua_pushlightuserdata(L, ctx);
    lua_rawset(L, LUA_REGISTRYINDEX);

    static const luaL_Reg funcs[] = {
        {"ok", l_colo_ok},
        {"err", l_colo_err},
        {"read", l_colo_read},
        {"write", l_colo_write},
        {"exists", l_colo_exists},
        {"list_dir", l_colo_list_dir},
        {"env", l_colo_env},
        {"exec", l_colo_exec},
        {"http", l_colo_http},
        {"json_encode", l_colo_json_encode},
        {"json_decode", l_colo_json_decode},
        {"state_get", l_colo_state_get},
        {"state_set", l_colo_state_set},
        {"attach_image", l_colo_attach_image},
        {"attach_image_bytes", l_colo_attach_image_bytes},
        {NULL, NULL},
    };
    lua_newtable(L);
    for (const luaL_Reg *f = funcs; f->name; f++) {
        lua_pushcfunction(L, f->func);
        lua_setfield(L, -2, f->name);
    }
    lua_setglobal(L, "colo");

    // Prepend addon directory to package.path so folder-based addons can require() sibling modules.
    if (ctx && ctx->pack_dir && *ctx->pack_dir) {
        lua_getglobal(L, "package");
        if (lua_istable(L, -1)) {
            lua_getfield(L, -1, "path");
            const char *old = lua_tostring(L, -1);
            g_autofree char *next = g_strdup_printf("%s/?.lua;%s/?/init.lua;%s", ctx->pack_dir,
                                                    ctx->pack_dir, old ? old : "");
            lua_pop(L, 1);
            lua_pushstring(L, next);
            lua_setfield(L, -2, "path");
        }
        lua_pop(L, 1);
    }
}

static void push_ctx_table(lua_State *L, const CommandSpec *spec, const char *root_path,
                           const char *argument, const char *body) {
    lua_createtable(L, 0, 5);
    lua_pushstring(L, (spec && spec->name) ? spec->name : "");
    lua_setfield(L, -2, "command");
    lua_pushstring(L, (spec && spec->pack_name) ? spec->pack_name : "");
    lua_setfield(L, -2, "pack");
    lua_pushstring(L, argument ? argument : "");
    lua_setfield(L, -2, "arg");
    lua_pushstring(L, body ? body : "");
    lua_setfield(L, -2, "body");
    lua_pushstring(L, root_path ? root_path : ".");
    lua_setfield(L, -2, "root");
}

// ---------- Pack Manifest Loader (*.lua / <dir>/pack.lua) ----------

static char *lua_field_dup_str(lua_State *L, int tbl_idx, const char *field) {
    lua_getfield(L, tbl_idx, field);
    char *out = lua_isstring(L, -1) ? g_strdup(lua_tostring(L, -1)) : NULL;
    lua_pop(L, 1);
    return out;
}

static bool lua_field_bool(lua_State *L, int tbl_idx, const char *field, bool def) {
    lua_getfield(L, tbl_idx, field);
    bool res = lua_isnil(L, -1) ? def : (lua_toboolean(L, -1) != 0);
    lua_pop(L, 1);
    return res;
}

static int lua_field_int(lua_State *L, int tbl_idx, const char *field, int def) {
    lua_getfield(L, tbl_idx, field);
    int res = lua_isnumber(L, -1) ? (int)lua_tointeger(L, -1) : def;
    lua_pop(L, 1);
    return res;
}

static char *lua_field_csv_or_str(lua_State *L, int tbl_idx, const char *field) {
    lua_getfield(L, tbl_idx, field);
    char *out = NULL;
    if (lua_isstring(L, -1)) {
        out = g_strdup(lua_tostring(L, -1));
    } else if (lua_istable(L, -1)) {
        int tidx = lua_gettop(L);
        GString *s = g_string_new(NULL);
        size_t n = lua_objlen(L, tidx);
        for (size_t i = 1; i <= n; i++) {
            lua_rawgeti(L, tidx, (int)i);
            if (lua_isstring(L, -1)) {
                const char *v = lua_tostring(L, -1);
                if (v && *v) {
                    g_string_append_printf(s, "%s%s", s->len ? "," : "", v);
                }
            }
            lua_pop(L, 1);
        }
        out = g_string_free(s, false);
    }
    lua_pop(L, 1);
    return out;
}

static bool lua_field_present(lua_State *L, int tbl_idx, const char *field) {
    lua_getfield(L, tbl_idx, field);
    bool present = !lua_isnil(L, -1);
    lua_pop(L, 1);
    return present;
}

static void register_lua_cmd_from_table(lua_State *L, int cmd_idx, const char *cname,
                                        ProtocolProfile *p, const char *pack_name,
                                        const char *pack_file, bool pack_enabled) {
    if (!cname || !*cname || !profile_valid_slug(cname) || !lua_istable(L, cmd_idx)) {
        return;
    }
    g_autofree char *sig = lua_field_dup_str(L, cmd_idx, "signature");
    g_autofree char *desc = lua_field_dup_str(L, cmd_idx, "description");
    g_autofree char *handler = lua_field_dup_str(L, cmd_idx, "handler");
    g_autofree char *webhook = lua_field_dup_str(L, cmd_idx, "webhook");
    g_autofree char *exec_cmd = lua_field_dup_str(L, cmd_idx, "exec");
    g_autofree char *reply = lua_field_dup_str(L, cmd_idx, "reply");
    bool hdr = lua_field_bool(L, cmd_idx, "header", true);
    bool body = lua_field_bool(L, cmd_idx, "body", false);
    bool en = pack_enabled && lua_field_bool(L, cmd_idx, "enabled", true);
    int timeout = lua_field_int(L, cmd_idx, "timeout", 30);
    if (timeout <= 0 || timeout > 600) {
        timeout = 30;
    }

    lua_getfield(L, cmd_idx, "run");
    bool has_run = lua_isfunction(L, -1);
    lua_pop(L, 1);

    CustomCommandHandler hkind = CMD_HANDLER_LUA;
    g_autofree char *target = NULL;
    if (webhook && *webhook) {
        hkind = CMD_HANDLER_WEBHOOK;
        target = g_strdup(webhook);
    } else if (exec_cmd && *exec_cmd) {
        hkind = CMD_HANDLER_EXEC;
        target = g_strdup(exec_cmd);
    } else if (handler && (g_ascii_strcasecmp(handler, "event") == 0 ||
                           g_ascii_strcasecmp(handler, "log") == 0 ||
                           g_ascii_strcasecmp(handler, "none") == 0)) {
        hkind = CMD_HANDLER_EVENT;
        target = g_strdup(reply ? reply : "");
    } else if (handler && g_ascii_strcasecmp(handler, "external") == 0) {
        hkind = CMD_HANDLER_EXTERNAL;
        target = g_strdup("");
    } else if (!has_run) {
        // Scriptless declarative command inside a Lua pack (no run() function required).
        hkind = CMD_HANDLER_EVENT;
        target = g_strdup(reply ? reply : "");
    } else {
        hkind = CMD_HANDLER_LUA;
        target = g_strdup_printf("file:%s#%s", pack_file, cname);
    }
    profile_add_pack_command(p, pack_name, cname, sig, desc, hdr, body, hkind, target, timeout, en);
}

bool lua_pack_load_file(ProtocolProfile *p, const char *path, char *err, size_t err_size) {
    if (!p || !path || !*path) {
        if (err && err_size) {
            snprintf(err, err_size, "invalid lua pack path");
        }
        return false;
    }
    lua_State *L = luaL_newstate();
    if (!L) {
        if (err && err_size) {
            snprintf(err, err_size, "failed to allocate LuaJIT state");
        }
        return false;
    }
    luaL_openlibs(L);
    g_autofree char *pack_dir = g_path_get_dirname(path);
    LuaExecCtx ctx = {
        .root_path = pack_dir,
        .pack_dir = pack_dir,
        .deadline_us = g_get_monotonic_time() + 5 * G_USEC_PER_SEC,
        .cancel_flag = NULL,
    };
    register_colo_lib(L, &ctx);
    lua_sethook(L, lua_watchdog_hook, LUA_MASKCOUNT, 10000);

    if (luaL_loadfile(L, path) != 0 || lua_pcall(L, 0, 1, 0) != 0) {
        const char *lerr = lua_tostring(L, -1);
        if (err && err_size) {
            snprintf(err, err_size, "Lua pack error: %s", lerr ? lerr : "unknown");
        }
        lua_close(L);
        return false;
    }
    if (!lua_istable(L, -1)) {
        if (err && err_size) {
            snprintf(err, err_size, "Lua pack '%s' must return a manifest table", path);
        }
        lua_close(L);
        return false;
    }
    int root_idx = lua_gettop(L);

    g_autofree char *name = lua_field_dup_str(L, root_idx, "name");
    if (!name || !*name) {
        g_autofree char *base = g_path_get_basename(path);
        if (g_ascii_strcasecmp(base, "pack.lua") == 0 ||
            g_ascii_strcasecmp(base, "persona.lua") == 0) {
            g_autofree char *pbase = g_path_get_basename(pack_dir);
            g_free(name);
            name = g_strdup(pbase);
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
            snprintf(err, err_size, "invalid Lua pack name '%s'", name);
        }
        lua_close(L);
        return false;
    }
    PackInfo *existing = profile_find_pack(p, name);
    if (existing && existing->builtin) {
        if (err && err_size) {
            snprintf(err, err_size, "Lua pack cannot reuse built-in name '%s'", name);
        }
        lua_close(L);
        return false;
    }

    g_autofree char *desc = lua_field_dup_str(L, root_idx, "description");
    g_autofree char *instr = lua_field_dup_str(L, root_idx, "instructions");
    bool default_persona = profile_path_is_persona_dir(path);
    bool is_persona = lua_field_present(L, root_idx, "persona")
                          ? lua_field_bool(L, root_idx, "persona", default_persona)
                          : default_persona;
    bool enabled = lua_field_present(L, root_idx, "enabled")
                       ? lua_field_bool(L, root_idx, "enabled", !is_persona)
                       : !is_persona;

    PackInfo *pk =
        profile_upsert_custom_pack(p, name, desc ? desc : "", instr ? instr : "", enabled, path);
    if (pk) {
        g_autofree char *aname = lua_field_dup_str(L, root_idx, "agent_name");
        g_autofree char *arole = lua_field_dup_str(L, root_idx, "role");
        g_autofree char *sprompt = lua_field_dup_str(L, root_idx, "system_prompt");
        bool rprompt = lua_field_bool(L, root_idx, "replace_prompt", false);
        bool has_scr = lua_field_present(L, root_idx, "scratch");
        bool scr_en = has_scr ? lua_field_bool(L, root_idx, "scratch", false) : false;
        g_autofree char *ppacks = lua_field_csv_or_str(L, root_idx, "packs");
        g_autofree char *fen = lua_field_csv_or_str(L, root_idx, "enable_packs");
        if (!fen) {
            fen = lua_field_csv_or_str(L, root_idx, "force_enable_packs");
        }
        g_autofree char *fdis = lua_field_csv_or_str(L, root_idx, "disable_packs");
        if (!fdis) {
            fdis = lua_field_csv_or_str(L, root_idx, "force_disable_packs");
        }
        g_autofree char *penable = lua_field_csv_or_str(L, root_idx, "enable");
        g_autofree char *pdisable = lua_field_csv_or_str(L, root_idx, "disable");
        int wake_iv = lua_field_int(L, root_idx, "wake_interval", 0);
        g_autofree char *wprompt = lua_field_dup_str(L, root_idx, "wake_prompt");
        lua_getfield(L, root_idx, "watch");
        bool has_watch = lua_isfunction(L, -1);
        lua_pop(L, 1);
        int watch_iv = lua_field_int(L, root_idx, "watch_interval", has_watch ? 30 : 0);
        profile_set_pack_persona(pk, is_persona, aname, arole, sprompt, rprompt, has_scr, scr_en,
                                 ppacks, penable, pdisable, wake_iv, wprompt, has_watch, watch_iv);
        profile_set_pack_forced_packs(pk, fen, fdis);
    }
    profile_clear_pack_commands(p, name);
    profile_clear_pack_skills(p, name);

    lua_getfield(L, root_idx, "commands");
    if (lua_istable(L, -1)) {
        int cmds_idx = lua_gettop(L);
        // Support both map form commands = { foo = { ... } } and array form commands = { { name="foo", ... } }
        lua_pushnil(L);
        while (lua_next(L, cmds_idx) != 0) {
            int val_idx = lua_gettop(L);
            if (lua_istable(L, val_idx)) {
                g_autofree char *explicit_name = lua_field_dup_str(L, val_idx, "name");
                const char *cname = explicit_name;
                if ((!cname || !*cname) && lua_type(L, -2) == LUA_TSTRING) {
                    cname = lua_tostring(L, -2);
                }
                if (cname && *cname) {
                    register_lua_cmd_from_table(L, val_idx, cname, p, name, path, enabled);
                }
            }
            lua_pop(L, 1);
        }
    }
    lua_pop(L, 1);

    // Optional bundled skills in unified Claude SKILL.md format (YAML frontmatter name:/description:):
    //   skills = { [[---\nname: risk-rules\ndescription: ...\n---\n\n# Guide\n...]] }
    //   skills = { { file = "skills/risk-rules/SKILL.md" } }
    // Also supports keyed forms (legacy & convenience):
    //   skills = { ["risk-rules"] = [[...]] }
    //   skills = { ["risk-rules"] = { summary = "...", body = [[...]] } }
    lua_getfield(L, root_idx, "skills");
    if (lua_istable(L, -1)) {
        int skills_idx = lua_gettop(L);
        lua_pushnil(L);
        while (lua_next(L, skills_idx) != 0) {
            int val_idx = lua_gettop(L);
            int ktype = lua_type(L, -2);
            const char *key_name = (ktype == LUA_TSTRING) ? lua_tostring(L, -2) : NULL;
            if (ktype == LUA_TSTRING || ktype == LUA_TNUMBER) {
                g_autofree char *sum = NULL;
                g_autofree char *sbody = NULL;
                if (lua_isstring(L, val_idx)) {
                    sbody = g_strdup(lua_tostring(L, val_idx));
                } else if (lua_istable(L, val_idx)) {
                    sum = lua_field_dup_str(L, val_idx, "summary");
                    if (!sum) {
                        sum = lua_field_dup_str(L, val_idx, "description");
                    }
                    sbody = lua_field_dup_str(L, val_idx, "body");
                    g_autofree char *sfile = lua_field_dup_str(L, val_idx, "file");
                    if ((!sbody || !*sbody) && sfile && *sfile) {
                        g_autofree char *fp =
                            g_path_is_absolute(sfile)
                                ? g_strdup(sfile)
                                : g_build_filename(pack_dir, sfile, NULL);
                        g_free(sbody);
                        sbody = NULL;
                        g_file_get_contents(fp, &sbody, NULL, NULL);
                    }
                }
                if (sbody && *sbody) {
                    g_autofree char *fm_name = NULL;
                    profile_parse_skill_markdown(sbody, &fm_name, NULL);
                    const char *use_name =
                        (fm_name && *fm_name)
                            ? fm_name
                            : ((key_name && profile_valid_skill_name(key_name)) ? key_name : NULL);
                    if (use_name && *use_name) {
                        profile_add_addon_skill(p, name, use_name, sum ? sum : "", sbody);
                    }
                }
            }
            lua_pop(L, 1);
        }
    }
    lua_pop(L, 1);

    lua_close(L);
    return true;
}

bool lua_pack_set_file_enabled(const char *path, bool enabled) {
    if (!path || !*path || !g_str_has_suffix(path, ".lua")) {
        return false;
    }
    g_autofree char *src = NULL;
    if (!g_file_get_contents(path, &src, NULL, NULL) || !src) {
        return false;
    }
    g_autoptr(GRegex) re =
        g_regex_new("(\\benabled\\s*=\\s*)(true|false)", 0, 0, NULL);
    g_autofree char *rep = g_strdup_printf("\\1%s", enabled ? "true" : "false");
    if (g_regex_match(re, src, 0, NULL)) {
        g_autofree char *updated = g_regex_replace(re, src, -1, 0, rep, 0, NULL);
        if (updated) {
            return g_file_set_contents_full(path, updated, -1, G_FILE_SET_CONTENTS_CONSISTENT,
                                            0600, NULL);
        }
    }
    return false;
}

// ---------- Lua Command Execution ----------

static void attach_lua_images_field(lua_State *L, int tbl_idx, LuaExecCtx *ctx) {
    if (!ctx || !ctx->tc) {
        return;
    }
    lua_getfield(L, tbl_idx, "images");
    if (!lua_istable(L, -1)) {
        lua_pop(L, 1);
        return;
    }
    int arr_idx = lua_gettop(L);
    size_t n = MIN(lua_objlen(L, arr_idx), (size_t)4);
    for (size_t i = 1; i <= n; i++) {
        lua_rawgeti(L, arr_idx, (int)i);
        if (lua_isstring(L, -1)) {
            const char *s = lua_tostring(L, -1);
            if (s && *s) {
                g_autofree char *res = NULL;
                const char *tgt = s;
                if (!g_str_has_prefix(s, "data:image/") && !g_str_has_prefix(s, "https://") &&
                    !g_str_has_prefix(s, "http://")) {
                    res = resolve_lua_path(ctx, s);
                    tgt = res;
                }
                tool_context_attach_image(ctx->tc, tgt, NULL, NULL, 0);
            }
        } else if (lua_istable(L, -1)) {
            int item_idx = lua_gettop(L);
            g_autofree char *detail = lua_field_dup_str(L, item_idx, "detail");
            lua_getfield(L, item_idx, "bytes");
            if (lua_isstring(L, -1)) {
                size_t blen = 0;
                const char *bdata = lua_tolstring(L, -1, &blen);
                g_autofree char *mime = lua_field_dup_str(L, item_idx, "mime");
                tool_context_attach_image_bytes(ctx->tc, (const unsigned char *)bdata, blen,
                                                mime ? mime : "image/png", detail, NULL, 0);
                lua_pop(L, 1);
            } else {
                lua_pop(L, 1);
                g_autofree char *url = lua_field_dup_str(L, item_idx, "url");
                if (!url) {
                    url = lua_field_dup_str(L, item_idx, "path");
                }
                if (url && *url) {
                    g_autofree char *res = NULL;
                    const char *tgt = url;
                    if (!g_str_has_prefix(url, "data:image/") &&
                        !g_str_has_prefix(url, "https://") &&
                        !g_str_has_prefix(url, "http://")) {
                        res = resolve_lua_path(ctx, url);
                        tgt = res;
                    }
                    tool_context_attach_image(ctx->tc, tgt, detail, NULL, 0);
                }
            }
        }
        lua_pop(L, 1);
    }
    lua_pop(L, 1);
}

static char *extract_lua_return(lua_State *L, int base_top, const char **kind) {
    int nret = lua_gettop(L) - base_top;
    if (nret <= 0) {
        *kind = "out";
        return g_strdup("");
    }
    int first = base_top + 1;
    // Form 1: colo.ok("...") / colo.err("...") table { ok = bool, output = string, images = {...} }
    if (lua_istable(L, first)) {
        attach_lua_images_field(L, first, get_exec_ctx(L));
        lua_getfield(L, first, "ok");
        bool has_ok = !lua_isnil(L, -1);
        bool ok_val = lua_toboolean(L, -1) != 0;
        lua_pop(L, 1);

        lua_getfield(L, first, "output");
        const char *out_s = lua_isstring(L, -1) ? lua_tostring(L, -1) : NULL;
        g_autofree char *out_dup = out_s ? g_strdup(out_s) : NULL;
        lua_pop(L, 1);

        lua_getfield(L, first, "error");
        const char *err_s = lua_isstring(L, -1) ? lua_tostring(L, -1) : NULL;
        g_autofree char *err_dup = err_s ? g_strdup(err_s) : NULL;
        lua_pop(L, 1);

        if (has_ok || out_dup || err_dup) {
            *kind = (has_ok && !ok_val) || (!has_ok && err_dup && !out_dup) ? "err" : "out";
            const char *msg = (((*kind)[0] == 'e') && err_dup) ? err_dup : (out_dup ? out_dup : "");
            return g_strdup(msg);
        }
        // Arbitrary table -> JSON encode for clean output to the agent
        g_autoptr(JsonBuilder) b = json_builder_new();
        lua_to_json_builder(L, first, b, 0);
        g_autoptr(JsonGenerator) gen = json_generator_new();
        g_autoptr(JsonNode) root = json_builder_get_root(b);
        json_generator_set_root(gen, root);
        *kind = "out";
        char *js = json_generator_to_data(gen, NULL);
        return js ? js : g_strdup("{}");
    }
    // Form 2: return false/nil, "error message"
    if (lua_isnil(L, first) || (lua_isboolean(L, first) && !lua_toboolean(L, first))) {
        *kind = "err";
        if (nret >= 2 && lua_isstring(L, first + 1)) {
            return g_strdup(lua_tostring(L, first + 1));
        }
        return g_strdup("command returned error");
    }
    // Form 3: return true, "output"
    if (lua_isboolean(L, first) && lua_toboolean(L, first)) {
        *kind = "out";
        if (nret >= 2 && lua_isstring(L, first + 1)) {
            return g_strdup(lua_tostring(L, first + 1));
        }
        return g_strdup("ok");
    }
    // Form 4: return "output string" (or number)
    *kind = "out";
    size_t len = 0;
    const char *s = lua_tolstring(L, first, &len);
    return s ? g_strndup(s, len) : g_strdup("");
}

char *lua_pack_execute(ToolContext *tc, const CommandSpec *spec, const char *root_path,
                       const char *argument, const char *body, volatile gint *cancel_flag,
                       const char **kind) {
    *kind = "err";
    const char *cname = (spec && spec->name) ? spec->name : "lua";
    const char *target = (spec && spec->handler_target) ? spec->handler_target : "";
    if (!*target) {
        return g_strdup_printf("%s: missing Lua handler script", cname);
    }

    lua_State *L = luaL_newstate();
    if (!L) {
        return g_strdup_printf("%s: failed to create LuaJIT state", cname);
    }
    luaL_openlibs(L);

    g_autofree char *pack_dir = NULL;
    if (g_str_has_prefix(target, "file:")) {
        const char *pstart = target + 5;
        const char *hash = strrchr(pstart, '#');
        g_autofree char *fpath = hash ? g_strndup(pstart, (size_t)(hash - pstart)) : g_strdup(pstart);
        pack_dir = g_path_get_dirname(fpath);
    } else if (g_str_has_prefix(target, "script:")) {
        pack_dir = g_path_get_dirname(target + 7);
    } else {
        pack_dir = g_strdup(root_path ? root_path : ".");
    }

    int timeout_sec = (spec && spec->timeout_sec > 0) ? spec->timeout_sec : 30;
    LuaExecCtx ctx = {
        .tc = tc,
        .root_path = (root_path && *root_path) ? root_path : ".",
        .pack_dir = pack_dir,
        .pack_name = (spec && spec->pack_name) ? spec->pack_name : cname,
        .deadline_us = g_get_monotonic_time() + (gint64)timeout_sec * G_USEC_PER_SEC,
        .cancel_flag = cancel_flag,
    };
    register_colo_lib(L, &ctx);
    lua_sethook(L, lua_watchdog_hook, LUA_MASKCOUNT, 10000);

    // Expose global `ctx` for inline chunks and scripts alike.
    push_ctx_table(L, spec, ctx.root_path, argument, body);
    lua_setglobal(L, "ctx");

    g_autofree char *raw_out = NULL;
    const char *res_kind = "err";

    if (g_str_has_prefix(target, "file:")) {
        const char *pstart = target + 5;
        const char *hash = strrchr(pstart, '#');
        g_autofree char *fpath = hash ? g_strndup(pstart, (size_t)(hash - pstart)) : g_strdup(pstart);
        const char *fn_key = (hash && hash[1]) ? hash + 1 : cname;

        if (luaL_loadfile(L, fpath) != 0 || lua_pcall(L, 0, 1, 0) != 0) {
            raw_out = g_strdup_printf("lua error: %s", lua_tostring(L, -1));
            goto finish;
        }
        if (!lua_istable(L, -1)) {
            raw_out = g_strdup("lua pack did not return a table");
            goto finish;
        }
        lua_getfield(L, -1, "commands");
        if (!lua_istable(L, -1)) {
            raw_out = g_strdup("lua pack missing 'commands' table");
            goto finish;
        }
        int cmds_idx = lua_gettop(L);
        bool found_fn = false;
        // Direct lookup commands[fn_key].run
        lua_getfield(L, cmds_idx, fn_key);
        if (lua_istable(L, -1)) {
            lua_getfield(L, -1, "run");
            if (lua_isfunction(L, -1)) {
                found_fn = true;
            } else {
                lua_pop(L, 2);
            }
        } else {
            lua_pop(L, 1);
        }
        // Fallback: array form commands = { { name = fn_key, run = function(ctx) ... end } }
        if (!found_fn) {
            lua_pushnil(L);
            while (lua_next(L, cmds_idx) != 0) {
                if (lua_istable(L, -1)) {
                    g_autofree char *en = lua_field_dup_str(L, -1, "name");
                    if (en && g_str_equal(en, fn_key)) {
                        lua_getfield(L, -1, "run");
                        if (lua_isfunction(L, -1)) {
                            found_fn = true;
                            break;
                        }
                        lua_pop(L, 1);
                    }
                }
                lua_pop(L, 1);
            }
        }
        if (!found_fn) {
            raw_out = g_strdup_printf("lua pack command '%s' missing run(ctx) function", fn_key);
            goto finish;
        }
        int base_top = lua_gettop(L) - 1;
        push_ctx_table(L, spec, ctx.root_path, argument, body);
        if (lua_pcall(L, 1, LUA_MULTRET, 0) != 0) {
            raw_out = g_strdup_printf("lua error: %s", lua_tostring(L, -1));
            res_kind = "err";
            goto finish;
        }
        raw_out = extract_lua_return(L, base_top, &res_kind);
    } else if (g_str_has_prefix(target, "script:")) {
        const char *spath = target + 7;
        int base_top = lua_gettop(L);
        if (luaL_loadfile(L, spath) != 0 || lua_pcall(L, 0, LUA_MULTRET, 0) != 0) {
            raw_out = g_strdup_printf("lua error: %s", lua_tostring(L, -1));
            goto finish;
        }
        if (lua_gettop(L) > base_top && lua_isfunction(L, base_top + 1)) {
            lua_pushvalue(L, base_top + 1);
            push_ctx_table(L, spec, ctx.root_path, argument, body);
            int call_base = lua_gettop(L) - 2;
            if (lua_pcall(L, 1, LUA_MULTRET, 0) != 0) {
                raw_out = g_strdup_printf("lua error: %s", lua_tostring(L, -1));
                res_kind = "err";
                goto finish;
            }
            raw_out = extract_lua_return(L, call_base, &res_kind);
        } else {
            raw_out = extract_lua_return(L, base_top, &res_kind);
        }
    } else {
        // Inline LuaJIT chunk
        int base_top = lua_gettop(L);
        if (luaL_loadbuffer(L, target, strlen(target), cname) != 0 ||
            lua_pcall(L, 0, LUA_MULTRET, 0) != 0) {
            raw_out = g_strdup_printf("lua error: %s", lua_tostring(L, -1));
            goto finish;
        }
        if (lua_gettop(L) > base_top && lua_isfunction(L, base_top + 1)) {
            lua_pushvalue(L, base_top + 1);
            push_ctx_table(L, spec, ctx.root_path, argument, body);
            int call_base = lua_gettop(L) - 2;
            if (lua_pcall(L, 1, LUA_MULTRET, 0) != 0) {
                raw_out = g_strdup_printf("lua error: %s", lua_tostring(L, -1));
                res_kind = "err";
                goto finish;
            }
            raw_out = extract_lua_return(L, call_base, &res_kind);
        } else {
            raw_out = extract_lua_return(L, base_top, &res_kind);
        }
    }

finish:
    lua_close(L);
    *kind = res_kind;
    g_autofree char *escaped = tools_escape_sigils(raw_out ? raw_out : "");
    if (*escaped) {
        return g_strdup_printf("%s\n%s", cname, escaped);
    }
    return g_strdup_printf("%s ok", cname);
}

char *lua_pack_run_watcher(const char *pack_path, const char *pack_name, const char *root_path,
                           volatile gint *cancel_flag) {
    if (!pack_path || !*pack_path || !g_str_has_suffix(pack_path, ".lua")) {
        return NULL;
    }
    lua_State *L = luaL_newstate();
    if (!L) {
        return NULL;
    }
    luaL_openlibs(L);
    g_autofree char *pack_dir = g_path_get_dirname(pack_path);
    LuaExecCtx ctx = {
        .root_path = (root_path && *root_path) ? root_path : ".",
        .pack_dir = pack_dir,
        .pack_name = (pack_name && *pack_name) ? pack_name : "watch",
        .deadline_us = g_get_monotonic_time() + 15 * G_USEC_PER_SEC,
        .cancel_flag = cancel_flag,
    };
    register_colo_lib(L, &ctx);
    lua_sethook(L, lua_watchdog_hook, LUA_MASKCOUNT, 10000);

    char *trigger = NULL;
    if (luaL_loadfile(L, pack_path) != 0 || lua_pcall(L, 0, 1, 0) != 0) {
        goto done;
    }
    if (!lua_istable(L, -1)) {
        goto done;
    }
    lua_getfield(L, -1, "watch");
    if (!lua_isfunction(L, -1)) {
        goto done;
    }
    lua_createtable(L, 0, 3);
    lua_pushstring(L, ctx.pack_name);
    lua_setfield(L, -2, "pack");
    lua_pushstring(L, ctx.root_path);
    lua_setfield(L, -2, "root");
    lua_pushnumber(L, (lua_Number)(g_get_real_time() / G_USEC_PER_SEC));
    lua_setfield(L, -2, "now");
    if (lua_pcall(L, 1, 1, 0) != 0) {
        goto done;
    }
    if (lua_isstring(L, -1)) {
        const char *s = lua_tostring(L, -1);
        if (s && *s) {
            trigger = g_strstrip(g_strdup(s));
            if (!*trigger) {
                g_clear_pointer(&trigger, g_free);
            }
        }
    } else if (lua_istable(L, -1)) {
        bool wake = lua_field_bool(L, -1, "wake", true);
        if (wake) {
            g_autofree char *msg = lua_field_dup_str(L, -1, "message");
            if (msg && *msg) {
                trigger = g_strstrip(g_strdup(msg));
                if (!*trigger) {
                    g_clear_pointer(&trigger, g_free);
                }
            }
        }
    }

done:
    lua_close(L);
    return trigger;
}
