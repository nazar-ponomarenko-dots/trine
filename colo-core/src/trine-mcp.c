/* trine-facing MCP ABI over Colosseum's mcp.c.
 *
 * This is the bridge layer, not a second MCP client: it configures the shared
 * registry, lists tools, and forwards calls to mcp_execute_command. The only
 * translation is turning mcp.c's compact schema notation back into the JSON
 * Schema trine's tool definitions use. */
#include "trine_mcp.h"

#include "mcp.h"

#include <json-glib/json-glib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static char *json_node_to_string(JsonNode *node) {
    if (!node) {
        return NULL;
    }
    JsonGenerator *generator = json_generator_new();
    json_generator_set_root(generator, node);
    char *data = json_generator_to_data(generator, NULL);
    g_object_unref(generator);
    return data;
}

static const char *type_to_json(const char *type) {
    if (!type || !*type || strcmp(type, "any") == 0) {
        return NULL;
    }
    if (strcmp(type, "int") == 0 || strcmp(type, "integer") == 0) {
        return "integer";
    }
    if (strcmp(type, "bool") == 0 || strcmp(type, "boolean") == 0) {
        return "boolean";
    }
    if (strcmp(type, "str") == 0 || strcmp(type, "string") == 0) {
        return "string";
    }
    if (strcmp(type, "float") == 0 || strcmp(type, "number") == 0) {
        return "number";
    }
    if (strcmp(type, "array") == 0 || strcmp(type, "object") == 0) {
        return type;
    }
    return NULL;
}

char *trine_mcp_compact_schema_to_json(const char *compact) {
    JsonBuilder *builder = json_builder_new();
    json_builder_begin_object(builder);
    json_builder_set_member_name(builder, "type");
    json_builder_add_string_value(builder, "object");
    json_builder_set_member_name(builder, "properties");
    json_builder_begin_object(builder);
    JsonArray *required = json_array_new();
    const char *cursor = compact ? compact : "";
    if (*cursor == '{') {
        cursor++;
    }
    while (*cursor) {
        while (*cursor == ' ' || *cursor == ',') {
            cursor++;
        }
        if (!*cursor || *cursor == '}') {
            break;
        }
        const char *colon = strchr(cursor, ':');
        if (!colon) {
            break;
        }
        char *key = g_strndup(cursor, (gsize)(colon - cursor));
        g_strstrip(key);
        int is_required = 0;
        size_t key_len = strlen(key);
        if (key_len && key[key_len - 1] == '*') {
            key[key_len - 1] = '\0';
            is_required = 1;
        }
        const char *type_start = colon + 1;
        while (*type_start == ' ') {
            type_start++;
        }
        const char *type_end = type_start;
        while (*type_end && *type_end != ',' && *type_end != '}') {
            type_end++;
        }
        char *type = g_strndup(type_start, (gsize)(type_end - type_start));
        g_strstrip(type);
        if (is_required) {
            json_array_add_string_element(required, key);
        }
        json_builder_set_member_name(builder, key);
        json_builder_begin_object(builder);
        const char *json_type = type_to_json(type);
        if (json_type) {
            json_builder_set_member_name(builder, "type");
            json_builder_add_string_value(builder, json_type);
        }
        json_builder_end_object(builder);
        g_free(key);
        g_free(type);
        cursor = type_end;
    }
    json_builder_end_object(builder);
    if (json_array_get_length(required) > 0) {
        json_builder_set_member_name(builder, "required");
        JsonNode *array_node = json_node_alloc();
        json_node_init_array(array_node, required);
        json_builder_add_value(builder, array_node);
    } else {
        json_array_unref(required);
    }
    json_builder_end_object(builder);
    JsonNode *root = json_builder_get_root(builder);
    char *out = json_node_to_string(root);
    json_node_free(root);
    g_object_unref(builder);
    return out;
}

int trine_mcp_sync_config(const char *workspace_root, const char *servers_json, char *err,
                         size_t err_size) {
    if (err && err_size) {
        err[0] = '\0';
    }
    JsonParser *parser = json_parser_new();
    if (!json_parser_load_from_data(parser, servers_json, -1, NULL)) {
        if (err) {
            snprintf(err, err_size, "invalid MCP servers JSON");
        }
        g_object_unref(parser);
        return -1;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_ARRAY(root)) {
        if (err) {
            snprintf(err, err_size, "MCP servers must be a JSON array");
        }
        g_object_unref(parser);
        return -1;
    }
    JsonArray *array = json_node_get_array(root);
    int rc = 0;
    for (guint i = 0; i < json_array_get_length(array); i++) {
        JsonNode *node = json_array_get_element(array, i);
        if (!node || !JSON_NODE_HOLDS_OBJECT(node)) {
            continue;
        }
        JsonObject *object = json_node_get_object(node);
        McpServerInfo info = {0};
        const char *name = json_object_has_member(object, "name")
                               ? json_object_get_string_member(object, "name")
                               : NULL;
        if (!name || !*name) {
            continue;
        }
        info.name = g_strdup(name);
        info.enabled = json_object_has_member(object, "enabled")
                           ? json_object_get_boolean_member(object, "enabled")
                           : true;
        info.args = g_ptr_array_new_with_free_func(g_free);
        info.env = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);
        info.headers = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_free);
        if (json_object_has_member(object, "command")) {
            info.command = g_strdup(json_object_get_string_member(object, "command"));
        }
        if (json_object_has_member(object, "url")) {
            info.url = g_strdup(json_object_get_string_member(object, "url"));
        }
        info.transport = info.command ? MCP_TRANSPORT_STDIO : MCP_TRANSPORT_HTTP;
        if (json_object_has_member(object, "args") &&
            JSON_NODE_HOLDS_ARRAY(json_object_get_member(object, "args"))) {
            JsonArray *args = json_object_get_array_member(object, "args");
            for (guint j = 0; j < json_array_get_length(args); j++) {
                const char *arg = json_array_get_string_element(args, j);
                if (arg) {
                    g_ptr_array_add(info.args, g_strdup(arg));
                }
            }
        }
        if (json_object_has_member(object, "env") &&
            JSON_NODE_HOLDS_OBJECT(json_object_get_member(object, "env"))) {
            JsonObject *env = json_object_get_object_member(object, "env");
            GList *keys = json_object_get_members(env);
            for (GList *it = keys; it; it = it->next) {
                g_hash_table_insert(info.env, g_strdup(it->data),
                                    g_strdup(json_object_get_string_member(env, it->data)));
            }
            g_list_free(keys);
        }
        if (json_object_has_member(object, "headers") &&
            JSON_NODE_HOLDS_OBJECT(json_object_get_member(object, "headers"))) {
            JsonObject *headers = json_object_get_object_member(object, "headers");
            GList *keys = json_object_get_members(headers);
            for (GList *it = keys; it; it = it->next) {
                g_hash_table_insert(info.headers, g_strdup(it->data),
                                    g_strdup(json_object_get_string_member(headers, it->data)));
            }
            g_list_free(keys);
        }
        /* NULL scope = shared global config ($XDG_CONFIG_HOME/colosseum). */
        if (!mcp_upsert_server(&info, NULL, err, err_size)) {
            rc = -1;
        }
        g_free(info.name);
        g_free(info.command);
        g_free(info.url);
        if (info.args) {
            g_ptr_array_unref(info.args);
        }
        if (info.env) {
            g_hash_table_unref(info.env);
        }
        if (info.headers) {
            g_hash_table_unref(info.headers);
        }
    }
    g_object_unref(parser);
    mcp_reload(workspace_root);
    return rc;
}

char *trine_mcp_status_json(void) {
    GPtrArray *servers = mcp_snapshot_servers();
    JsonBuilder *builder = json_builder_new();
    json_builder_begin_array(builder);
    for (guint i = 0; servers && i < servers->len; i++) {
        McpServerInfo *info = g_ptr_array_index(servers, i);
        json_builder_begin_object(builder);
        json_builder_set_member_name(builder, "name");
        json_builder_add_string_value(builder, info->name ? info->name : "");
        json_builder_set_member_name(builder, "enabled");
        json_builder_add_boolean_value(builder, info->enabled);
        json_builder_set_member_name(builder, "connected");
        json_builder_add_boolean_value(builder, info->connected);
        json_builder_set_member_name(builder, "tool_count");
        json_builder_add_int_value(builder, info->tool_count);
        json_builder_set_member_name(builder, "transport");
        json_builder_add_string_value(builder,
                                     info->transport == MCP_TRANSPORT_STDIO ? "stdio" : "http");
        json_builder_set_member_name(builder, "error");
        if (info->last_error) {
            json_builder_add_string_value(builder, info->last_error);
        } else {
            json_builder_add_null_value(builder);
        }
        json_builder_end_object(builder);
    }
    json_builder_end_array(builder);
    if (servers) {
        g_ptr_array_unref(servers);
    }
    JsonNode *root = json_builder_get_root(builder);
    char *out = json_node_to_string(root);
    json_node_free(root);
    g_object_unref(builder);
    return out;
}

char *trine_mcp_tools_json(const char *workspace_root, char **error_out) {
    if (error_out) {
        *error_out = NULL;
    }
    GPtrArray *servers = mcp_snapshot_servers();
    JsonBuilder *builder = json_builder_new();
    json_builder_begin_array(builder);
    GString *errors = g_string_new(NULL);
    for (guint i = 0; servers && i < servers->len; i++) {
        McpServerInfo *info = g_ptr_array_index(servers, i);
        if (!info->enabled) {
            continue;
        }
        bool ok = false;
        char *raw = mcp_test_server_json(info->name, workspace_root, &ok);
        JsonParser *parser = json_parser_new();
        if (raw && json_parser_load_from_data(parser, raw, -1, NULL)) {
            JsonObject *object = json_node_get_object(json_parser_get_root(parser));
            if (ok) {
                JsonArray *tools = json_object_has_member(object, "tools")
                                       ? json_object_get_array_member(object, "tools")
                                       : NULL;
                for (guint j = 0; tools && j < json_array_get_length(tools); j++) {
                    JsonObject *tool = json_array_get_object_element(tools, j);
                    if (!tool) {
                        continue;
                    }
                    const char *name = json_object_get_string_member(tool, "name");
                    const char *description =
                        json_object_has_member(tool, "description")
                            ? json_object_get_string_member(tool, "description")
                            : "";
                    char *schema = trine_mcp_compact_schema_to_json(
                        json_object_has_member(tool, "schema")
                            ? json_object_get_string_member(tool, "schema")
                            : "{}");
                    json_builder_begin_object(builder);
                    json_builder_set_member_name(builder, "server");
                    json_builder_add_string_value(builder, info->name);
                    json_builder_set_member_name(builder, "name");
                    json_builder_add_string_value(builder, name ? name : "");
                    json_builder_set_member_name(builder, "description");
                    json_builder_add_string_value(builder, description);
                    json_builder_set_member_name(builder, "parameters");
                    JsonParser *schema_parser = json_parser_new();
                    if (schema &&
                        json_parser_load_from_data(schema_parser, schema, -1, NULL)) {
                        json_builder_add_value(
                            builder,
                            json_node_copy(json_parser_get_root(schema_parser)));
                    } else {
                        json_builder_begin_object(builder);
                        json_builder_end_object(builder);
                    }
                    g_object_unref(schema_parser);
                    json_builder_end_object(builder);
                    g_free(schema);
                }
            } else if (json_object_has_member(object, "error")) {
                const char *error = json_object_get_string_member(object, "error");
                if (error) {
                    g_string_append_printf(errors, "%s: %s\n", info->name, error);
                }
            }
        }
        g_object_unref(parser);
        g_free(raw);
    }
    json_builder_end_array(builder);
    if (servers) {
        g_ptr_array_unref(servers);
    }
    if (error_out && errors->len) {
        *error_out = g_string_free(g_steal_pointer(&errors), false);
    } else {
        g_string_free(errors, true);
    }
    JsonNode *root = json_builder_get_root(builder);
    char *out = json_node_to_string(root);
    json_node_free(root);
    g_object_unref(builder);
    return out;
}

char *trine_mcp_call_json(const char *workspace_root, const char *server, const char *tool,
                          const char *args_json, int *is_error) {
    if (is_error) {
        *is_error = 1;
    }
    if (!server || !tool) {
        return strdup("mcp call: missing server or tool");
    }
    char *argument = g_strdup_printf("call %s %s", server, tool);
    const char *kind = "err";
    char *out = mcp_execute_command(workspace_root, argument, args_json ? args_json : "{}", &kind);
    g_free(argument);
    if (is_error) {
        *is_error = kind && strcmp(kind, "err") != 0 ? 0 : 1;
    }
    return out;
}

void trine_mcp_shutdown(void) {
    mcp_shutdown_all();
}
