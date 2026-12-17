#ifndef COLO_CORE_TRINE_MCP_H
#define COLO_CORE_TRINE_MCP_H
#include <stddef.h>

/* trine-facing MCP ABI over mcp.c.
 *
 * Servers are synchronized into the shared Colosseum MCP config
 * ($XDG_CONFIG_HOME/colosseum/mcp.json), so both harnesses see the same set.
 * All calls are blocking (libcurl / child processes). */

/* Configure and reload the registry. `servers_json` is a JSON array of
 * {name, command?, args?, env?, url?, headers?, enabled?}. Returns 0 or -1
 * with `err` filled. */
int trine_mcp_sync_config(const char *workspace_root, const char *servers_json, char *err,
                          size_t err_size);

/* Status of every configured server: JSON array of
 * {name, enabled, connected, tool_count, error, transport}. Caller frees. */
char *trine_mcp_status_json(void);

/* All tools from every enabled server: JSON array of
 * {server, name, description, parameters}. Returns NULL on allocation
 * failure; per-server errors are reported in `error_out` (caller frees) and
 * do not fail the whole listing. */
char *trine_mcp_tools_json(const char *workspace_root, char **error_out);

/* Call one tool. `args_json` must be a JSON object. Returns the result text
 * (caller frees) and sets *is_error. */
char *trine_mcp_call_json(const char *workspace_root, const char *server, const char *tool,
                          const char *args_json, int *is_error);

void trine_mcp_shutdown(void);

/* Convert mcp.c's compact schema "{path*: string, n: int}" into a JSON Schema
 * object string. Caller frees. */
char *trine_mcp_compact_schema_to_json(const char *compact);

#endif
