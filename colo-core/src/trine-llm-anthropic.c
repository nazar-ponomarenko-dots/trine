/* Anthropic Messages API streaming for trine. */
#include "trine_llm.h"

#include "llm.h"
#include "trine-llm-internal.h"

#include <curl/curl.h>
#include <glib.h>
#include <json-glib/json-glib.h>
#include <string.h>
#include <time.h>

typedef struct {
    char *id;
    char *name;
} ToolBlockState;

static void tool_block_free(gpointer data) {
    ToolBlockState *state = data;
    if (!state) {
        return;
    }
    g_free(state->id);
    g_free(state->name);
    g_free(state);
}

/* ---------- Anthropic Messages API ---------- */

static ToolBlockState *tool_block(StreamContext *ctx, unsigned index) {
    while (ctx->tool_blocks->len <= index) {
        g_ptr_array_add(ctx->tool_blocks, NULL);
    }
    ToolBlockState *state = g_ptr_array_index(ctx->tool_blocks, index);
    if (!state) {
        state = g_new0(ToolBlockState, 1);
        ctx->tool_blocks->pdata[index] = state;
    }
    return state;
}

static void dispatch_anthropic(StreamContext *ctx, const char *data) {
    if (!data || !*data) {
        return;
    }
    JsonParser *parser = json_parser_new();
    if (!json_parser_load_from_data(parser, data, -1, NULL)) {
        g_object_unref(parser);
        return;
    }
    JsonNode *root_node = json_parser_get_root(parser);
    JsonObject *root =
        root_node && JSON_NODE_HOLDS_OBJECT(root_node) ? json_node_get_object(root_node) : NULL;
    if (!root) {
        g_object_unref(parser);
        return;
    }
    const char *type = trine_llm_object_string(root, "type");
    int progressed = 0;
    if (type && strcmp(type, "message_start") == 0) {
        JsonObject *message = json_object_has_member(root, "message") &&
                                      JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "message"))
                                  ? json_object_get_object_member(root, "message")
                                  : NULL;
        JsonObject *usage = message && json_object_has_member(message, "usage") &&
                                    JSON_NODE_HOLDS_OBJECT(json_object_get_member(message, "usage"))
                                ? json_object_get_object_member(message, "usage")
                                : NULL;
        if (usage) {
            unsigned long long input = 0, cached = 0, cache_write = 0, output = 0;
            if (json_object_has_member(usage, "input_tokens")) {
                input = (unsigned long long)json_object_get_int_member(usage, "input_tokens");
            }
            if (json_object_has_member(usage, "cache_read_input_tokens")) {
                cached =
                    (unsigned long long)json_object_get_int_member(usage, "cache_read_input_tokens");
            }
            if (json_object_has_member(usage, "cache_creation_input_tokens")) {
                cache_write = (unsigned long long)json_object_get_int_member(
                    usage, "cache_creation_input_tokens");
            }
            if (json_object_has_member(usage, "output_tokens")) {
                output = (unsigned long long)json_object_get_int_member(usage, "output_tokens");
            }
            if (ctx->callbacks->on_usage) {
                // Anthropic's input_tokens excludes cache reads/writes; the
                // bridge keeps that convention.
                ctx->callbacks->on_usage(input, cached, cache_write, output, 0,
                                         ctx->callbacks->userdata);
            }
        }
        progressed = 1;
    } else if (type && strcmp(type, "content_block_start") == 0) {
        unsigned index = json_object_has_member(root, "index")
                             ? (unsigned)json_object_get_int_member(root, "index")
                             : 0;
        JsonObject *block = json_object_has_member(root, "content_block") &&
                                    JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "content_block"))
                                ? json_object_get_object_member(root, "content_block")
                                : NULL;
        const char *block_type = trine_llm_object_string(block, "type");
        if (block_type && strcmp(block_type, "tool_use") == 0) {
            ToolBlockState *state = tool_block(ctx, index);
            g_free(state->id);
            g_free(state->name);
            state->id = g_strdup(trine_llm_object_string(block, "id"));
            state->name = g_strdup(trine_llm_object_string(block, "name"));
            if (ctx->callbacks->on_tool_call) {
                ctx->callbacks->on_tool_call(index, state->id, state->name, "", 0, NULL,
                                             ctx->callbacks->userdata);
            }
        }
        progressed = 1;
    } else if (type && strcmp(type, "content_block_delta") == 0) {
        unsigned index = json_object_has_member(root, "index")
                             ? (unsigned)json_object_get_int_member(root, "index")
                             : 0;
        JsonObject *delta = json_object_has_member(root, "delta") &&
                                    JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "delta"))
                                ? json_object_get_object_member(root, "delta")
                                : NULL;
        const char *delta_type = trine_llm_object_string(delta, "type");
        if (delta_type && strcmp(delta_type, "text_delta") == 0) {
            const char *text = trine_llm_object_string(delta, "text");
            if (text && ctx->callbacks->on_text) {
                ctx->callbacks->on_text(text, strlen(text), ctx->callbacks->userdata);
            }
        } else if (delta_type && strcmp(delta_type, "thinking_delta") == 0) {
            const char *text = trine_llm_object_string(delta, "thinking");
            if (text && ctx->callbacks->on_reasoning) {
                ctx->callbacks->on_reasoning(text, strlen(text), ctx->callbacks->userdata);
            }
        } else if (delta_type && strcmp(delta_type, "signature_delta") == 0) {
            const char *signature = trine_llm_object_string(delta, "signature");
            if (signature && ctx->callbacks->on_signature) {
                ctx->callbacks->on_signature(signature, ctx->callbacks->userdata);
            }
        } else if (delta_type && strcmp(delta_type, "input_json_delta") == 0) {
            const char *partial = trine_llm_object_string(delta, "partial_json");
            if (partial && ctx->callbacks->on_tool_call) {
                ctx->callbacks->on_tool_call(index, NULL, NULL, partial, strlen(partial), NULL,
                                             ctx->callbacks->userdata);
            }
        }
        progressed = 1;
    } else if (type && strcmp(type, "message_delta") == 0) {
        JsonObject *delta = json_object_has_member(root, "delta") &&
                                    JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "delta"))
                                ? json_object_get_object_member(root, "delta")
                                : NULL;
        const char *stop = trine_llm_object_string(delta, "stop_reason");
        if (stop && ctx->callbacks->on_finish) {
            ctx->callbacks->on_finish(stop, ctx->callbacks->userdata);
        }
        JsonObject *usage = json_object_has_member(root, "usage") &&
                                    JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "usage"))
                                ? json_object_get_object_member(root, "usage")
                                : NULL;
        if (usage && json_object_has_member(usage, "output_tokens") &&
            ctx->callbacks->on_usage) {
            ctx->callbacks->on_usage(
                0, 0, 0, (unsigned long long)json_object_get_int_member(usage, "output_tokens"), 0,
                ctx->callbacks->userdata);
        }
        progressed = 1;
    } else if (type && strcmp(type, "message_stop") == 0) {
        progressed = 1;
    } else if (type && strcmp(type, "error") == 0) {
        JsonObject *error = json_object_has_member(root, "error") &&
                                    JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "error"))
                                ? json_object_get_object_member(root, "error")
                                : NULL;
        const char *message = trine_llm_object_string(error, "message");
        trine_llm_report_stream_error(ctx, data, message ? message : "Anthropic stream error");
        progressed = 1;
    }
    if (progressed) {
        ctx->last_progress_ms = trine_llm_now_ms();
    }
    g_object_unref(parser);
}

int trine_llm_anthropic_stream(const TrineAnthropicRequest *request,
                               const TrineLlmCallbacks *callbacks) {
    if (!request || !callbacks || !request->base_url || !request->body_json) {
        return -EINVAL;
    }
    static gsize curl_ready = 0;
    if (g_once_init_enter(&curl_ready)) {
        curl_global_init(CURL_GLOBAL_DEFAULT);
        g_once_init_leave(&curl_ready, 1);
    }
    CURL *curl = curl_easy_init();
    if (!curl) {
        return -ENOMEM;
    }
    char *url = trine_llm_join_url_with(request->base_url, "/messages");
    StreamContext ctx = {
        .callbacks = callbacks,
        .buffer = g_string_new(NULL),
        .data = g_string_new(NULL),
        .http_status = 0,
        .retry_after_ms = 0,
        .last_data_ms = trine_llm_now_ms(),
        .last_progress_ms = trine_llm_now_ms(),
        .idle_ms = request->idle_timeout_ms,
        .progress_ms = request->progress_timeout_ms,
        .aborted = 0,
        .dispatch = dispatch_anthropic,
        .tool_blocks = g_ptr_array_new_with_free_func(tool_block_free),
    };
    struct curl_slist *headers = NULL;
    headers = curl_slist_append(headers, "Content-Type: application/json");
    headers = curl_slist_append(headers, "Accept: text/event-stream");
    char *auth = request->api_key && *request->api_key
                     ? g_strdup_printf("x-api-key: %s", request->api_key)
                     : NULL;
    if (auth) {
        headers = curl_slist_append(headers, auth);
    }
    headers = curl_slist_append(headers, "anthropic-version: 2023-06-01");
    char *beta = request->beta && *request->beta
                     ? g_strdup_printf("anthropic-beta: %s", request->beta)
                     : NULL;
    if (beta) {
        headers = curl_slist_append(headers, beta);
    }
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_POST, 1L);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDS, request->body_json);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)strlen(request->body_json));
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, headers);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, trine_llm_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &ctx);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, trine_llm_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &ctx);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    int watchdog_trip = 0;
    CURLcode code = trine_llm_run_multi(curl, &ctx, &watchdog_trip);
    long status = ctx.http_status;
    int rc = trine_llm_report_final(&ctx, code, watchdog_trip, status);

    curl_slist_free_all(headers);
    curl_easy_cleanup(curl);
    g_free(auth);
    g_free(beta);
    g_string_free(ctx.buffer, TRUE);
    g_string_free(ctx.data, TRUE);
    g_ptr_array_unref(ctx.tool_blocks);
    g_free(url);
    return rc;
}
