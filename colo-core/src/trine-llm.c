/* trine-critical LLM streaming: native tool calls, reasoning, usage and the
 * idle/no-progress watchdogs for OpenAI-compatible providers.
 *
 * Colosseum's llm.c deliberately returns text only (its model speaks the &
 * protocol). trine needs structured deltas, so this extension owns the SSE
 * stream while reusing llm.c for error classification. */
#include "trine_llm.h"

#include "llm.h"
#include "trine-llm-internal.h"

#include <curl/curl.h>
#include <glib.h>
#include <json-glib/json-glib.h>
#include <string.h>
#include <time.h>


gint64 trine_llm_now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (gint64)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

const char *trine_llm_object_string(JsonObject *object, const char *key) {
    if (!object || !json_object_has_member(object, key)) {
        return NULL;
    }
    JsonNode *node = json_object_get_member(object, key);
    return node && JSON_NODE_HOLDS_VALUE(node) ? json_node_get_string(node) : NULL;
}

void trine_llm_report_error(StreamContext *ctx, int kind, int retryable, int watchdog, int stage,
                         const char *message) {
    if (ctx->callbacks->on_error) {
        ctx->callbacks->on_error(kind, retryable, watchdog, stage, (int)ctx->retry_after_ms,
                                 message, ctx->callbacks->userdata);
    }
}

void trine_llm_report_stream_error(StreamContext *ctx, const char *data, const char *message) {
    bool retryable = false;
    LlmErrorKind kind =
        llm_classify_error(ctx->http_status >= 400 ? ctx->http_status : 0, message, data, NULL,
                           &retryable);
    trine_llm_report_error(ctx, (int)kind, retryable ? 1 : 0, 0, 1, message);
}

static void dispatch_openai(StreamContext *ctx, const char *data) {
    if (!data || !*data || strcmp(data, "[DONE]") == 0) {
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
    if (json_object_has_member(root, "error")) {
        JsonNode *error_node = json_object_get_member(root, "error");
        const char *message = data;
        if (error_node && JSON_NODE_HOLDS_OBJECT(error_node)) {
            const char *inner = trine_llm_object_string(json_node_get_object(error_node), "message");
            if (inner) {
                message = inner;
            }
        }
        trine_llm_report_stream_error(ctx, data, message);
        ctx->last_progress_ms = trine_llm_now_ms();
        g_object_unref(parser);
        return;
    }
    int progressed = 0;
    if (json_object_has_member(root, "usage") &&
        JSON_NODE_HOLDS_OBJECT(json_object_get_member(root, "usage"))) {
        JsonObject *usage = json_object_get_object_member(root, "usage");
        unsigned long long input = 0, cached = 0, cache_write = 0, output = 0, reasoning = 0;
        if (json_object_has_member(usage, "prompt_tokens")) {
            input = (unsigned long long)json_object_get_int_member(usage, "prompt_tokens");
        }
        if (json_object_has_member(usage, "completion_tokens")) {
            output = (unsigned long long)json_object_get_int_member(usage, "completion_tokens");
        }
        if (json_object_has_member(usage, "prompt_tokens_details") &&
            JSON_NODE_HOLDS_OBJECT(json_object_get_member(usage, "prompt_tokens_details"))) {
            JsonObject *details =
                json_object_get_object_member(usage, "prompt_tokens_details");
            if (json_object_has_member(details, "cached_tokens")) {
                cached = (unsigned long long)json_object_get_int_member(details, "cached_tokens");
            }
            if (json_object_has_member(details, "cache_write_tokens")) {
                cache_write =
                    (unsigned long long)json_object_get_int_member(details, "cache_write_tokens");
            }
        }
        if (json_object_has_member(usage, "completion_tokens_details") &&
            JSON_NODE_HOLDS_OBJECT(json_object_get_member(usage, "completion_tokens_details"))) {
            JsonObject *details =
                json_object_get_object_member(usage, "completion_tokens_details");
            if (json_object_has_member(details, "reasoning_tokens")) {
                reasoning =
                    (unsigned long long)json_object_get_int_member(details, "reasoning_tokens");
            }
        }
        if (ctx->callbacks->on_usage) {
            ctx->callbacks->on_usage(input, cached, cache_write, output, reasoning,
                                     ctx->callbacks->userdata);
        }
        progressed = 1;
    }
    JsonArray *choices = json_object_has_member(root, "choices")
                             ? json_object_get_array_member(root, "choices")
                             : NULL;
    if (choices && json_array_get_length(choices) > 0) {
        JsonNode *choice_node = json_array_get_element(choices, 0);
        if (choice_node && JSON_NODE_HOLDS_OBJECT(choice_node)) {
            JsonObject *choice = json_node_get_object(choice_node);
            JsonObject *delta = NULL;
            if (json_object_has_member(choice, "delta") &&
                JSON_NODE_HOLDS_OBJECT(json_object_get_member(choice, "delta"))) {
                delta = json_object_get_object_member(choice, "delta");
            }
            if (delta) {
                const char *text = trine_llm_object_string(delta, "content");
                if (text && *text && ctx->callbacks->on_text) {
                    ctx->callbacks->on_text(text, strlen(text), ctx->callbacks->userdata);
                    progressed = 1;
                }
                const char *reasoning_keys[2] = {"reasoning_content", "reasoning"};
                for (int k = 0; k < 2; k++) {
                    const char *reasoning = trine_llm_object_string(delta, reasoning_keys[k]);
                    if (reasoning && *reasoning && ctx->callbacks->on_reasoning) {
                        ctx->callbacks->on_reasoning(reasoning, strlen(reasoning),
                                                    ctx->callbacks->userdata);
                        progressed = 1;
                    }
                }
                if (json_object_has_member(delta, "tool_calls") &&
                    JSON_NODE_HOLDS_ARRAY(json_object_get_member(delta, "tool_calls"))) {
                    JsonArray *calls = json_object_get_array_member(delta, "tool_calls");
                    for (guint i = 0; i < json_array_get_length(calls); i++) {
                        JsonNode *call_node = json_array_get_element(calls, i);
                        if (!call_node || !JSON_NODE_HOLDS_OBJECT(call_node)) {
                            continue;
                        }
                        JsonObject *call = json_node_get_object(call_node);
                        unsigned index = json_object_has_member(call, "index")
                                             ? (unsigned)json_object_get_int_member(call, "index")
                                             : 0;
                        const char *id = trine_llm_object_string(call, "id");
                        const char *name = NULL;
                        const char *arguments = "";
                        if (json_object_has_member(call, "function") &&
                            JSON_NODE_HOLDS_OBJECT(json_object_get_member(call, "function"))) {
                            JsonObject *function =
                                json_object_get_object_member(call, "function");
                            name = trine_llm_object_string(function, "name");
                            const char *raw = trine_llm_object_string(function, "arguments");
                            if (raw) {
                                arguments = raw;
                            }
                        }
                        const char *signature = trine_llm_object_string(
                            json_object_has_member(call, "extra_content")
                                ? json_object_get_object_member(call, "extra_content")
                                : NULL,
                            "thought_signature");
                        if (!signature && json_object_has_member(call, "extra_content") &&
                            JSON_NODE_HOLDS_OBJECT(json_object_get_member(call,
                                                                         "extra_content"))) {
                            JsonObject *extra =
                                json_object_get_object_member(call, "extra_content");
                            JsonObject *google =
                                json_object_has_member(extra, "google") &&
                                        JSON_NODE_HOLDS_OBJECT(
                                            json_object_get_member(extra, "google"))
                                    ? json_object_get_object_member(extra, "google")
                                    : NULL;
                            signature = trine_llm_object_string(google, "thought_signature");
                        }
                        if (ctx->callbacks->on_tool_call) {
                            ctx->callbacks->on_tool_call(index, id, name, arguments,
                                                        strlen(arguments), signature,
                                                        ctx->callbacks->userdata);
                            progressed = 1;
                        }
                    }
                }
            }
            const char *finish = trine_llm_object_string(choice, "finish_reason");
            if (finish && ctx->callbacks->on_finish) {
                ctx->callbacks->on_finish(finish, ctx->callbacks->userdata);
                progressed = 1;
            }
        }
    }
    if (progressed) {
        ctx->last_progress_ms = trine_llm_now_ms();
    }
    g_object_unref(parser);
}

size_t trine_llm_write_cb(char *ptr, size_t size, size_t nmemb, void *userdata) {
    StreamContext *ctx = userdata;
    size_t len = size * nmemb;
    ctx->last_data_ms = trine_llm_now_ms();
    if (ctx->callbacks->should_cancel && ctx->callbacks->should_cancel(ctx->callbacks->userdata)) {
        ctx->aborted = 3;
        return 0;
    }
    g_string_append_len(ctx->buffer, ptr, len);
    size_t consumed = 0;
    while (consumed < ctx->buffer->len) {
        char *newline = memchr(ctx->buffer->str + consumed, '\n', ctx->buffer->len - consumed);
        if (!newline) {
            break;
        }
        size_t line_len = (size_t)(newline - (ctx->buffer->str + consumed));
        char *line = g_strndup(ctx->buffer->str + consumed, line_len);
        consumed += line_len + 1;
        g_strchomp(line);
        if (g_str_has_prefix(line, "data:")) {
            const char *data = line + 5;
            while (*data == ' ') {
                data++;
            }
            // SSE joins consecutive data lines of one event with newlines.
            if (ctx->data->len) {
                g_string_append_c(ctx->data, '\n');
            }
            g_string_append(ctx->data, data);
        } else if (line[0] == '\0' && ctx->data->len) {
            ctx->dispatch(ctx, ctx->data->str);
            g_string_truncate(ctx->data, 0);
        }
        g_free(line);
        if (ctx->aborted) {
            break;
        }
    }
    if (consumed) {
        g_string_erase(ctx->buffer, 0, consumed);
    }
    gint64 now = trine_llm_now_ms();
    if (ctx->progress_ms && now - ctx->last_progress_ms > (gint64)ctx->progress_ms) {
        ctx->aborted = 2;
    } else if (ctx->idle_ms && now - ctx->last_data_ms > (gint64)ctx->idle_ms) {
        ctx->aborted = 1;
    }
    return ctx->aborted ? 0 : len;
}

size_t trine_llm_header_cb(char *buffer, size_t size, size_t nitems, void *userdata) {
    StreamContext *ctx = userdata;
    size_t len = size * nitems;
    if (g_str_has_prefix(buffer, "HTTP/")) {
        const char *space = strchr(buffer, ' ');
        if (space) {
            ctx->http_status = strtol(space + 1, NULL, 10);
        }
    } else if (g_ascii_strncasecmp(buffer, "retry-after-ms:", 15) == 0) {
        ctx->retry_after_ms = strtol(buffer + 15, NULL, 10);
    } else if (g_ascii_strncasecmp(buffer, "retry-after:", 12) == 0) {
        ctx->retry_after_ms = strtol(buffer + 12, NULL, 10) * 1000L;
    }
    return len;
}

char *trine_llm_join_url_with(const char *base, const char *suffix) {
    if (!base) {
        return NULL;
    }
    size_t len = strlen(base);
    while (len > 0 && base[len - 1] == '/') {
        len--;
    }
    if (len >= strlen(suffix) && strncmp(base + len - strlen(suffix), suffix, strlen(suffix)) == 0) {
        return g_strndup(base, len);
    }
    return g_strdup_printf("%.*s%s", (int)len, base, suffix);
}

static char *join_url(const char *base) {
    return trine_llm_join_url_with(base, "/chat/completions");
}

static char *build_body(const TrineLlmRequest *request) {
    JsonBuilder *builder = json_builder_new();
    json_builder_begin_object(builder);
    json_builder_set_member_name(builder, "model");
    json_builder_add_string_value(builder, request->model ? request->model : "");
    json_builder_set_member_name(builder, "messages");
    json_builder_begin_array(builder);
    if (request->system_prompt && *request->system_prompt) {
        json_builder_begin_object(builder);
        json_builder_set_member_name(builder, "role");
        json_builder_add_string_value(builder, "system");
        json_builder_set_member_name(builder, "content");
        json_builder_add_string_value(builder, request->system_prompt);
        json_builder_end_object(builder);
    }
    if (request->messages_json && *request->messages_json) {
        JsonParser *parser = json_parser_new();
        if (json_parser_load_from_data(parser, request->messages_json, -1, NULL)) {
            JsonNode *root = json_parser_get_root(parser);
            if (root && JSON_NODE_HOLDS_ARRAY(root)) {
                JsonArray *array = json_node_get_array(root);
                for (guint i = 0; i < json_array_get_length(array); i++) {
                    json_builder_add_value(builder,
                                           json_node_copy(json_array_get_element(array, i)));
                }
            }
        }
        g_object_unref(parser);
    }
    json_builder_end_array(builder);
    json_builder_set_member_name(builder, "stream");
    json_builder_add_boolean_value(builder, TRUE);
    if (request->stream_options) {
        json_builder_set_member_name(builder, "stream_options");
        json_builder_begin_object(builder);
        json_builder_set_member_name(builder, "include_usage");
        json_builder_add_boolean_value(builder, TRUE);
        json_builder_end_object(builder);
    }
    if (request->has_temperature) {
        json_builder_set_member_name(builder, "temperature");
        json_builder_add_double_value(builder, request->temperature);
    }
    if (request->max_tokens > 0) {
        json_builder_set_member_name(builder, "max_tokens");
        json_builder_add_int_value(builder, request->max_tokens);
    }
    if (request->tools_json && *request->tools_json) {
        JsonParser *parser = json_parser_new();
        if (json_parser_load_from_data(parser, request->tools_json, -1, NULL)) {
            JsonNode *root = json_parser_get_root(parser);
            if (root && JSON_NODE_HOLDS_ARRAY(root)) {
                json_builder_set_member_name(builder, "tools");
                json_builder_add_value(builder, json_node_copy(root));
            }
        }
        g_object_unref(parser);
    }
    if (request->prompt_cache_key && *request->prompt_cache_key) {
        json_builder_set_member_name(builder, "prompt_cache_key");
        json_builder_add_string_value(builder, request->prompt_cache_key);
    }
    json_builder_end_object(builder);

    JsonGenerator *generator = json_generator_new();
    json_generator_set_root(generator, json_builder_get_root(builder));
    char *data = json_generator_to_data(generator, NULL);
    g_object_unref(generator);
    g_object_unref(builder);
    return data;
}

int trine_llm_report_final(StreamContext *ctx, CURLcode code, int watchdog_trip, long status) {
    if (watchdog_trip == 1) {
        trine_llm_report_error(ctx, (int)LLM_ERR_TRANSPORT, 1, 1, 0, "SSE idle timeout");
    } else if (watchdog_trip == 2) {
        trine_llm_report_error(ctx, (int)LLM_ERR_TRANSPORT, 1, 2, 0, "SSE no-progress watchdog");
    } else if (watchdog_trip == 3) {
        trine_llm_report_error(ctx, (int)LLM_ERR_CANCELLED, 0, 0, 0, "cancelled");
    } else if (code != CURLE_OK) {
        trine_llm_report_error(ctx, (int)LLM_ERR_TRANSPORT, 1, 0, 0, curl_easy_strerror(code));
        return -EIO;
    } else if (status >= 400) {
        const char *message = ctx->buffer->len ? ctx->buffer->str : "provider error";
        char *extracted = llm_extract_error_message(message);
        trine_llm_report_stream_error(ctx, message, extracted ? extracted : message);
        g_free(extracted);
    }
    return 0;
}

CURLcode trine_llm_run_multi(CURL *curl, StreamContext *ctx, int *watchdog_trip_out) {
    CURLM *multi = curl_multi_init();
    curl_multi_add_handle(multi, curl);
    int running = 1;
    CURLcode code = CURLE_OK;
    int watchdog_trip = 0;
while (running) {
    CURLMcode multi_code = curl_multi_perform(multi, &running);
    if (multi_code != CURLM_OK) {
        code = CURLE_RECV_ERROR;
        break;
    }
    gint64 now = trine_llm_now_ms();
    if (ctx->progress_ms && now - ctx->last_progress_ms > (gint64)ctx->progress_ms) {
        watchdog_trip = 2;
        break;
    }
    if (ctx->idle_ms && now - ctx->last_data_ms > (gint64)ctx->idle_ms) {
        watchdog_trip = 1;
        break;
    }
    if (ctx->aborted) {
        watchdog_trip = ctx->aborted;
        break;
    }
    if (!running) {
        break;
    }
    long wait = 50;
    if (ctx->idle_ms) {
        long remaining = (long)(ctx->idle_ms - (now - ctx->last_data_ms));
        if (remaining < wait) {
            wait = remaining;
        }
    }
    if (ctx->progress_ms) {
        long remaining = (long)(ctx->progress_ms - (now - ctx->last_progress_ms));
        if (remaining < wait) {
            wait = remaining;
        }
    }
    if (wait < 1) {
        wait = 1;
    }
    int numfds = 0;
    curl_multi_poll(multi, NULL, 0, (int)wait, &numfds);
}
    int messages_left = 0;
    CURLMsg *message;
    while ((message = curl_multi_info_read(multi, &messages_left))) {
        if (message->msg == CURLMSG_DONE) {
            code = message->data.result;
        }
    }
    if (ctx->data->len) {
        ctx->dispatch(ctx, ctx->data->str);
        g_string_truncate(ctx->data, 0);
    }
    curl_multi_remove_handle(multi, curl);
    curl_multi_cleanup(multi);
    long status = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    if (ctx->http_status == 0) {
        ctx->http_status = status;
    }
    if (watchdog_trip_out) {
        *watchdog_trip_out = watchdog_trip;
    }
    return code;
}

int trine_llm_openai_stream(const TrineLlmRequest *request,
                            const TrineLlmCallbacks *callbacks) {
    if (!request || !callbacks || !request->base_url) {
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
    char *url = join_url(request->base_url);
    char *body = build_body(request);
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
        .dispatch = dispatch_openai,
        .tool_blocks = NULL,
    };
    struct curl_slist *headers = NULL;
    headers = curl_slist_append(headers, "Content-Type: application/json");
    headers = curl_slist_append(headers, "Accept: text/event-stream");
    char *auth = request->api_key && *request->api_key
                     ? g_strdup_printf("Authorization: Bearer %s", request->api_key)
                     : NULL;
    if (auth) {
        headers = curl_slist_append(headers, auth);
    }
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_POST, 1L);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDS, body);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)strlen(body));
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
    g_string_free(ctx.buffer, TRUE);
    g_string_free(ctx.data, TRUE);
    g_free(url);
    g_free(body);
    return rc;
}

