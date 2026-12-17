#pragma once
#include <glib.h>
#include <stdbool.h>
#include <stddef.h>

typedef enum {
    MCP_TRANSPORT_STDIO = 0,
    MCP_TRANSPORT_HTTP
} McpTransport;

typedef struct {
    char *name;
    char *description;
    McpTransport transport;
    // stdio transport
    char *command;
    GPtrArray *args;     // char*
    GHashTable *env;     // key -> value
    // http transport (Streamable HTTP)
    char *url;
    GHashTable *headers; // key -> value
    bool enabled;
    bool from_workspace;
    char *source_path;
    // Runtime status snapshot
    bool connected;
    int tool_count;
    char *last_error;
} McpServerInfo;

void mcp_server_info_free(gpointer data);

char *mcp_user_config_path(void);
char *mcp_workspace_config_path(const char *workspace_root);

// Reload MCP servers from global ($XDG_CONFIG_HOME/colosseum/mcp.json) and workspace (.colosseum/mcp.json).
int mcp_reload(const char *workspace_root);

// Return snapshot GPtrArray* of McpServerInfo* (caller unrefs with g_ptr_array_unref).
GPtrArray *mcp_snapshot_servers(void);

// Upsert an MCP server into global or workspace mcp.json and reload.
bool mcp_upsert_server(const McpServerInfo *cfg, const char *workspace_root_or_null, char *err,
                       size_t err_size);

// Toggle enabled flag for an MCP server and persist to its source mcp.json.
bool mcp_set_enabled(const char *name, bool enabled, char *err, size_t err_size);

// Delete an MCP server from its source mcp.json and stop any running process.
bool mcp_delete_server(const char *name, char *err, size_t err_size);

// Import standard {"mcpServers": {...}} JSON into global or workspace mcp.json. Returns count imported or -1.
int mcp_import_json(const char *json_text, const char *workspace_root_or_null, char *err,
                    size_t err_size);

// Connect to server and fetch its tools/list as a JSON string: {"ok":bool,"server":...,"tools":[...],"error":...}
char *mcp_test_server_json(const char *name, const char *root_path, bool *ok_out);

// Compact prompt summary of enabled MCP servers (caller frees with g_free, NULL if none enabled).
char *mcp_prompt_summary(void);

// Execute `&mcp <subcmd> ...` command for the agent harness.
// Subcommands: list | tools <server> [filter] | call <server> <tool> | resources <server> |
//              read <server> <uri> | prompts <server> | prompt <server> <name>
char *mcp_execute_command(const char *root_path, const char *argument, const char *body,
                          const char **kind);

// Gracefully close all active stdio MCP child processes.
void mcp_shutdown_all(void);
