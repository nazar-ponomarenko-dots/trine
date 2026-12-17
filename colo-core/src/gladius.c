#include "gladius.h"
#include <curl/curl.h>
#include <errno.h>
#include <fcntl.h>
#include <json-glib/json-glib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#ifdef _WIN32
#include <windows.h>
#include <bcrypt.h>
#else
#include <poll.h>
#include <signal.h>
#include <sys/wait.h>
#endif

#ifndef O_CLOEXEC
#define O_CLOEXEC 0
#endif

#define GLADIUS_RETRY_AFTER_MAX_MS 120000

// ---------------------------------------------------------------------------
// Process lifecycle (managed `gladius serve` singleton)
// ---------------------------------------------------------------------------

static GMutex g_mgr_lock;
static GPid g_managed_pid = (GPid)0;
static char *g_managed_url = NULL;
static char *g_managed_token = NULL;
static char *g_managed_bin = NULL;
static char *g_managed_out_path = NULL;
static char *g_managed_err_path = NULL;
static bool g_atexit_registered = false;

static bool managed_pid_valid(GPid pid) {
#ifdef _WIN32
    return pid != NULL;
#else
    return pid > 0;
#endif
}

static bool managed_pid_exited(GPid pid) {
#ifdef _WIN32
    return WaitForSingleObject((HANDLE)pid, 0) == WAIT_OBJECT_0;
#else
    int st = 0;
    return waitpid((pid_t)pid, &st, WNOHANG) != 0;
#endif
}

static ssize_t read_fd_from_start(int fd, char *buf, size_t max) {
#ifdef _WIN32
    if (lseek(fd, 0, SEEK_SET) < 0) {
        return -1;
    }
    return read(fd, buf, (unsigned int)max);
#else
    return pread(fd, buf, max, 0);
#endif
}

static void ensure_curl_global(void) {
    static gsize inited = 0;
    if (g_once_init_enter(&inited)) {
        curl_global_init(CURL_GLOBAL_DEFAULT);
        g_once_init_leave(&inited, 1);
    }
}

void gladius_status_free(GladiusStatus *st) {
    if (!st) {
        return;
    }
    g_free(st->url);
    g_free(st->binary_path);
    g_free(st->top_prepared_label);
    g_free(st->error);
    g_free(st);
}

void gladius_account_info_free(gpointer data) {
    GladiusAccountInfo *a = data;
    if (!a) {
        return;
    }
    g_free(a->id);
    g_free(a->label);
    g_free(a->identity);
    g_free(a->status);
    g_free(a->auth_status);
    g_free(a->reset_local);
    g_free(a->error);
    g_free(a);
}

static bool is_executable_file(const char *path) {
    if (!path || !*path) {
        return false;
    }
#ifdef _WIN32
    return g_file_test(path, G_FILE_TEST_IS_REGULAR);
#else
    struct stat st;
    return stat(path, &st) == 0 && S_ISREG(st.st_mode) && access(path, X_OK) == 0;
#endif
}

char *gladius_find_binary(const ColoConfig *cfg) {
    if (cfg && cfg->gladius_bin && *cfg->gladius_bin) {
        if (is_executable_file(cfg->gladius_bin)) {
            return g_strdup(cfg->gladius_bin);
        }
        char *found = g_find_program_in_path(cfg->gladius_bin);
        if (found) {
            return found;
        }
    }
    const char *env_bin = g_getenv("COLOSSEUM_GLADIUS_BIN");
    if (!env_bin || !*env_bin) {
        env_bin = g_getenv("GLADIUS_BIN");
    }
    if (env_bin && *env_bin && is_executable_file(env_bin)) {
        return g_strdup(env_bin);
    }
    char *in_path = g_find_program_in_path("gladius");
    if (in_path) {
        return in_path;
    }
    const char *home = g_get_home_dir();
    if (home && *home) {
#ifdef _WIN32
        const char *rels[] = {
            ".local/bin/gladius.exe",
            ".cargo/bin/gladius.exe",
            "Desktop/Gladius/target/release/gladius.exe",
            "Desktop/Gladius/target/debug/gladius.exe",
        };
#else
        const char *rels[] = {
            ".local/bin/gladius",
            ".cargo/bin/gladius",
            "Desktop/Gladius/target/release/gladius",
            "Desktop/Gladius/target/debug/gladius",
        };
#endif
        for (size_t i = 0; i < G_N_ELEMENTS(rels); i++) {
            g_autofree char *cand = g_build_filename(home, rels[i], NULL);
            if (is_executable_file(cand)) {
                return g_steal_pointer(&cand);
            }
        }
    }
#ifdef _WIN32
    const char *siblings[] = {
        "../Gladius/target/release/gladius.exe",
        "../Gladius/target/debug/gladius.exe",
    };
#else
    const char *siblings[] = {
        "../Gladius/target/release/gladius",
        "../Gladius/target/debug/gladius",
    };
#endif
    for (size_t i = 0; i < G_N_ELEMENTS(siblings); i++) {
        if (is_executable_file(siblings[i])) {
            return g_canonicalize_filename(siblings[i], NULL);
        }
    }
    return NULL;
}

bool gladius_is_available(const ColoConfig *cfg) {
    if (cfg) {
        if (config_is_gladius(cfg)) {
            return true;
        }
        for (guint i = 0; cfg->providers && i < cfg->providers->len; i++) {
            ProviderConfig *p = cfg->providers->pdata[i];
            if (p->kind && g_ascii_strcasecmp(p->kind, "gladius") == 0) {
                return true;
            }
        }
    }
    g_autofree char *bin = gladius_find_binary(cfg);
    return bin != NULL;
}

static char *generate_random_token(void) {
    GString *s = g_string_sized_new(32);
    unsigned char buf[16];
    bool ok = false;
#ifdef _WIN32
    ok = BCryptGenRandom(NULL, buf, (ULONG)sizeof(buf), BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0;
#else
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        ok = read(fd, buf, sizeof(buf)) == (ssize_t)sizeof(buf);
        close(fd);
    }
#endif
    if (!ok) {
        for (size_t i = 0; i < sizeof(buf); i++) {
            buf[i] = (unsigned char)g_random_int_range(0, 256);
        }
    }
    for (size_t i = 0; i < sizeof(buf); i++) {
        g_string_append_printf(s, "%02x", buf[i]);
    }
    return g_string_free(s, false);
}

static size_t mem_write_cb(char *ptr, size_t size, size_t nmemb, void *userdata) {
    GString *buf = userdata;
    size_t n = size * nmemb;
    if (buf->len + n > 16 * 1024 * 1024) {
        return 0;
    }
    g_string_append_len(buf, ptr, (gssize)n);
    return n;
}

static const char *json_str_or(JsonObject *o, const char *key, const char *fallback) {
    if (!o || !json_object_has_member(o, key) || json_object_get_null_member(o, key)) {
        return fallback;
    }
    JsonNode *n = json_object_get_member(o, key);
    if (!n || !JSON_NODE_HOLDS_VALUE(n) || json_node_get_value_type(n) != G_TYPE_STRING) {
        return fallback;
    }
    const char *v = json_node_get_string(n);
    return v ? v : fallback;
}

static bool json_bool_or(JsonObject *o, const char *key, bool fallback) {
    if (!o || !json_object_has_member(o, key) || json_object_get_null_member(o, key)) {
        return fallback;
    }
    JsonNode *n = json_object_get_member(o, key);
    if (!n || !JSON_NODE_HOLDS_VALUE(n) || json_node_get_value_type(n) != G_TYPE_BOOLEAN) {
        return fallback;
    }
    return json_node_get_boolean(n);
}

static double json_double_or(JsonObject *o, const char *key, double fallback) {
    if (!o || !json_object_has_member(o, key) || json_object_get_null_member(o, key)) {
        return fallback;
    }
    JsonNode *n = json_object_get_member(o, key);
    if (!n || !JSON_NODE_HOLDS_VALUE(n)) {
        return fallback;
    }
    GType t = json_node_get_value_type(n);
    if (t == G_TYPE_DOUBLE) {
        return json_node_get_double(n);
    }
    if (t == G_TYPE_INT64) {
        return (double)json_node_get_int(n);
    }
    return fallback;
}

static gint64 json_int_or(JsonObject *o, const char *key, gint64 fallback) {
    if (!o || !json_object_has_member(o, key) || json_object_get_null_member(o, key)) {
        return fallback;
    }
    JsonNode *n = json_object_get_member(o, key);
    if (!n || !JSON_NODE_HOLDS_VALUE(n)) {
        return fallback;
    }
    GType t = json_node_get_value_type(n);
    if (t == G_TYPE_INT64) {
        return json_node_get_int(n);
    }
    if (t == G_TYPE_DOUBLE) {
        return (gint64)json_node_get_double(n);
    }
    return fallback;
}

static bool http_request_json(const char *base_url, const char *token, const char *method,
                              const char *path, const char *json_body, long timeout_s,
                              long *status_out, char **body_out, char **err_out) {
    ensure_curl_global();
    if (status_out) {
        *status_out = 0;
    }
    if (body_out) {
        *body_out = NULL;
    }
    g_autofree char *url = g_strdup_printf("%s%s", base_url, path);
    CURL *curl = curl_easy_init();
    if (!curl) {
        if (err_out) {
            *err_out = g_strdup("Failed to initialize libcurl");
        }
        return false;
    }
    llm_configure_curl_ssl(curl);
    struct curl_slist *headers = NULL;
    headers = curl_slist_append(headers, "Accept: application/json");
    if (json_body) {
        headers = curl_slist_append(headers, "Content-Type: application/json");
    }
    g_autofree char *auth = NULL;
    if (token && *token) {
        auth = g_strdup_printf("Authorization: Bearer %s", token);
        headers = curl_slist_append(headers, auth);
    }
    g_autoptr(GString) resp = g_string_new(NULL);
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, method);
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, headers);
    if (json_body) {
        curl_easy_setopt(curl, CURLOPT_POSTFIELDS, json_body);
        curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)strlen(json_body));
    }
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, mem_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, resp);
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 8L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, timeout_s);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    CURLcode rc = curl_easy_perform(curl);
    long status = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    curl_slist_free_all(headers);
    curl_easy_cleanup(curl);

    if (rc != CURLE_OK) {
        if (err_out) {
            *err_out = g_strdup_printf("Could not reach Gladius at %s: %s", url,
                                       curl_easy_strerror(rc));
        }
        return false;
    }
    if (status_out) {
        *status_out = status;
    }
    if (body_out) {
        *body_out = g_strdup(resp->str);
    }
    return true;
}

static bool probe_health(const char *url, const char *token, bool *native_out, char **err_out) {
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(url, token, "GET", "/v1/health", NULL, 5, &status, &body, err_out)) {
        return false;
    }
    if (status == 401) {
        if (err_out) {
            *err_out = g_strdup("Gladius rejected the API token (HTTP 401)");
        }
        return false;
    }
    if (status != 200) {
        if (err_out) {
            *err_out = g_strdup_printf("Gladius /v1/health returned HTTP %ld", status);
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!body || !json_parser_load_from_data(parser, body, -1, NULL)) {
        if (err_out) {
            *err_out = g_strdup("Gladius /v1/health returned invalid JSON");
        }
        return false;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        if (err_out) {
            *err_out = g_strdup("Gladius /v1/health returned unexpected payload");
        }
        return false;
    }
    JsonObject *obj = json_node_get_object(root);
    bool native = json_bool_or(obj, "nativeApi", false);
    if (native_out) {
        *native_out = native;
    }
    return true;
}

static void stop_managed_locked(void) {
    if (managed_pid_valid(g_managed_pid)) {
#ifdef _WIN32
        TerminateProcess((HANDLE)g_managed_pid, 0);
        WaitForSingleObject((HANDLE)g_managed_pid, 5000);
        g_spawn_close_pid(g_managed_pid);
        g_managed_pid = (GPid)0;
#else
        pid_t pid = (pid_t)g_managed_pid;
        kill(pid, SIGTERM);
        int status = 0;
        bool exited = false;
        for (int i = 0; i < 50; i++) {
            pid_t r = waitpid(pid, &status, WNOHANG);
            if (r == pid || (r < 0 && errno == ECHILD)) {
                exited = true;
                break;
            }
            g_usleep(100000UL);
        }
        if (!exited) {
            kill(pid, SIGKILL);
            waitpid(pid, &status, 0);
        }
        g_spawn_close_pid(g_managed_pid);
        g_managed_pid = 0;
#endif
    }
    if (g_managed_out_path) {
        unlink(g_managed_out_path);
        g_clear_pointer(&g_managed_out_path, g_free);
    }
    if (g_managed_err_path) {
        unlink(g_managed_err_path);
        g_clear_pointer(&g_managed_err_path, g_free);
    }
    g_clear_pointer(&g_managed_url, g_free);
    g_clear_pointer(&g_managed_token, g_free);
    g_clear_pointer(&g_managed_bin, g_free);
}

void gladius_shutdown(void) {
    g_mutex_lock(&g_mgr_lock);
    stop_managed_locked();
    g_mutex_unlock(&g_mgr_lock);
}

bool gladius_is_managed_running(void) {
    g_mutex_lock(&g_mgr_lock);
    bool alive = false;
    if (managed_pid_valid(g_managed_pid)) {
        if (!managed_pid_exited(g_managed_pid)) {
            alive = true;
        } else {
            g_spawn_close_pid(g_managed_pid);
            g_managed_pid = (GPid)0;
            if (g_managed_out_path) {
                unlink(g_managed_out_path);
                g_clear_pointer(&g_managed_out_path, g_free);
            }
            if (g_managed_err_path) {
                unlink(g_managed_err_path);
                g_clear_pointer(&g_managed_err_path, g_free);
            }
            g_clear_pointer(&g_managed_url, g_free);
            g_clear_pointer(&g_managed_token, g_free);
            g_clear_pointer(&g_managed_bin, g_free);
        }
    }
    g_mutex_unlock(&g_mgr_lock);
    return alive;
}

static bool read_startup_line_from_fd(int fd, GPid pid, char **line_out, int timeout_ms) {
    char buf[8192];
    gint64 deadline = g_get_monotonic_time() + (gint64)timeout_ms * 1000;
    while (g_get_monotonic_time() < deadline) {
        ssize_t n = read_fd_from_start(fd, buf, sizeof(buf) - 1);
        if (n > 0) {
            buf[n] = '\0';
            char *nl = strchr(buf, '\n');
            if (nl) {
                *nl = '\0';
                if (nl > buf && nl[-1] == '\r') {
                    nl[-1] = '\0';
                }
                *line_out = g_strdup(buf);
                return true;
            }
        }
        if (managed_pid_exited(pid)) {
            // Child exited — check once more if it flushed a line right before exit.
            n = read_fd_from_start(fd, buf, sizeof(buf) - 1);
            if (n > 0) {
                buf[n] = '\0';
                char *nl = strchr(buf, '\n');
                if (nl) {
                    *nl = '\0';
                }
                g_strstrip(buf);
                if (*buf) {
                    *line_out = g_strdup(buf);
                    return true;
                }
            }
            return false;
        }
        g_usleep(20000);
    }
    return false;
}

bool gladius_ensure_ready(const ColoConfig *cfg, char **url_out, char **token_out, char **err_out) {
    if (url_out) {
        *url_out = NULL;
    }
    if (token_out) {
        *token_out = NULL;
    }

    // Mode 1: Explicit external Gladius server URL configured.
    if (cfg && cfg->base_url && *cfg->base_url) {
        bool native = false;
        g_autofree char *herr = NULL;
        if (!probe_health(cfg->base_url, cfg->api_key, &native, &herr)) {
            if (err_out) {
                *err_out = g_steal_pointer(&herr);
            }
            return false;
        }
        if (!native) {
            if (err_out) {
                *err_out = g_strdup_printf(
                    "Gladius server at %s does not expose the native API (update gladius)",
                    cfg->base_url);
            }
            return false;
        }
        if (url_out) {
            *url_out = g_strdup(cfg->base_url);
        }
        if (token_out) {
            *token_out = g_strdup(cfg->api_key ? cfg->api_key : "");
        }
        return true;
    }

    if (cfg && !cfg->gladius_auto_start) {
        if (err_out) {
            *err_out = g_strdup(
                "Gladius auto-start is disabled and no server URL is set. Run /gladius connect.");
        }
        return false;
    }

    // Mode 2: Managed auto-started `gladius serve --port 0 --token <ephemeral>`.
    g_mutex_lock(&g_mgr_lock);
    if (!g_atexit_registered) {
        atexit(gladius_shutdown);
        g_atexit_registered = true;
    }

    if (managed_pid_valid(g_managed_pid) && g_managed_url) {
        if (!managed_pid_exited(g_managed_pid)) {
            bool native = false;
            if (probe_health(g_managed_url, g_managed_token, &native, NULL) && native) {
                if (url_out) {
                    *url_out = g_strdup(g_managed_url);
                }
                if (token_out) {
                    *token_out = g_strdup(g_managed_token);
                }
                g_mutex_unlock(&g_mgr_lock);
                return true;
            }
        }
        stop_managed_locked();
    }

    g_autofree char *bin = gladius_find_binary(cfg);
    if (!bin) {
        g_mutex_unlock(&g_mgr_lock);
        if (err_out) {
            *err_out = g_strdup(
                "Could not find `gladius` binary. Install it into PATH (~/.local/bin or "
                "~/.cargo/bin) or pass --gladius-bin /path/to/gladius.");
        }
        return false;
    }

    g_autofree char *token = generate_random_token();
    char *argv[] = {
        bin, "serve", "--port", "0", "--token", token, "--max-running", "4", NULL,
    };
    // Redirect stdin to null device and stdout/stderr to temp files so gladius serve and its
    // Chromium children never hit SIGPIPE/EPIPE on closed pipes and never leave temp files behind.
#ifdef _WIN32
    int devnull_fd = open("NUL", O_RDONLY);
#else
    int devnull_fd = open("/dev/null", O_RDONLY);
#endif
    g_autofree char *out_path = NULL;
    g_autofree char *err_path = NULL;
    int stdout_fd = g_file_open_tmp("colosseum-gladius-out-XXXXXX", &out_path, NULL);
    int stderr_fd = g_file_open_tmp("colosseum-gladius-err-XXXXXX", &err_path, NULL);
#ifndef _WIN32
    if (out_path) {
        unlink(out_path);
    }
    if (err_path) {
        unlink(err_path);
    }
#endif
    if (stdout_fd < 0 || stderr_fd < 0) {
        if (devnull_fd >= 0) {
            close(devnull_fd);
        }
        if (stdout_fd >= 0) {
            close(stdout_fd);
        }
        if (stderr_fd >= 0) {
            close(stderr_fd);
        }
#ifdef _WIN32
        if (out_path) {
            unlink(out_path);
        }
        if (err_path) {
            unlink(err_path);
        }
#endif
        g_mutex_unlock(&g_mgr_lock);
        if (err_out) {
            *err_out = g_strdup("Failed to create temporary stdio files for `gladius serve`");
        }
        return false;
    }

    GPid pid = (GPid)0;
    g_autoptr(GError) serr = NULL;
    GSpawnFlags flags = G_SPAWN_DO_NOT_REAP_CHILD;
    if (!g_spawn_async_with_fds(NULL, argv, NULL, flags, NULL, NULL, &pid, devnull_fd, stdout_fd,
                                stderr_fd, &serr)) {
        if (devnull_fd >= 0) {
            close(devnull_fd);
        }
        close(stdout_fd);
        close(stderr_fd);
#ifdef _WIN32
        if (out_path) {
            unlink(out_path);
        }
        if (err_path) {
            unlink(err_path);
        }
#endif
        g_mutex_unlock(&g_mgr_lock);
        if (err_out) {
            *err_out = g_strdup_printf("Failed to start `%s serve`: %s", bin, serr->message);
        }
        return false;
    }
    if (devnull_fd >= 0) {
        close(devnull_fd);
    }

    g_autofree char *line = NULL;
    bool got_line = read_startup_line_from_fd(stdout_fd, pid, &line, 15000);
    close(stdout_fd);

    if (!got_line || !line) {
        char ebuf[512] = {0};
        ssize_t n = read_fd_from_start(stderr_fd, ebuf, sizeof(ebuf) - 1);
        if (n > 0) {
            ebuf[n] = '\0';
        }
        close(stderr_fd);
        g_managed_pid = pid;
#ifdef _WIN32
        g_managed_out_path = g_steal_pointer(&out_path);
        g_managed_err_path = g_steal_pointer(&err_path);
#endif
        stop_managed_locked();
        g_mutex_unlock(&g_mgr_lock);
        g_strstrip(ebuf);
        if (err_out) {
            *err_out = *ebuf ? g_strdup_printf("`gladius serve` exited early: %s", ebuf)
                             : g_strdup("Timed out waiting for `gladius serve` startup banner");
        }
        return false;
    }
    close(stderr_fd);
#ifdef _WIN32
    g_managed_out_path = g_steal_pointer(&out_path);
    g_managed_err_path = g_steal_pointer(&err_path);
#endif

    g_autoptr(JsonParser) parser = json_parser_new();
    if (!json_parser_load_from_data(parser, line, -1, NULL)) {
        g_managed_pid = pid;
        stop_managed_locked();
        g_mutex_unlock(&g_mgr_lock);
        if (err_out) {
            *err_out = g_strdup_printf("Invalid startup banner from `gladius serve`: %s", line);
        }
        return false;
    }
    JsonNode *root = json_parser_get_root(parser);
    const char *url =
        (root && JSON_NODE_HOLDS_OBJECT(root)) ? json_str_or(json_node_get_object(root), "url", NULL)
                                               : NULL;
    if (!url || !*url) {
        g_managed_pid = pid;
        stop_managed_locked();
        g_mutex_unlock(&g_mgr_lock);
        if (err_out) {
            *err_out = g_strdup("`gladius serve` startup JSON had no URL");
        }
        return false;
    }

    bool native = false;
    g_autofree char *herr = NULL;
    if (!probe_health(url, token, &native, &herr) || !native) {
        g_managed_pid = pid;
        stop_managed_locked();
        g_mutex_unlock(&g_mgr_lock);
        if (err_out) {
            *err_out = herr ? g_steal_pointer(&herr)
                            : g_strdup_printf("`%s` is too old (nativeApi not supported); rebuild "
                                              "Gladius",
                                              bin);
        }
        return false;
    }

    g_managed_pid = pid;
    g_managed_url = g_strdup(url);
    g_managed_token = g_strdup(token);
    g_managed_bin = g_strdup(bin);

    if (url_out) {
        *url_out = g_strdup(g_managed_url);
    }
    if (token_out) {
        *token_out = g_strdup(g_managed_token);
    }
    g_mutex_unlock(&g_mgr_lock);
    return true;
}

// ---------------------------------------------------------------------------
// Prompt packing & error classification
// ---------------------------------------------------------------------------

char *gladius_pack_initial_prompt(GPtrArray *messages) {
    if (!messages || messages->len == 0) {
        return g_strdup("");
    }
    if (messages->len == 1) {
        LlmMessage *m = messages->pdata[0];
        return g_strdup(m->content ? m->content : "");
    }
    GString *out = g_string_new(NULL);
    for (guint i = 0; i < messages->len; i++) {
        LlmMessage *m = messages->pdata[i];
        const char *role = m->role ? m->role : "user";
        const char *content = m->content ? m->content : "";
        if (!*content) {
            continue;
        }
        if (out->len > 0) {
            g_string_append(out, "\n\n");
        }
        if (g_str_equal(role, "system")) {
            g_string_append(out, "[System Instructions]\n");
            g_string_append(out, content);
        } else if (g_str_equal(role, "assistant")) {
            g_string_append(out, "[Previous Assistant Turn]\n");
            g_string_append(out, content);
        } else {
            if (i + 1 < messages->len) {
                g_string_append(out, "[Previous User Turn]\n");
            } else {
                g_string_append(out, "[User]\n");
            }
            g_string_append(out, content);
        }
    }
    return g_string_free(out, false);
}

LlmErrorKind gladius_classify_error_code(const char *code, long http_status, bool server_retryable,
                                         bool *retryable_out) {
    LlmErrorKind kind = LLM_ERR_UNKNOWN;
    bool retryable = server_retryable;
    if (!code) {
        code = "";
    }
    if (g_str_equal(code, "quota_exhausted")) {
        kind = LLM_ERR_QUOTA;
        retryable = false;
    } else if (g_str_equal(code, "rate_limited")) {
        kind = LLM_ERR_RATE_LIMIT;
        retryable = true;
    } else if (g_str_equal(code, "auth_failed") || g_str_equal(code, "account_unavailable")) {
        kind = LLM_ERR_AUTH;
        retryable = false;
    } else if (g_str_equal(code, "context_too_long")) {
        kind = LLM_ERR_CONTEXT_OVERFLOW;
        retryable = false;
    } else if (g_str_equal(code, "payload_too_large")) {
        kind = LLM_ERR_PAYLOAD_TOO_LARGE;
        retryable = false;
    } else if (g_str_equal(code, "cancelled")) {
        kind = LLM_ERR_CANCELLED;
        retryable = false;
    } else if (g_str_equal(code, "captcha_required") ||
               g_str_equal(code, "generation_unconfirmed") || g_str_equal(code, "undo_limit") ||
               g_str_equal(code, "model_not_found") || g_str_equal(code, "unsupported_input") ||
               g_str_equal(code, "unsupported_model") || g_str_equal(code, "invalid_request") ||
               g_str_equal(code, "invalid_model") || g_str_equal(code, "prepared_not_found") ||
               g_str_equal(code, "prepared_already_used") || g_str_equal(code, "prepared_in_use") ||
               g_str_equal(code, "account_mismatch")) {
        kind = LLM_ERR_INVALID_REQUEST;
        retryable = false;
    } else if (g_str_equal(code, "browser_closed")) {
        kind = LLM_ERR_SERVER;
        retryable = server_retryable;
    } else if (g_str_equal(code, "challenge_timeout") || g_str_equal(code, "upstream_timeout") ||
               g_str_equal(code, "empty_response") || g_str_equal(code, "upstream_error")) {
        kind = LLM_ERR_SERVER;
        retryable = server_retryable;
    } else {
        kind = llm_classify_error(http_status, code, NULL, NULL, &retryable);
    }
    if (retryable_out) {
        *retryable_out = retryable;
    }
    return kind;
}

static bool extract_gladius_error(const char *body, long http_status, char **code_out,
                                  char **msg_out, bool *retryable_out, int *retry_after_ms_out) {
    if (code_out) {
        *code_out = NULL;
    }
    if (msg_out) {
        *msg_out = NULL;
    }
    if (retryable_out) {
        *retryable_out = false;
    }
    if (retry_after_ms_out) {
        *retry_after_ms_out = -1;
    }
    if (!body || !*body) {
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!json_parser_load_from_data(parser, body, -1, NULL)) {
        return false;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        return false;
    }
    JsonObject *obj = json_node_get_object(root);
    JsonObject *err_obj = obj;
    if (json_object_has_member(obj, "error") && !json_object_get_null_member(obj, "error")) {
        JsonNode *en = json_object_get_member(obj, "error");
        if (JSON_NODE_HOLDS_OBJECT(en)) {
            err_obj = json_node_get_object(en);
        }
    }
    const char *msg = json_str_or(err_obj, "message", NULL);
    const char *code = json_str_or(err_obj, "code", NULL);
    if (!msg && !code) {
        return false;
    }
    if (code_out && code) {
        *code_out = g_strdup(code);
    }
    if (msg_out) {
        *msg_out = g_strdup(msg ? msg : code);
    }
    if (retryable_out) {
        *retryable_out = json_bool_or(err_obj, "retryable", http_status == 429 || http_status >= 500);
    }
    gint64 ra = json_int_or(err_obj, "retryAfter", -1);
    if (retry_after_ms_out && ra >= 0) {
        *retry_after_ms_out = (int)MIN(ra * 1000, (gint64)GLADIUS_RETRY_AFTER_MAX_MS);
    }
    return true;
}

// ---------------------------------------------------------------------------
// Native SSE Turn Streaming
// ---------------------------------------------------------------------------

typedef struct {
    LlmResponse *resp;
    const LlmCallbacks *cb;
    GString *line_buf;
    GString *raw_body;
    GString *content;
    GString *reasoning;
    char *cur_event;
    bool got_session;
    bool got_done;
    bool got_error;
    bool is_sse;
    bool headers_done;
    bool silence_timed_out;
    gint64 last_rx_us;
    long http_status;
} GladiusSseState;

static void append_images_json(JsonBuilder *jb, GPtrArray *images) {
    if (!images || images->len == 0) {
        return;
    }
    bool started = false;
    for (guint i = 0; i < images->len; i++) {
        ToolImage *img = images->pdata[i];
        if (!img || !img->url || !g_str_has_prefix(img->url, "data:")) {
            continue;
        }
        const char *semi = strstr(img->url, ";base64,");
        if (!semi) {
            continue;
        }
        if (!started) {
            json_builder_set_member_name(jb, "images");
            json_builder_begin_array(jb);
            started = true;
        }
        g_autofree char *mime = g_strndup(img->url + 5, (size_t)(semi - (img->url + 5)));
        const char *b64 = semi + strlen(";base64,");
        json_builder_begin_object(jb);
        json_builder_set_member_name(jb, "mimeType");
        json_builder_add_string_value(jb, *mime ? mime : "image/png");
        json_builder_set_member_name(jb, "data");
        json_builder_add_string_value(jb, b64);
        json_builder_end_object(jb);
    }
    if (started) {
        json_builder_end_array(jb);
    }
}

static bool is_frontier_or_battle_model(const char *model) {
    if (!model || !*model) {
        return false;
    }
    return g_ascii_strncasecmp(model, "prepared:", 9) == 0 ||
           g_ascii_strcasecmp(model, "frontier") == 0 ||
           g_ascii_strcasecmp(model, "battle") == 0 ||
           g_ascii_strncasecmp(model, "battle:", 7) == 0;
}

static void handle_gladius_sse_event(GladiusSseState *st, const char *event, const char *data) {
    if (!event || !*event || !data || !*data) {
        return;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!json_parser_load_from_data(parser, data, -1, NULL)) {
        return;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        return;
    }
    JsonObject *o = json_node_get_object(root);

    if (g_str_equal(event, "status")) {
        const char *msg = json_str_or(o, "message", NULL);
        if (msg && *msg && st->cb && st->cb->on_status) {
            g_autofree char *label = g_strdup_printf("Gladius: %s", msg);
            st->cb->on_status(label, st->cb->userdata);
        }
    } else if (g_str_equal(event, "session")) {
        st->got_session = true;
        g_free(st->resp->gladius_session_id);
        st->resp->gladius_session_id = g_strdup(json_str_or(o, "sessionId", NULL));
        g_free(st->resp->gladius_account_id);
        st->resp->gladius_account_id = g_strdup(json_str_or(o, "accountId", NULL));
        g_free(st->resp->gladius_mode);
        st->resp->gladius_mode = g_strdup(json_str_or(o, "mode", NULL));
        g_free(st->resp->gladius_model_label);
        st->resp->gladius_model_label = g_strdup(json_str_or(o, "modelLabel", NULL));
        g_free(st->resp->gladius_channel);
        st->resp->gladius_channel = g_strdup(json_str_or(o, "channel", NULL));
        g_free(st->resp->gladius_fallback);
        st->resp->gladius_fallback = g_strdup(json_str_or(o, "fallback", NULL));
        st->resp->gladius_prepared = json_bool_or(o, "prepared", false);
        st->resp->gladius_zebench_score = json_double_or(o, "zebenchScore", -1.0);
        if (st->cb && st->cb->on_status) {
            const char *lbl = st->resp->gladius_model_label ? st->resp->gladius_model_label : "Arena";
            g_autofree char *s = g_strdup_printf("Thinking (%s)", lbl);
            st->cb->on_status(s, st->cb->userdata);
        }
    } else if (g_str_equal(event, "text")) {
        const char *delta = json_str_or(o, "text", NULL);
        if (delta && *delta) {
            size_t len = strlen(delta);
            g_string_append_len(st->content, delta, (gssize)len);
            if (st->cb && st->cb->on_content) {
                st->cb->on_content(delta, len, st->cb->userdata);
            }
        }
    } else if (g_str_equal(event, "reasoning")) {
        const char *delta = json_str_or(o, "text", NULL);
        if (delta && *delta) {
            size_t len = strlen(delta);
            g_string_append_len(st->reasoning, delta, (gssize)len);
            if (st->cb && st->cb->on_reasoning) {
                st->cb->on_reasoning(delta, len, st->cb->userdata);
            }
        }
    } else if (g_str_equal(event, "metadata")) {
        const char *org = json_str_or(o, "routedOrganization", NULL);
        if (org && *org) {
            g_free(st->resp->gladius_routed_org);
            st->resp->gladius_routed_org = g_strdup(org);
        }
        const char *mname = json_str_or(o, "modelName", NULL);
        if (mname && *mname) {
            g_free(st->resp->gladius_model_label);
            st->resp->gladius_model_label = g_strdup(mname);
        }
    } else if (g_str_equal(event, "reset")) {
        const char *reason = json_str_or(o, "reason", "reset");
        g_string_set_size(st->content, 0);
        g_string_set_size(st->reasoning, 0);
        if (st->cb && st->cb->on_reset) {
            st->cb->on_reset(reason, st->cb->userdata);
        }
    } else if (g_str_equal(event, "done")) {
        st->got_done = true;
        const char *fr = json_str_or(o, "finishReason", "stop");
        if (g_str_equal(fr, "length")) {
            st->resp->finish = LENGTH;
        } else if (g_str_equal(fr, "content-filter") || g_str_equal(fr, "filter")) {
            st->resp->finish = FILTER;
        } else if (g_str_equal(fr, "error")) {
            st->resp->finish = STREAM_ERROR;
        } else {
            st->resp->finish = COMPLETE;
        }
        if (json_object_has_member(o, "quota") && !json_object_get_null_member(o, "quota")) {
            JsonNode *qn = json_object_get_member(o, "quota");
            if (JSON_NODE_HOLDS_OBJECT(qn)) {
                st->resp->gladius_quota_pct =
                    json_double_or(json_node_get_object(qn), "remainingPercent", -1.0);
            }
        }
    } else if (g_str_equal(event, "error")) {
        st->got_error = true;
        const char *code = json_str_or(o, "code", "upstream_error");
        const char *msg = json_str_or(o, "message", "Gladius error");
        bool srv_retry = json_bool_or(o, "retryable", false);
        long hstat = (long)json_int_or(o, "httpStatus", 502);
        gint64 ra = json_int_or(o, "retryAfter", -1);

        st->resp->http_status = hstat;
        g_free(st->resp->gladius_error_code);
        st->resp->gladius_error_code = g_strdup(code);
        bool retryable = false;
        st->resp->error_kind = gladius_classify_error_code(code, hstat, srv_retry, &retryable);
        // Never replay once Arena already accepted the turn (`got_session`).
        st->resp->retryable = retryable && !st->got_session;
        if (ra >= 0) {
            st->resp->retry_after_ms = (int)MIN(ra * 1000, (gint64)GLADIUS_RETRY_AFTER_MAX_MS);
        }
        g_free(st->resp->error);
        st->resp->error = g_strdup_printf("Gladius (%s): %s", code, msg);
        g_free(st->resp->raw_error);
        st->resp->raw_error = g_strdup(data);
    }
}

static size_t sse_header_cb(char *buf, size_t size, size_t nitems, void *userdata) {
    GladiusSseState *st = userdata;
    size_t len = size * nitems;
    g_autofree char *line = g_strndup(buf, len);
    g_strchomp(line);
    if (!*line) {
        st->headers_done = true;
        return len;
    }
    const char *colon = strchr(line, ':');
    if (colon) {
        g_autofree char *name = g_ascii_strdown(line, (gssize)(colon - line));
        g_autofree char *val = g_strstrip(g_strdup(colon + 1));
        if (g_str_equal(name, "content-type") && strstr(val, "text/event-stream")) {
            st->is_sse = true;
        } else if (g_str_equal(name, "retry-after") || g_str_equal(name, "retry-after-ms")) {
            int ms = llm_parse_retry_after_ms(name, val);
            if (ms >= 0) {
                st->resp->retry_after_ms = ms;
            }
        }
    }
    return len;
}

static size_t sse_write_cb(char *ptr, size_t size, size_t nmemb, void *userdata) {
    GladiusSseState *st = userdata;
    size_t n = size * nmemb;
    st->last_rx_us = g_get_monotonic_time();
    if (st->cb && st->cb->should_cancel && st->cb->should_cancel(st->cb->userdata)) {
        return 0;
    }
    if (!st->is_sse) {
        if (st->raw_body->len + n <= 4 * 1024 * 1024) {
            g_string_append_len(st->raw_body, ptr, (gssize)n);
        }
        return n;
    }
    g_string_append_len(st->line_buf, ptr, (gssize)n);
    for (;;) {
        char *nl = strchr(st->line_buf->str, '\n');
        if (!nl) {
            break;
        }
        size_t linelen = (size_t)(nl - st->line_buf->str);
        g_autofree char *line = g_strndup(st->line_buf->str, linelen);
        g_string_erase(st->line_buf, 0, (gssize)(linelen + 1));
        if (linelen > 0 && line[linelen - 1] == '\r') {
            line[linelen - 1] = '\0';
        }
        if (!*line || line[0] == ':') {
            continue;
        }
        if (g_str_has_prefix(line, "event:")) {
            g_free(st->cur_event);
            st->cur_event = g_strstrip(g_strdup(line + 6));
        } else if (g_str_has_prefix(line, "data:")) {
            const char *payload = line + 5;
            while (*payload == ' ') {
                payload++;
            }
            handle_gladius_sse_event(st, st->cur_event, payload);
        }
    }
    return n;
}

static int sse_progress_cb(void *userdata, curl_off_t dltotal, curl_off_t dlnow, curl_off_t ultotal,
                           curl_off_t ulnow) {
    (void)dltotal;
    (void)dlnow;
    (void)ultotal;
    (void)ulnow;
    GladiusSseState *st = userdata;
    if (st->cb && st->cb->should_cancel && st->cb->should_cancel(st->cb->userdata)) {
        return 1;
    }
    // Gladius sends 10s SSE keepalives (`:\n\n` = 3 bytes, which is < 1 B/s and would trip
    // CURLOPT_LOW_SPEED_LIMIT=1!). Instead, abort only if truly 0 bytes arrive for 180s.
    if (st->last_rx_us > 0 &&
        g_get_monotonic_time() - st->last_rx_us > 180 * G_USEC_PER_SEC) {
        st->silence_timed_out = true;
        return 1;
    }
    return 0;
}

static bool sleep_cancellable(const LlmCallbacks *cb, int attempt, int max_attempts, int delay_ms,
                              const char *reason) {
    int remaining = delay_ms;
    while (remaining > 0) {
        if (cb && cb->should_cancel && cb->should_cancel(cb->userdata)) {
            return false;
        }
        if (cb && cb->on_retry) {
            cb->on_retry(attempt, max_attempts, remaining, reason, cb->userdata);
        }
        int step = MIN(remaining, 250);
        g_usleep((gulong)step * 1000UL);
        remaining -= step;
    }
    return true;
}

static bool gladius_recover_turn_stream(const char *base_url, const char *token,
                                        const char *session_id, const char *channel,
                                        LlmResponse *resp, const LlmCallbacks *cb) {
    if (!base_url || !session_id || !*session_id || !resp) {
        return false;
    }
    if (cb && cb->on_status) {
        cb->on_status("Gladius: stream interrupted, recovering stored reply…", cb->userdata);
    }

    g_autoptr(JsonBuilder) jb = json_builder_new();
    json_builder_begin_object(jb);
    json_builder_set_member_name(jb, "emittedText");
    json_builder_add_string_value(jb, resp->content ? resp->content : "");
    if (channel && *channel) {
        json_builder_set_member_name(jb, "channel");
        json_builder_add_string_value(jb, channel);
    }
    json_builder_set_member_name(jb, "stream");
    json_builder_add_boolean_value(jb, true);
    json_builder_end_object(jb);

    g_autoptr(JsonGenerator) gen = json_generator_new();
    JsonNode *jroot = json_builder_get_root(jb);
    json_generator_set_root(gen, jroot);
    g_autofree char *payload = json_generator_to_data(gen, NULL);
    json_node_unref(jroot);

    g_autofree char *url = g_strdup_printf("%s/v1/sessions/%s/recover", base_url, session_id);
    GladiusSseState rst = {
        .resp = resp,
        .cb = cb,
        .line_buf = g_string_new(NULL),
        .raw_body = g_string_new(NULL),
        .content = g_string_new(resp->content ? resp->content : ""),
        .reasoning = g_string_new(resp->reasoning ? resp->reasoning : ""),
        .last_rx_us = g_get_monotonic_time(),
    };
    CURL *curl = curl_easy_init();
    if (!curl) {
        g_string_free(rst.line_buf, true);
        g_string_free(rst.raw_body, true);
        g_string_free(rst.content, true);
        g_string_free(rst.reasoning, true);
        return false;
    }
    llm_configure_curl_ssl(curl);
    struct curl_slist *headers = NULL;
    headers = curl_slist_append(headers, "Content-Type: application/json");
    headers = curl_slist_append(headers, "Accept: text/event-stream");
    g_autofree char *auth = NULL;
    if (token && *token) {
        auth = g_strdup_printf("Authorization: Bearer %s", token);
        headers = curl_slist_append(headers, auth);
    }
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_POST, 1L);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDS, payload);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)strlen(payload));
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, headers);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, sse_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &rst);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, sse_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &rst);
    curl_easy_setopt(curl, CURLOPT_NOPROGRESS, 0L);
    curl_easy_setopt(curl, CURLOPT_XFERINFOFUNCTION, sse_progress_cb);
    curl_easy_setopt(curl, CURLOPT_XFERINFODATA, &rst);
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 15L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    g_clear_pointer(&resp->error, g_free);
    g_clear_pointer(&resp->raw_error, g_free);
    g_clear_pointer(&resp->gladius_error_code, g_free);
    resp->error_kind = LLM_ERR_NONE;

    CURLcode rrc = curl_easy_perform(curl);
    long rstatus = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &rstatus);
    curl_slist_free_all(headers);
    curl_easy_cleanup(curl);

    g_free(resp->content);
    g_free(resp->reasoning);
    resp->content = g_string_free(rst.content, false);
    resp->reasoning = g_string_free(rst.reasoning, false);
    g_string_free(rst.line_buf, true);
    g_string_free(rst.raw_body, true);
    g_free(rst.cur_event);

    if (rrc == CURLE_OK && rstatus < 400 && rst.got_done && !rst.got_error) {
        if (resp->finish == UNKNOWN) {
            resp->finish = COMPLETE;
        }
        return true;
    }
    return false;
}

LlmResponse *gladius_turn_stream(const ColoConfig *cfg, GPtrArray *messages,
                                 const GladiusTurnOpts *opts, const LlmCallbacks *cb) {
    ensure_curl_global();
    LlmResponse *resp = g_new0(LlmResponse, 1);
    resp->finish = UNKNOWN;
    resp->retry_after_ms = -1;
    resp->gladius_zebench_score = -1.0;
    resp->gladius_quota_pct = -1.0;

    if (!cfg || !messages || messages->len == 0) {
        resp->error_kind = LLM_ERR_CONFIG;
        resp->error = g_strdup("Missing Gladius config or messages");
        return resp;
    }

    if (cb && cb->on_status) {
        cb->on_status("Gladius: ensuring local server", cb->userdata);
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    g_autofree char *ready_err = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, &ready_err)) {
        resp->error_kind = LLM_ERR_CONFIG;
        resp->error = ready_err ? g_steal_pointer(&ready_err)
                                : g_strdup("Could not connect to Gladius server");
        return resp;
    }

    const char *arena_sid = (opts && opts->arena_session_id && *opts->arena_session_id)
                                ? opts->arena_session_id
                                : NULL;
    bool is_aux = opts && opts->is_auxiliary;
    bool auto_delete = (opts && opts->auto_delete) || is_aux;
    if (is_aux) {
        // Auxiliary calls (&digest, separate summarizer) never touch an existing
        // session and never consume prepared/battle frontier models.
        arena_sid = NULL;
    }

    const char *req_model = (opts && opts->model && *opts->model)
                                ? opts->model
                                : ((cfg->model && *cfg->model) ? cfg->model : "max");
    if (is_aux && is_frontier_or_battle_model(req_model)) {
        req_model = "max";
    }
    const char *req_account = (opts && opts->account && *opts->account)
                                  ? opts->account
                                  : ((cfg->gladius_account && *cfg->gladius_account)
                                         ? cfg->gladius_account
                                         : NULL);

    LlmMessage *last_msg = messages->pdata[messages->len - 1];
    g_autofree char *prompt =
        arena_sid ? g_strdup(last_msg->content ? last_msg->content : "")
                  : gladius_pack_initial_prompt(messages);

    g_autoptr(JsonBuilder) jb = json_builder_new();
    json_builder_begin_object(jb);
    if (!arena_sid) {
        json_builder_set_member_name(jb, "model");
        json_builder_add_string_value(jb, req_model);
        if (req_account) {
            json_builder_set_member_name(jb, "account");
            json_builder_add_string_value(jb, req_account);
        }
        if (auto_delete) {
            json_builder_set_member_name(jb, "autoDelete");
            json_builder_add_boolean_value(jb, true);
        }
    }
    if (opts && opts->single_channel && *opts->single_channel) {
        json_builder_set_member_name(jb, "singleChannel");
        json_builder_add_string_value(jb, opts->single_channel);
    }
    json_builder_set_member_name(jb, "prompt");
    json_builder_add_string_value(jb, prompt);
    append_images_json(jb, last_msg->images);
    json_builder_set_member_name(jb, "stream");
    json_builder_add_boolean_value(jb, true);
    json_builder_end_object(jb);

    g_autoptr(JsonGenerator) gen = json_generator_new();
    JsonNode *jroot = json_builder_get_root(jb);
    json_generator_set_root(gen, jroot);
    g_autofree char *payload = json_generator_to_data(gen, NULL);
    json_node_unref(jroot);

    g_autofree char *url =
        arena_sid ? g_strdup_printf("%s/v1/sessions/%s/turns", base_url, arena_sid)
                  : g_strdup_printf("%s/v1/sessions", base_url);

    int max_retries = (cb && cb->max_retries < 0) ? 0 : (cb && cb->max_retries > 0 ? cb->max_retries : 3);

    for (int attempt = 0;; attempt++) {
        // Reset response fields between pre-acceptance retries.
        g_clear_pointer(&resp->content, g_free);
        g_clear_pointer(&resp->reasoning, g_free);
        g_clear_pointer(&resp->error, g_free);
        g_clear_pointer(&resp->raw_error, g_free);
        g_clear_pointer(&resp->gladius_error_code, g_free);
        resp->finish = UNKNOWN;
        resp->http_status = 0;
        resp->error_kind = LLM_ERR_NONE;
        resp->retryable = false;
        resp->retry_after_ms = -1;
        resp->cancelled = false;

        GladiusSseState st = {
            .resp = resp,
            .cb = cb,
            .line_buf = g_string_new(NULL),
            .raw_body = g_string_new(NULL),
            .content = g_string_new(NULL),
            .reasoning = g_string_new(NULL),
            .last_rx_us = g_get_monotonic_time(),
        };

        CURL *curl = curl_easy_init();
        if (!curl) {
            resp->error_kind = LLM_ERR_TRANSPORT;
            resp->error = g_strdup("Failed to initialize libcurl");
            g_string_free(st.line_buf, true);
            g_string_free(st.raw_body, true);
            g_string_free(st.content, true);
            g_string_free(st.reasoning, true);
            return resp;
        }
        llm_configure_curl_ssl(curl);

        struct curl_slist *headers = NULL;
        headers = curl_slist_append(headers, "Content-Type: application/json");
        headers = curl_slist_append(headers, "Accept: text/event-stream");
        g_autofree char *auth = NULL;
        if (token && *token) {
            auth = g_strdup_printf("Authorization: Bearer %s", token);
            headers = curl_slist_append(headers, auth);
        }

        curl_easy_setopt(curl, CURLOPT_URL, url);
        curl_easy_setopt(curl, CURLOPT_POST, 1L);
        curl_easy_setopt(curl, CURLOPT_POSTFIELDS, payload);
        curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)strlen(payload));
        curl_easy_setopt(curl, CURLOPT_HTTPHEADER, headers);
        curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, sse_header_cb);
        curl_easy_setopt(curl, CURLOPT_HEADERDATA, &st);
        curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, sse_write_cb);
        curl_easy_setopt(curl, CURLOPT_WRITEDATA, &st);
        curl_easy_setopt(curl, CURLOPT_NOPROGRESS, 0L);
        curl_easy_setopt(curl, CURLOPT_XFERINFOFUNCTION, sse_progress_cb);
        curl_easy_setopt(curl, CURLOPT_XFERINFODATA, &st);
        curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 15L);
        curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

        CURLcode rc = curl_easy_perform(curl);
        long http_status = 0;
        curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &http_status);
        curl_slist_free_all(headers);
        curl_easy_cleanup(curl);

        if (resp->http_status == 0) {
            resp->http_status = http_status;
        }
        resp->content = g_string_free(st.content, false);
        resp->reasoning = g_string_free(st.reasoning, false);
        g_string_free(st.line_buf, true);
        g_free(st.cur_event);

        bool cancelled = !st.silence_timed_out &&
                         ((cb && cb->should_cancel && cb->should_cancel(cb->userdata)) ||
                          rc == CURLE_ABORTED_BY_CALLBACK);
        if (cancelled) {
            g_string_free(st.raw_body, true);
            resp->cancelled = true;
            resp->error_kind = LLM_ERR_CANCELLED;
            g_free(resp->error);
            resp->error = g_strdup("Cancelled");
            return resp;
        }

        const char *recover_sid = (resp->gladius_session_id && *resp->gladius_session_id)
                                      ? resp->gladius_session_id
                                      : arena_sid;
        // Only recover once Gladius has confirmed the turn started (`event: session`);
        // otherwise a dropped connection before submission on a follow-up turn could
        // read back the previous turn's completed assistant message.
        bool need_recover =
            !st.got_done && !st.got_error && st.got_session && recover_sid &&
            (st.silence_timed_out || rc != CURLE_OK || (st.is_sse && http_status < 400));
        if (need_recover) {
            if (gladius_recover_turn_stream(base_url, token, recover_sid, resp->gladius_channel,
                                            resp, cb)) {
                g_string_free(st.raw_body, true);
                size_t total_in_chars = 0;
                for (guint i = 0; i < messages->len; i++) {
                    const LlmMessage *m = messages->pdata[i];
                    total_in_chars += strlen(m->content ? m->content : "");
                }
                int est_in = (int)(total_in_chars / 4);
                int est_out = (int)((strlen(resp->content) + strlen(resp->reasoning)) / 4);
                resp->usage.prompt_tokens = est_in;
                resp->usage.completion_tokens = est_out;
                resp->usage.total_tokens = est_in + est_out;
                return resp;
            }
        }

        if (st.silence_timed_out) {
            g_string_free(st.raw_body, true);
            resp->error_kind = LLM_ERR_TRANSPORT;
            resp->retryable = !st.got_session;
            g_free(resp->error);
            resp->error = g_strdup("Gladius stream timed out (no keepalive received for 180s)");
            if (resp->retryable && attempt < max_retries) {
                if (!sleep_cancellable(cb, attempt + 1, max_retries, 1500, resp->error)) {
                    resp->cancelled = true;
                    resp->error_kind = LLM_ERR_CANCELLED;
                    return resp;
                }
                continue;
            }
            return resp;
        }

        if (rc != CURLE_OK) {
            g_string_free(st.raw_body, true);
            resp->error_kind = LLM_ERR_TRANSPORT;
            resp->retryable = !st.got_session && (rc == CURLE_COULDNT_CONNECT ||
                                                  rc == CURLE_OPERATION_TIMEDOUT ||
                                                  rc == CURLE_RECV_ERROR);
            resp->error = g_strdup_printf("Gladius connection error: %s", curl_easy_strerror(rc));
        } else if (!st.is_sse && http_status >= 400) {
            g_autofree char *ecode = NULL;
            g_autofree char *emsg = NULL;
            bool srv_retry = false;
            int ra_ms = -1;
            if (extract_gladius_error(st.raw_body->str, http_status, &ecode, &emsg, &srv_retry,
                                      &ra_ms)) {
                resp->gladius_error_code = g_strdup(ecode);
                bool retryable = false;
                resp->error_kind =
                    gladius_classify_error_code(ecode, http_status, srv_retry, &retryable);
                resp->retryable = retryable && !st.got_session;
                if (ra_ms >= 0) {
                    resp->retry_after_ms = ra_ms;
                }
                resp->error =
                    g_strdup_printf("Gladius (%s): %s", ecode ? ecode : "error", emsg ? emsg : "");
            } else {
                bool retryable = false;
                g_autofree char *emsg2 = llm_extract_error_message(st.raw_body->str);
                resp->error_kind =
                    llm_classify_error(http_status, emsg2, st.raw_body->str, NULL, &retryable);
                resp->retryable = retryable && !st.got_session;
                resp->error = g_strdup_printf("Gladius HTTP %ld: %s", http_status, emsg2);
            }
            resp->raw_error = g_strdup(st.raw_body->str);
            g_string_free(st.raw_body, true);
        } else {
            g_string_free(st.raw_body, true);
            if (!st.got_error && !st.got_done && (!resp->content || !*resp->content)) {
                resp->error_kind = LLM_ERR_SERVER;
                resp->retryable = !st.got_session;
                resp->error = g_strdup("Gladius stream ended without a reply");
            } else if (!st.got_error) {
                if (resp->finish == UNKNOWN) {
                    resp->finish = COMPLETE;
                }
                // Estimate cumulative conversation tokens so Colosseum's context gauge
                // and auto-compaction reflect Arena's server-side context accurately.
                size_t total_in_chars = 0;
                for (guint i = 0; i < messages->len; i++) {
                    const LlmMessage *m = messages->pdata[i];
                    total_in_chars += strlen(m->content ? m->content : "");
                }
                int est_in = (int)(total_in_chars / 4);
                int est_out = (int)((strlen(resp->content) + strlen(resp->reasoning)) / 4);
                resp->usage.prompt_tokens = est_in;
                resp->usage.completion_tokens = est_out;
                resp->usage.total_tokens = est_in + est_out;
                return resp;
            }
        }

        if (!resp->retryable || attempt >= max_retries) {
            return resp;
        }
        int delay_ms = resp->retry_after_ms > 0 ? resp->retry_after_ms : (2000 << MIN(attempt, 3));
        delay_ms = CLAMP(delay_ms, 500, GLADIUS_RETRY_AFTER_MAX_MS);
        const char *reason =
            resp->gladius_error_code ? resp->gladius_error_code : "Gladius retryable error";
        if (!sleep_cancellable(cb, attempt + 1, max_retries, delay_ms, reason)) {
            resp->cancelled = true;
            resp->error_kind = LLM_ERR_CANCELLED;
            g_free(resp->error);
            resp->error = g_strdup("Cancelled");
            return resp;
        }
    }
}

// ---------------------------------------------------------------------------
// Management API wrappers
// ---------------------------------------------------------------------------

static LlmModelInfo *parse_prepared_entry(JsonObject *o) {
    const char *id = json_str_or(o, "id", NULL);
    if (!id || !*id) {
        return NULL;
    }
    LlmModelInfo *m = g_new0(LlmModelInfo, 1);
    m->id = g_strdup(id);
    m->kind = LLM_MODEL_PREPARED;
    m->session_id = g_strdup(json_str_or(o, "sessionId", ""));
    m->channel = g_strdup(json_str_or(o, "channel", "a"));
    m->account_id = g_strdup(json_str_or(o, "accountId", ""));
    m->provider_name = g_strdup(json_str_or(o, "provider", "Unknown"));
    m->model_name = g_strdup(json_str_or(o, "modelName", "unknown"));
    m->owned_by = g_strdup(m->provider_name);
    m->zebench_score = json_double_or(o, "zebenchScore", -1.0);
    m->benchmark_kept = json_bool_or(o, "benchmarkKept", false);
    m->used = json_bool_or(o, "used", false);

    if (json_object_has_member(o, "sibling") && !json_object_get_null_member(o, "sibling")) {
        JsonNode *sn = json_object_get_member(o, "sibling");
        if (JSON_NODE_HOLDS_OBJECT(sn)) {
            JsonObject *so = json_node_get_object(sn);
            const char *sch = json_str_or(so, "channel", "?");
            const char *sprov = json_str_or(so, "provider", "?");
            const char *smod = json_str_or(so, "modelName", "?");
            double sscore = json_double_or(so, "zebenchScore", -1.0);
            if (sscore >= 0.0) {
                m->sibling_summary =
                    g_strdup_printf("%s: %s/%s (%.2f)", sch, sprov, smod, sscore);
            } else {
                m->sibling_summary = g_strdup_printf("%s: %s/%s", sch, sprov, smod);
            }
        }
    }

    g_autofree char *ch_up = g_ascii_strup(m->channel ? m->channel : "a", -1);
    g_autofree char *short_sid =
        (m->session_id && strlen(m->session_id) >= 8) ? g_strndup(m->session_id, 8)
                                                      : g_strdup(m->session_id ? m->session_id : "");
    if (m->zebench_score >= 0.0) {
        m->label = g_strdup_printf("[PREP %s] %s / %s · ZeBench %.2f · %s%s", ch_up,
                                   m->provider_name, m->model_name, m->zebench_score, short_sid,
                                   m->used ? " [USED]" : "");
    } else {
        m->label = g_strdup_printf("[PREP %s] %s / %s · %s%s", ch_up, m->provider_name,
                                   m->model_name, short_sid, m->used ? " [USED]" : "");
    }
    return m;
}

static char *join_string_array(JsonObject *o, const char *key) {
    if (!o || !json_object_has_member(o, key) || json_object_get_null_member(o, key)) {
        return g_strdup("");
    }
    JsonNode *n = json_object_get_member(o, key);
    if (!JSON_NODE_HOLDS_ARRAY(n)) {
        return g_strdup("");
    }
    JsonArray *arr = json_node_get_array(n);
    GString *s = g_string_new(NULL);
    guint len = json_array_get_length(arr);
    for (guint i = 0; i < len; i++) {
        const char *item = json_array_get_string_element(arr, i);
        if (!item || !*item) {
            continue;
        }
        if (s->len > 0) {
            g_string_append_c(s, ',');
        }
        g_string_append(s, item);
    }
    return g_string_free(s, false);
}

bool gladius_fetch_models(const ColoConfig *cfg, bool refresh, bool cached_only,
                          GPtrArray **models_out, char **warning_out, char **err_out) {
    *models_out = NULL;
    if (warning_out) {
        *warning_out = NULL;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    const char *path = refresh ? "/v1/models?refresh=true"
                               : (cached_only ? "/v1/models?cached=true" : "/v1/models");
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "GET", path, NULL, refresh ? 60 : 30, &status, &body,
                           err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup_printf("Gladius /v1/models HTTP %ld: %s", status,
                                       emsg ? emsg : (body ? body : ""));
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    g_autoptr(GError) jerr = NULL;
    if (!body || !json_parser_load_from_data(parser, body, -1, &jerr)) {
        if (err_out) {
            *err_out = g_strdup_printf("Invalid JSON from Gladius /v1/models: %s",
                                       jerr ? jerr->message : "parse error");
        }
        return false;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        if (err_out) {
            *err_out = g_strdup("Gladius /v1/models returned unexpected payload");
        }
        return false;
    }
    JsonObject *obj = json_node_get_object(root);
    const char *warn = json_str_or(obj, "warning", NULL);
    if (warning_out && warn && *warn) {
        *warning_out = g_strdup(warn);
    }

    GPtrArray *list = g_ptr_array_new_with_free_func(llm_model_info_free);

    // 1. Prepared frontier chats (sorted by ZeBench score desc from server).
    if (json_object_has_member(obj, "prepared") && !json_object_get_null_member(obj, "prepared")) {
        JsonArray *arr = json_object_get_array_member(obj, "prepared");
        guint len = json_array_get_length(arr);
        for (guint i = 0; i < len; i++) {
            JsonNode *el = json_array_get_element(arr, i);
            if (!JSON_NODE_HOLDS_OBJECT(el)) {
                continue;
            }
            LlmModelInfo *m = parse_prepared_entry(json_node_get_object(el));
            if (m) {
                g_ptr_array_add(list, m);
            }
        }
    }

    // 2. Modes (`frontier`, `battle:a`, `battle:b`).
    if (json_object_has_member(obj, "modes") && !json_object_get_null_member(obj, "modes")) {
        JsonArray *arr = json_object_get_array_member(obj, "modes");
        guint len = json_array_get_length(arr);
        for (guint i = 0; i < len; i++) {
            JsonNode *el = json_array_get_element(arr, i);
            if (!JSON_NODE_HOLDS_OBJECT(el)) {
                continue;
            }
            JsonObject *mo = json_node_get_object(el);
            const char *id = json_str_or(mo, "id", NULL);
            if (!id || !*id) {
                continue;
            }
            LlmModelInfo *m = g_new0(LlmModelInfo, 1);
            m->id = g_strdup(id);
            const char *kind_s = json_str_or(mo, "kind", "battle");
            m->kind = g_str_equal(kind_s, "frontier") ? LLM_MODEL_FRONTIER : LLM_MODEL_BATTLE;
            m->channel = g_strdup(json_str_or(mo, "channel", "a"));
            m->model_name = g_strdup(json_str_or(mo, "name", id));
            m->owned_by = g_strdup("Arena Battle");
            m->zebench_score = -1.0;
            m->label = g_strdup_printf("%s %s",
                                       m->kind == LLM_MODEL_FRONTIER ? "[FRONTIER]" : "[BATTLE]",
                                       m->model_name);
            g_ptr_array_add(list, m);
        }
    }

    // 3. Direct single-chat models (`max` + Arena catalogue).
    if (json_object_has_member(obj, "direct") && !json_object_get_null_member(obj, "direct")) {
        JsonArray *arr = json_object_get_array_member(obj, "direct");
        guint len = json_array_get_length(arr);
        for (guint i = 0; i < len; i++) {
            JsonNode *el = json_array_get_element(arr, i);
            if (!JSON_NODE_HOLDS_OBJECT(el)) {
                continue;
            }
            JsonObject *mo = json_node_get_object(el);
            const char *id = json_str_or(mo, "id", NULL);
            if (!id || !*id) {
                continue;
            }
            LlmModelInfo *m = g_new0(LlmModelInfo, 1);
            m->id = g_strdup(id);
            m->kind = LLM_MODEL_DIRECT;
            m->model_name = g_strdup(json_str_or(mo, "name", id));
            m->owned_by = g_strdup("Direct");
            m->capabilities = join_string_array(mo, "inputModalities");
            m->is_free = json_bool_or(mo, "free", false);
            m->zebench_score = -1.0;
            m->label = g_strdup_printf("[DIRECT] %s%s", m->model_name, m->is_free ? " (free)" : "");
            g_ptr_array_add(list, m);
        }
    }

    *models_out = list;
    return true;
}

bool gladius_fetch_accounts(const ColoConfig *cfg, bool refresh, bool live,
                            GPtrArray **accounts_out, char **err_out) {
    *accounts_out = NULL;
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    const char *path = refresh ? (live ? "/v1/accounts?refresh=true&live=true"
                                       : "/v1/accounts?refresh=true")
                               : "/v1/accounts";
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "GET", path, NULL, live ? 90 : 20, &status, &body,
                           err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup_printf("Gladius /v1/accounts HTTP %ld: %s", status,
                                       emsg ? emsg : "");
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!body || !json_parser_load_from_data(parser, body, -1, NULL)) {
        if (err_out) {
            *err_out = g_strdup("Invalid JSON from Gladius /v1/accounts");
        }
        return false;
    }
    JsonObject *root = json_node_get_object(json_parser_get_root(parser));
    JsonArray *arr = (root && json_object_has_member(root, "accounts"))
                         ? json_object_get_array_member(root, "accounts")
                         : NULL;
    GPtrArray *list = g_ptr_array_new_with_free_func(gladius_account_info_free);
    if (arr) {
        guint len = json_array_get_length(arr);
        for (guint i = 0; i < len; i++) {
            JsonNode *el = json_array_get_element(arr, i);
            if (!JSON_NODE_HOLDS_OBJECT(el)) {
                continue;
            }
            JsonObject *ao = json_node_get_object(el);
            GladiusAccountInfo *a = g_new0(GladiusAccountInfo, 1);
            a->id = g_strdup(json_str_or(ao, "id", ""));
            a->label = g_strdup(json_str_or(ao, "label", a->id));
            a->identity = g_strdup(json_str_or(ao, "identity", ""));
            a->status = g_strdup(json_str_or(ao, "status", "unknown"));
            a->auth_status = g_strdup(json_str_or(ao, "authStatus", "unknown"));
            a->reset_local = g_strdup(json_str_or(ao, "resetLocal", ""));
            a->error = g_strdup(json_str_or(ao, "error", NULL));
            a->enabled = json_bool_or(ao, "enabled", true);
            a->pooled = json_bool_or(ao, "pooled", false);
            a->has_google_password = json_bool_or(ao, "hasGooglePassword", false);
            if (json_object_has_member(ao, "quota") && !json_object_get_null_member(ao, "quota")) {
                JsonNode *qn = json_object_get_member(ao, "quota");
                if (JSON_NODE_HOLDS_OBJECT(qn)) {
                    a->quota_known = true;
                    a->quota_pct = json_double_or(json_node_get_object(qn), "remainingPercent", 0.0);
                }
            }
            if (json_object_has_member(ao, "limits") &&
                !json_object_get_null_member(ao, "limits")) {
                JsonArray *lims = json_object_get_array_member(ao, "limits");
                guint nlim = json_array_get_length(lims);
                for (guint j = 0; j < nlim; j++) {
                    JsonNode *ln = json_array_get_element(lims, j);
                    if (JSON_NODE_HOLDS_OBJECT(ln) &&
                        !json_bool_or(json_node_get_object(ln), "expired", false)) {
                        a->active_limits++;
                    }
                }
            }
            g_ptr_array_add(list, a);
        }
    }
    *accounts_out = list;
    return true;
}

bool gladius_fetch_prepared(const ColoConfig *cfg, bool include_all, GPtrArray **entries_out,
                            char **err_out) {
    *entries_out = NULL;
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    const char *path = include_all ? "/v1/prepared?all=true" : "/v1/prepared";
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "GET", path, NULL, 15, &status, &body, err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup_printf("Gladius /v1/prepared HTTP %ld: %s", status,
                                       emsg ? emsg : "");
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!body || !json_parser_load_from_data(parser, body, -1, NULL)) {
        if (err_out) {
            *err_out = g_strdup("Invalid JSON from Gladius /v1/prepared");
        }
        return false;
    }
    JsonObject *root = json_node_get_object(json_parser_get_root(parser));
    JsonArray *arr = (root && json_object_has_member(root, "entries"))
                         ? json_object_get_array_member(root, "entries")
                         : NULL;
    GPtrArray *list = g_ptr_array_new_with_free_func(llm_model_info_free);
    if (arr) {
        guint len = json_array_get_length(arr);
        for (guint i = 0; i < len; i++) {
            JsonNode *el = json_array_get_element(arr, i);
            if (!JSON_NODE_HOLDS_OBJECT(el)) {
                continue;
            }
            LlmModelInfo *m = parse_prepared_entry(json_node_get_object(el));
            if (m) {
                g_ptr_array_add(list, m);
            }
        }
    }
    *entries_out = list;
    return true;
}

GladiusStatus *gladius_get_status(const ColoConfig *cfg) {
    GladiusStatus *st = g_new0(GladiusStatus, 1);
    st->top_zebench_score = -1.0;
    st->binary_path = gladius_find_binary(cfg);
    st->managed = gladius_is_managed_running();

    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    g_autofree char *err = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, &err)) {
        st->running = false;
        st->error = g_steal_pointer(&err);
        return st;
    }
    st->running = true;
    st->managed = gladius_is_managed_running();
    st->url = g_strdup(base_url);

    long status = 0;
    g_autofree char *hbody = NULL;
    if (http_request_json(base_url, token, "GET", "/v1/health", NULL, 5, &status, &hbody, NULL) &&
        status == 200 && hbody) {
        g_autoptr(JsonParser) p = json_parser_new();
        if (json_parser_load_from_data(p, hbody, -1, NULL)) {
            JsonObject *o = json_node_get_object(json_parser_get_root(p));
            st->active_sessions = (int)json_int_or(o, "activeSessions", 0);
            st->active_turns = (int)json_int_or(o, "activeTurns", 0);
            JsonNode *pn = json_object_get_member(o, "pooledAccounts");
            if (pn && JSON_NODE_HOLDS_ARRAY(pn)) {
                st->pooled_accounts = (int)json_array_get_length(json_node_get_array(pn));
            }
        }
    }

    g_autoptr(GPtrArray) accounts = NULL;
    if (gladius_fetch_accounts(cfg, false, false, &accounts, NULL) && accounts) {
        st->total_accounts = (int)accounts->len;
        for (guint i = 0; i < accounts->len; i++) {
            GladiusAccountInfo *a = accounts->pdata[i];
            if (a->enabled && (!a->status || g_str_equal(a->status, "active"))) {
                st->ready_accounts++;
            }
        }
    }

    g_autoptr(GPtrArray) prepared = NULL;
    if (gladius_fetch_prepared(cfg, false, &prepared, NULL) && prepared) {
        st->unused_prepared = (int)prepared->len;
        if (prepared->len > 0) {
            LlmModelInfo *top = prepared->pdata[0];
            st->top_zebench_score = top->zebench_score;
            st->top_prepared_label = g_strdup_printf(
                "%s/%s (ch %s)", top->provider_name ? top->provider_name : "?",
                top->model_name ? top->model_name : "?", top->channel ? top->channel : "a");
        }
    }
    return st;
}

bool gladius_start_prepare(const ColoConfig *cfg, int count, int parallel, bool no_undo,
                           const char *account, char **job_id_out, char **err_out) {
    if (job_id_out) {
        *job_id_out = NULL;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autoptr(JsonBuilder) jb = json_builder_new();
    json_builder_begin_object(jb);
    json_builder_set_member_name(jb, "count");
    json_builder_add_int_value(jb, CLAMP(count, 1, 100));
    json_builder_set_member_name(jb, "parallel");
    json_builder_add_int_value(jb, CLAMP(parallel, 1, 8));
    json_builder_set_member_name(jb, "noUndo");
    json_builder_add_boolean_value(jb, no_undo);
    if (account && *account) {
        json_builder_set_member_name(jb, "account");
        json_builder_add_string_value(jb, account);
    }
    json_builder_end_object(jb);
    g_autoptr(JsonGenerator) gen = json_generator_new();
    JsonNode *jroot = json_builder_get_root(jb);
    json_generator_set_root(gen, jroot);
    g_autofree char *payload = json_generator_to_data(gen, NULL);
    json_node_unref(jroot);

    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", "/v1/prepared/prepare", payload, 15, &status,
                           &body, err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup_printf("Could not start prepare (HTTP %ld): %s", status,
                                       emsg ? emsg : (body ? body : ""));
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!body || !json_parser_load_from_data(parser, body, -1, NULL)) {
        if (err_out) {
            *err_out = g_strdup("Invalid JSON from /v1/prepared/prepare");
        }
        return false;
    }
    JsonObject *root = json_node_get_object(json_parser_get_root(parser));
    const char *jid = NULL;
    if (root && json_object_has_member(root, "job")) {
        JsonNode *jn = json_object_get_member(root, "job");
        if (JSON_NODE_HOLDS_OBJECT(jn)) {
            jid = json_str_or(json_node_get_object(jn), "id", NULL);
        }
    }
    if (!jid || !*jid) {
        if (err_out) {
            *err_out = g_strdup("Gladius prepare job returned no job id");
        }
        return false;
    }
    if (job_id_out) {
        *job_id_out = g_strdup(jid);
    }
    return true;
}

typedef struct {
    void (*on_line)(const char *stream, const char *line, void *ud);
    bool (*should_cancel)(void *ud);
    void *ud;
    GString *line_buf;
    GString *out_partial;
    GString *err_partial;
    char *cur_event;
    int exit_code;
    bool got_exit;
} JobSseState;

static void flush_job_chunk(JobSseState *st, const char *kind, GString *partial, const char *text,
                            size_t len) {
    g_string_append_len(partial, text, (gssize)len);
    for (;;) {
        char *nl = strchr(partial->str, '\n');
        if (!nl) {
            break;
        }
        size_t l = (size_t)(nl - partial->str);
        g_autofree char *line = g_strndup(partial->str, l);
        g_string_erase(partial, 0, (gssize)(l + 1));
        g_strchomp(line);
        if (*line && st->on_line) {
            st->on_line(kind, line, st->ud);
        }
    }
}

static size_t job_sse_write_cb(char *ptr, size_t size, size_t nmemb, void *userdata) {
    JobSseState *st = userdata;
    size_t n = size * nmemb;
    if (st->should_cancel && st->should_cancel(st->ud)) {
        return 0;
    }
    g_string_append_len(st->line_buf, ptr, (gssize)n);
    for (;;) {
        char *nl = strchr(st->line_buf->str, '\n');
        if (!nl) {
            break;
        }
        size_t l = (size_t)(nl - st->line_buf->str);
        g_autofree char *line = g_strndup(st->line_buf->str, l);
        g_string_erase(st->line_buf, 0, (gssize)(l + 1));
        if (l > 0 && line[l - 1] == '\r') {
            line[l - 1] = '\0';
        }
        if (!*line || line[0] == ':') {
            continue;
        }
        if (g_str_has_prefix(line, "event:")) {
            g_free(st->cur_event);
            st->cur_event = g_strstrip(g_strdup(line + 6));
        } else if (g_str_has_prefix(line, "data:")) {
            const char *payload = line + 5;
            while (*payload == ' ') {
                payload++;
            }
            g_autoptr(JsonParser) p = json_parser_new();
            if (!json_parser_load_from_data(p, payload, -1, NULL)) {
                continue;
            }
            JsonNode *root = json_parser_get_root(p);
            if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
                continue;
            }
            JsonObject *o = json_node_get_object(root);
            if (st->cur_event &&
                (g_str_equal(st->cur_event, "stdout") || g_str_equal(st->cur_event, "stderr"))) {
                const char *b64 = json_str_or(o, "data", NULL);
                if (b64 && *b64) {
                    gsize dlen = 0;
                    g_autofree guchar *decoded = g_base64_decode(b64, &dlen);
                    if (decoded && dlen > 0) {
                        GString *target =
                            g_str_equal(st->cur_event, "stdout") ? st->out_partial : st->err_partial;
                        flush_job_chunk(st, st->cur_event, target, (const char *)decoded, dlen);
                    }
                }
            } else if (st->cur_event && g_str_equal(st->cur_event, "exit")) {
                st->got_exit = true;
                st->exit_code = (int)json_int_or(o, "exitCode", 1);
            }
        }
    }
    return n;
}

static int job_sse_progress_cb(void *userdata, curl_off_t a, curl_off_t b, curl_off_t c,
                               curl_off_t d) {
    (void)a;
    (void)b;
    (void)c;
    (void)d;
    JobSseState *st = userdata;
    if (st->should_cancel && st->should_cancel(st->ud)) {
        return 1;
    }
    return 0;
}

bool gladius_stream_job_events(const ColoConfig *cfg, const char *job_id,
                               void (*on_line)(const char *stream, const char *line, void *ud),
                               bool (*should_cancel)(void *ud), void *ud, int *exit_code_out,
                               char **err_out) {
    ensure_curl_global();
    if (exit_code_out) {
        *exit_code_out = -1;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *url = g_strdup_printf("%s/v1/jobs/%s/events", base_url, job_id);
    JobSseState st = {
        .on_line = on_line,
        .should_cancel = should_cancel,
        .ud = ud,
        .line_buf = g_string_new(NULL),
        .out_partial = g_string_new(NULL),
        .err_partial = g_string_new(NULL),
        .exit_code = -1,
    };
    CURL *curl = curl_easy_init();
    if (!curl) {
        g_string_free(st.line_buf, true);
        g_string_free(st.out_partial, true);
        g_string_free(st.err_partial, true);
        if (err_out) {
            *err_out = g_strdup("Failed to initialize libcurl");
        }
        return false;
    }
    llm_configure_curl_ssl(curl);
    struct curl_slist *headers = NULL;
    headers = curl_slist_append(headers, "Accept: text/event-stream");
    g_autofree char *auth = NULL;
    if (token && *token) {
        auth = g_strdup_printf("Authorization: Bearer %s", token);
        headers = curl_slist_append(headers, auth);
    }
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, headers);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, job_sse_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &st);
    curl_easy_setopt(curl, CURLOPT_NOPROGRESS, 0L);
    curl_easy_setopt(curl, CURLOPT_XFERINFOFUNCTION, job_sse_progress_cb);
    curl_easy_setopt(curl, CURLOPT_XFERINFODATA, &st);
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 10L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    CURLcode rc = curl_easy_perform(curl);
    curl_slist_free_all(headers);
    curl_easy_cleanup(curl);

    if (st.out_partial->len > 0 && st.on_line) {
        g_strchomp(st.out_partial->str);
        if (*st.out_partial->str) {
            st.on_line("stdout", st.out_partial->str, st.ud);
        }
    }
    if (st.err_partial->len > 0 && st.on_line) {
        g_strchomp(st.err_partial->str);
        if (*st.err_partial->str) {
            st.on_line("stderr", st.err_partial->str, st.ud);
        }
    }
    g_string_free(st.line_buf, true);
    g_string_free(st.out_partial, true);
    g_string_free(st.err_partial, true);
    g_free(st.cur_event);

    if (exit_code_out) {
        *exit_code_out = st.exit_code;
    }
    if (rc != CURLE_OK && rc != CURLE_ABORTED_BY_CALLBACK) {
        if (err_out) {
            *err_out = g_strdup_printf("Job event stream failed: %s", curl_easy_strerror(rc));
        }
        return false;
    }
    return true;
}

bool gladius_cancel_job(const ColoConfig *cfg, const char *job_id, char **err_out) {
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *path = g_strdup_printf("/v1/jobs/%s/cancel", job_id);
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", path, "{}", 10, &status, &body, err_out)) {
        return false;
    }
    return status < 400;
}

bool gladius_remove_prepared(const ColoConfig *cfg, const char *session_id, bool keep_remote,
                             int *removed_out, char **err_out) {
    if (removed_out) {
        *removed_out = 0;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *path = g_strdup_printf("/v1/prepared/%s%s", session_id,
                                            keep_remote ? "?keepRemote=true" : "");
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "DELETE", path, NULL, keep_remote ? 10 : 60, &status,
                           &body, err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup(emsg ? emsg : "Failed to remove prepared session");
        }
        return false;
    }
    if (removed_out && body) {
        g_autoptr(JsonParser) p = json_parser_new();
        if (json_parser_load_from_data(p, body, -1, NULL)) {
            JsonObject *o = json_node_get_object(json_parser_get_root(p));
            *removed_out = (int)json_int_or(o, "removed", 0);
        }
    }
    return true;
}

bool gladius_prune_prepared(const ColoConfig *cfg, int *pruned_out, char **err_out) {
    if (pruned_out) {
        *pruned_out = 0;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", "/v1/prepared/prune", "{}", 10, &status, &body,
                           err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup(emsg ? emsg : "Failed to prune prepared sessions");
        }
        return false;
    }
    if (pruned_out && body) {
        g_autoptr(JsonParser) p = json_parser_new();
        if (json_parser_load_from_data(p, body, -1, NULL)) {
            JsonObject *o = json_node_get_object(json_parser_get_root(p));
            *pruned_out = (int)json_int_or(o, "pruned", 0);
        }
    }
    return true;
}

bool gladius_session_undo(const ColoConfig *cfg, const char *arena_session_id, char **err_code_out,
                          char **err_out) {
    if (err_code_out) {
        *err_code_out = NULL;
    }
    if (!arena_session_id || !*arena_session_id) {
        if (err_out) {
            *err_out = g_strdup("No active Arena session to undo");
        }
        return false;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *path = g_strdup_printf("/v1/sessions/%s/undo", arena_session_id);
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", path, "{}", 45, &status, &body, err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *ecode = NULL;
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, &ecode, &emsg, NULL, NULL);
        if (err_code_out && ecode) {
            *err_code_out = g_steal_pointer(&ecode);
        }
        if (err_out) {
            *err_out = g_strdup(emsg ? emsg : "Arena undo failed");
        }
        return false;
    }
    return true;
}

bool gladius_session_stop(const ColoConfig *cfg, const char *arena_session_id, char **err_out) {
    if (!arena_session_id || !*arena_session_id) {
        return true;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *path = g_strdup_printf("/v1/sessions/%s/stop", arena_session_id);
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", path, "{}", 20, &status, &body, err_out)) {
        return false;
    }
    return status < 400;
}

void gladius_recycle_preview_free(GladiusRecyclePreview *p) {
    if (!p) {
        return;
    }
    g_free(p->id);
    g_free(p->label);
    g_free(p->identity);
    g_free(p->remote_delete);
    g_free(p);
}

bool gladius_recycle_preview(const ColoConfig *cfg, const char *account_id,
                             GladiusRecyclePreview **out, char **err_out) {
    if (out) {
        *out = NULL;
    }
    if (!account_id || !*account_id) {
        if (err_out) {
            *err_out = g_strdup("Specify an account ID to preview recycle");
        }
        return false;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *esc = g_uri_escape_string(account_id, NULL, FALSE);
    g_autofree char *path = g_strdup_printf("/v1/accounts/%s/recycle", esc);
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", path, "{\"dryRun\":true}", 15, &status, &body,
                           err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup_printf("Recycle preview failed (HTTP %ld): %s", status,
                                       emsg ? emsg : (body ? body : ""));
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!body || !json_parser_load_from_data(parser, body, -1, NULL)) {
        if (err_out) {
            *err_out = g_strdup("Invalid JSON from /v1/accounts/{id}/recycle");
        }
        return false;
    }
    JsonObject *o = json_node_get_object(json_parser_get_root(parser));
    if (!o) {
        if (err_out) {
            *err_out = g_strdup("Empty response from /v1/accounts/{id}/recycle");
        }
        return false;
    }
    GladiusRecyclePreview *p = g_new0(GladiusRecyclePreview, 1);
    p->id = g_strdup(json_str_or(o, "id", account_id));
    p->label = g_strdup(json_str_or(o, "label", NULL));
    p->identity = g_strdup(json_str_or(o, "identity", NULL));
    p->remote_delete = g_strdup(json_str_or(o, "remoteDelete", NULL));
    p->has_google_password = json_bool_or(o, "hasGooglePassword", false);
    p->local_sessions = (int)json_int_or(o, "localSessions", 0);
    p->local_prepared_labels = (int)json_int_or(o, "localPreparedLabels", 0);
    if (out) {
        *out = p;
    } else {
        gladius_recycle_preview_free(p);
    }
    return true;
}

bool gladius_start_recycle(const ColoConfig *cfg, const char *account_id, int timeout_secs,
                           char **job_id_out, bool *has_google_pw_out, char **err_out) {
    if (job_id_out) {
        *job_id_out = NULL;
    }
    if (has_google_pw_out) {
        *has_google_pw_out = false;
    }
    if (!account_id || !*account_id) {
        if (err_out) {
            *err_out = g_strdup("Specify an account ID to recycle");
        }
        return false;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autoptr(JsonBuilder) jb = json_builder_new();
    json_builder_begin_object(jb);
    json_builder_set_member_name(jb, "confirm");
    json_builder_add_boolean_value(jb, true);
    if (timeout_secs >= 10) {
        json_builder_set_member_name(jb, "timeout");
        json_builder_add_int_value(jb, CLAMP(timeout_secs, 10, 1800));
    }
    json_builder_end_object(jb);
    g_autoptr(JsonGenerator) gen = json_generator_new();
    JsonNode *jroot = json_builder_get_root(jb);
    json_generator_set_root(gen, jroot);
    g_autofree char *payload = json_generator_to_data(gen, NULL);
    json_node_unref(jroot);

    g_autofree char *esc = g_uri_escape_string(account_id, NULL, FALSE);
    g_autofree char *path = g_strdup_printf("/v1/accounts/%s/recycle", esc);
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "POST", path, payload, 20, &status, &body, err_out)) {
        return false;
    }
    if (status >= 400) {
        g_autofree char *emsg = NULL;
        extract_gladius_error(body, status, NULL, &emsg, NULL, NULL);
        if (err_out) {
            *err_out = g_strdup_printf("Could not start recycle (HTTP %ld): %s", status,
                                       emsg ? emsg : (body ? body : ""));
        }
        return false;
    }
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!body || !json_parser_load_from_data(parser, body, -1, NULL)) {
        if (err_out) {
            *err_out = g_strdup("Invalid JSON from /v1/accounts/{id}/recycle");
        }
        return false;
    }
    JsonObject *root = json_node_get_object(json_parser_get_root(parser));
    const char *jid = NULL;
    if (root && json_object_has_member(root, "job")) {
        JsonNode *jn = json_object_get_member(root, "job");
        if (JSON_NODE_HOLDS_OBJECT(jn)) {
            jid = json_str_or(json_node_get_object(jn), "id", NULL);
        }
    }
    if (!jid || !*jid) {
        if (err_out) {
            *err_out = g_strdup("Gladius recycle job returned no job id");
        }
        return false;
    }
    if (has_google_pw_out && root) {
        *has_google_pw_out = json_bool_or(root, "hasGooglePassword", false);
    }
    if (job_id_out) {
        *job_id_out = g_strdup(jid);
    }
    return true;
}

bool gladius_session_delete(const ColoConfig *cfg, const char *arena_session_id, bool delete_remote,
                            char **err_out) {
    if (!arena_session_id || !*arena_session_id) {
        return true;
    }
    g_autofree char *base_url = NULL;
    g_autofree char *token = NULL;
    if (!gladius_ensure_ready(cfg, &base_url, &token, err_out)) {
        return false;
    }
    g_autofree char *path = g_strdup_printf("/v1/sessions/%s%s", arena_session_id,
                                            delete_remote ? "?deleteRemote=true" : "");
    long status = 0;
    g_autofree char *body = NULL;
    if (!http_request_json(base_url, token, "DELETE", path, NULL, delete_remote ? 60 : 10, &status,
                           &body, err_out)) {
        return false;
    }
    return status < 400;
}
