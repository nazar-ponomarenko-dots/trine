#include "config.h"
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef O_CLOEXEC
#define O_CLOEXEC 0
#endif
#ifndef O_BINARY
#define O_BINARY 0
#endif

static const char *const EFFORTS[] = {"off", "low", "medium", "high"};

char *config_path(void) {
    const char *xdg = g_getenv("XDG_CONFIG_HOME");
    const char *base = (xdg && *xdg) ? xdg : g_get_user_config_dir();
    return g_build_filename(base, "colosseum", "config.ini", NULL);
}

static char *normalize_base_url(const char *url) {
    if (!url || !*url) {
        return g_strdup("");
    }
    char *s = g_strdup(url);
    g_strstrip(s);
    size_t len = strlen(s);
    while (len > 0 && s[len - 1] == '/') {
        s[--len] = '\0';
    }
    const char *suffixes[] = {"/chat/completions", "/messages"};
    for (size_t i = 0; i < G_N_ELEMENTS(suffixes); i++) {
        size_t slen = strlen(suffixes[i]);
        if (len > slen && !strcmp(s + len - slen, suffixes[i])) {
            s[len - slen] = '\0';
            len -= slen;
            break;
        }
    }
    return s;
}

const char *config_detect_provider_kind(const char *base_url) {
    if (!base_url || !*base_url) {
        return "openai";
    }
    g_autofree char *low = g_ascii_strdown(base_url, -1);
    if (strstr(low, "api.anthropic.com")) {
        return "anthropic";
    }
    if (strstr(low, "generativelanguage.googleapis.com") && !strstr(low, "/openai")) {
        return "google";
    }
    return "openai";
}

static void provider_free(gpointer data) {
    ProviderConfig *p = data;
    if (!p) {
        return;
    }
    g_free(p->id);
    g_free(p->name);
    g_free(p->kind);
    g_free(p->base_url);
    g_free(p->api_key);
    g_free(p->model);
    g_free(p->model_explore);
    g_free(p->model_work);
    g_free(p->model_review);
    g_free(p->model_title);
    g_free(p->gladius_bin);
    g_free(p->gladius_account);
    g_free(p->user_agent);
    if (p->recent_models) {
        g_ptr_array_unref(p->recent_models);
    }
    g_free(p);
}

static void add_recent_to(GPtrArray *list, const char *model) {
    if (!list || !model || !*model) {
        return;
    }
    for (guint i = 0; i < list->len; i++) {
        if (g_str_equal(list->pdata[i], model)) {
            if (i == 0) {
                return;
            }
            char *existing = g_strdup(list->pdata[i]);
            g_ptr_array_remove_index(list, i);
            g_ptr_array_insert(list, 0, existing);
            return;
        }
    }
    g_ptr_array_insert(list, 0, g_strdup(model));
    while (list->len > 12) {
        g_ptr_array_remove_index(list, list->len - 1);
    }
}

static void load_recent_csv(GPtrArray *list, const char *csv) {
    if (!list || !csv || !*csv) {
        return;
    }
    g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
    for (char **p = parts; *p; p++) {
        char *m = g_strstrip(*p);
        if (!*m) {
            continue;
        }
        bool dup = false;
        for (guint i = 0; i < list->len; i++) {
            if (g_str_equal(list->pdata[i], m)) {
                dup = true;
                break;
            }
        }
        if (!dup && list->len < 12) {
            g_ptr_array_add(list, g_strdup(m));
        }
    }
}

static char *guess_provider_name(const char *url) {
    if (!url || !*url) {
        return g_strdup("Default");
    }
    g_autofree char *low = g_ascii_strdown(url, -1);
    if (strstr(low, "api.openai.com")) {
        return g_strdup("OpenAI");
    }
    if (strstr(low, "api.anthropic.com")) {
        return g_strdup("Anthropic");
    }
    if (strstr(low, "generativelanguage.googleapis.com")) {
        return g_strdup("Google");
    }
    if (strstr(low, "localhost") || strstr(low, "127.0.0.1")) {
        return g_strdup("Local");
    }
    const char *host = strstr(url, "://");
    host = host ? host + 3 : url;
    size_t len = strcspn(host, ":/");
    return len > 0 ? g_strndup(host, len) : g_strdup("Custom");
}

static char *slugify_unique(const ColoConfig *cfg, const char *name) {
    GString *slug = g_string_new(NULL);
    for (const char *p = name ? name : ""; *p && slug->len < 28; p++) {
        if (g_ascii_isalnum(*p)) {
            g_string_append_c(slug, g_ascii_tolower(*p));
        } else if ((*p == ' ' || *p == '-' || *p == '_' || *p == '.') && slug->len > 0 &&
                   slug->str[slug->len - 1] != '-') {
            g_string_append_c(slug, '-');
        }
    }
    while (slug->len > 0 && slug->str[slug->len - 1] == '-') {
        g_string_truncate(slug, slug->len - 1);
    }
    if (!slug->len) {
        g_string_assign(slug, "provider");
    }
    g_autofree char *base = g_string_free(slug, false);
    if (!config_find_provider((ColoConfig *)cfg, base)) {
        return g_strdup(base);
    }
    for (int n = 2; n < 1000; n++) {
        char *cand = g_strdup_printf("%s-%d", base, n);
        if (!config_find_provider((ColoConfig *)cfg, cand)) {
            return cand;
        }
        g_free(cand);
    }
    return g_strdup_printf("%s-x", base);
}

static void sync_from_active(ColoConfig *cfg) {
    ProviderConfig *p = config_active_provider(cfg);
    g_free(cfg->provider_kind);
    g_free(cfg->base_url);
    g_free(cfg->api_key);
    g_free(cfg->model);
    g_free(cfg->model_explore);
    g_free(cfg->model_work);
    g_free(cfg->model_review);
    g_free(cfg->model_title);
    g_free(cfg->gladius_bin);
    g_free(cfg->gladius_account);
    g_ptr_array_set_size(cfg->recent_models, 0);
    if (p) {
        cfg->provider_kind = g_strdup((p->kind && *p->kind) ? p->kind : "openai");
        cfg->base_url = g_strdup(p->base_url ? p->base_url : "");
        cfg->api_key = g_strdup(p->api_key ? p->api_key : "");
        cfg->model = g_strdup(p->model ? p->model : "");
        cfg->model_explore = g_strdup(p->model_explore ? p->model_explore : "");
        cfg->model_work = g_strdup(p->model_work ? p->model_work : "");
        cfg->model_review = g_strdup(p->model_review ? p->model_review : "");
        cfg->model_title = g_strdup(p->model_title ? p->model_title : "");
        cfg->gladius_bin = g_strdup(p->gladius_bin ? p->gladius_bin : "");
        cfg->gladius_account = g_strdup(p->gladius_account ? p->gladius_account : "");
        cfg->gladius_auto_start = p->gladius_auto_start;
        if (p->recent_models) {
            for (guint i = 0; i < p->recent_models->len; i++) {
                g_ptr_array_add(cfg->recent_models, g_strdup(p->recent_models->pdata[i]));
            }
        }
    } else {
        cfg->provider_kind = g_strdup("openai");
        cfg->base_url = g_strdup("");
        cfg->api_key = g_strdup("");
        cfg->model = g_strdup("");
        cfg->model_explore = g_strdup("");
        cfg->model_work = g_strdup("");
        cfg->model_review = g_strdup("");
        cfg->model_title = g_strdup("");
        cfg->gladius_bin = g_strdup("");
        cfg->gladius_account = g_strdup("");
        cfg->gladius_auto_start = false;
    }
}

ProviderConfig *config_find_provider(ColoConfig *cfg, const char *id) {
    if (!cfg || !id || !*id || !cfg->providers) {
        return NULL;
    }
    for (guint i = 0; i < cfg->providers->len; i++) {
        ProviderConfig *p = cfg->providers->pdata[i];
        if (g_str_equal(p->id, id)) {
            return p;
        }
    }
    return NULL;
}

ProviderConfig *config_active_provider(ColoConfig *cfg) {
    if (!cfg || !cfg->providers || !cfg->providers->len) {
        return NULL;
    }
    ProviderConfig *p = config_find_provider(cfg, cfg->active_provider);
    return p ? p : cfg->providers->pdata[0];
}

ProviderConfig *config_upsert_provider(ColoConfig *cfg, const char *id, const char *name,
                                       const char *base_url, const char *api_key,
                                       const char *model) {
    if (!cfg) {
        return NULL;
    }
    g_autofree char *norm_url = normalize_base_url(base_url);
    g_autofree char *clean_name =
        (name && *name) ? g_strstrip(g_strdup(name)) : guess_provider_name(norm_url);
    ProviderConfig *p = (id && *id) ? config_find_provider(cfg, id) : NULL;
    if (!p) {
        p = g_new0(ProviderConfig, 1);
        p->id = (id && *id) ? g_strdup(id) : slugify_unique(cfg, clean_name);
        p->kind = g_strdup(config_detect_provider_kind(norm_url));
        p->model_explore = g_strdup("");
        p->model_work = g_strdup("");
        p->model_review = g_strdup("");
        p->model_title = g_strdup("");
        p->gladius_bin = g_strdup("");
        p->gladius_account = g_strdup("");
        p->user_agent = g_strdup("");
        p->recent_models = g_ptr_array_new_with_free_func(g_free);
        g_ptr_array_add(cfg->providers, p);
    } else if (!p->kind || !*p->kind) {
        g_free(p->kind);
        p->kind = g_strdup(config_detect_provider_kind(norm_url));
    } else if (!g_str_equal(p->kind, "gladius") && g_strcmp0(p->base_url, norm_url) != 0) {
        g_free(p->kind);
        p->kind = g_strdup(config_detect_provider_kind(norm_url));
    }
    g_free(p->name);
    p->name = g_strdup(clean_name);
    g_free(p->base_url);
    p->base_url = g_strdup(norm_url);
    g_free(p->api_key);
    p->api_key = g_strdup(api_key ? api_key : "");
    g_strstrip(p->api_key);
    if (model) {
        g_free(p->model);
        p->model = g_strdup(model);
        g_strstrip(p->model);
        if (*p->model && !config_is_oneshot_prepared(p->model)) {
            add_recent_to(p->recent_models, p->model);
        }
    } else if (!p->model) {
        p->model = g_strdup("");
    }
    if (!cfg->active_provider || !*cfg->active_provider || g_str_equal(cfg->active_provider, p->id)) {
        g_free(cfg->active_provider);
        cfg->active_provider = g_strdup(p->id);
        sync_from_active(cfg);
    }
    return p;
}

ProviderConfig *config_upsert_gladius(ColoConfig *cfg, const char *id, const char *name,
                                      const char *base_url, const char *api_key, const char *model,
                                      const char *gladius_bin, const char *gladius_account,
                                      bool auto_start) {
    if (!cfg) {
        return NULL;
    }
    const char *use_id = (id && *id) ? id : "gladius";
    const char *use_name = (name && *name) ? name : "Gladius (Arena.ai)";
    const char *use_model = (model && *model) ? model : "frontier";
    ProviderConfig *p =
        config_upsert_provider(cfg, use_id, use_name, base_url ? base_url : "",
                               api_key ? api_key : "", use_model);
    if (!p) {
        return NULL;
    }
    g_free(p->kind);
    p->kind = g_strdup("gladius");
    if (gladius_bin) {
        g_free(p->gladius_bin);
        p->gladius_bin = g_strstrip(g_strdup(gladius_bin));
    }
    if (gladius_account) {
        g_free(p->gladius_account);
        p->gladius_account = g_strstrip(g_strdup(gladius_account));
    }
    p->gladius_auto_start = auto_start;
    if (cfg->active_provider && g_str_equal(cfg->active_provider, p->id)) {
        sync_from_active(cfg);
    }
    return p;
}

bool config_select_provider(ColoConfig *cfg, const char *id) {
    ProviderConfig *p = config_find_provider(cfg, id);
    if (!p) {
        return false;
    }
    g_free(cfg->active_provider);
    cfg->active_provider = g_strdup(p->id);
    sync_from_active(cfg);
    return true;
}

bool config_delete_provider(ColoConfig *cfg, const char *id) {
    if (!cfg || !id || !*id) {
        return false;
    }
    for (guint i = 0; i < cfg->providers->len; i++) {
        ProviderConfig *p = cfg->providers->pdata[i];
        if (g_str_equal(p->id, id)) {
            bool was_active = cfg->active_provider && g_str_equal(cfg->active_provider, id);
            g_ptr_array_remove_index(cfg->providers, i);
            if (was_active) {
                g_free(cfg->active_provider);
                if (cfg->providers->len > 0) {
                    ProviderConfig *first = cfg->providers->pdata[0];
                    cfg->active_provider = g_strdup(first->id);
                } else {
                    cfg->active_provider = g_strdup("");
                }
                sync_from_active(cfg);
            }
            return true;
        }
    }
    return false;
}

ColoConfig *config_load(void) {
    ColoConfig *cfg = g_new0(ColoConfig, 1);
    cfg->provider_kind = g_strdup("openai");
    cfg->base_url = g_strdup("");
    cfg->api_key = g_strdup("");
    cfg->model = g_strdup("");
    cfg->model_explore = g_strdup("");
    cfg->model_work = g_strdup("");
    cfg->model_review = g_strdup("");
    cfg->model_title = g_strdup("");
    cfg->gladius_bin = g_strdup("");
    cfg->gladius_account = g_strdup("");
    cfg->gladius_auto_start = false;
    cfg->user_agent = g_strdup("");
    cfg->effort = g_strdup("low");
    cfg->max_tokens = 32768;
    cfg->context_window = 0;
    cfg->context_window_manual = false;
    cfg->show_thoughts = false;
    cfg->thoughts_protocol = false;
    cfg->use_primer = true;
    cfg->auto_title = true;
    cfg->disabled_packs = g_strdup("");
    cfg->agent_mode = g_strdup("agent-coding");
    cfg->agent_name = g_strdup("");
    cfg->agent_role = g_strdup("");
    cfg->system_prompt = g_strdup("");
    cfg->replace_system_prompt = false;
    cfg->disabled_commands = g_strdup("");
    cfg->enabled_commands = g_strdup("");
    cfg->recent_models = g_ptr_array_new_with_free_func(g_free);
    cfg->providers = g_ptr_array_new_with_free_func(provider_free);
    cfg->active_provider = g_strdup("");

    g_autofree char *path = config_path();
    g_autoptr(GKeyFile) kf = g_key_file_new();
    if (g_key_file_load_from_file(kf, path, G_KEY_FILE_NONE, NULL)) {
        // 1. Load named [provider.<id>] sections.
        g_auto(GStrv) groups = g_key_file_get_groups(kf, NULL);
        for (char **g = groups; groups && *g; g++) {
            if (!g_str_has_prefix(*g, "provider.")) {
                continue;
            }
            const char *pid = *g + strlen("provider.");
            if (!*pid) {
                continue;
            }
            g_autofree char *name = g_key_file_get_string(kf, *g, "name", NULL);
            g_autofree char *kind = g_key_file_get_string(kf, *g, "kind", NULL);
            g_autofree char *url = g_key_file_get_string(kf, *g, "base_url", NULL);
            g_autofree char *key = g_key_file_get_string(kf, *g, "api_key", NULL);
            g_autofree char *model = g_key_file_get_string(kf, *g, "model", NULL);
            g_autofree char *recent = g_key_file_get_string(kf, *g, "recent_models", NULL);
            bool is_gladius = kind && g_ascii_strcasecmp(kind, "gladius") == 0;
            if (!is_gladius && (!url || !*url)) {
                continue;
            }
            ProviderConfig *p = NULL;
            if (is_gladius) {
                g_autofree char *gbin = g_key_file_get_string(kf, *g, "gladius_bin", NULL);
                g_autofree char *gacc = g_key_file_get_string(kf, *g, "gladius_account", NULL);
                g_autoptr(GError) berr = NULL;
                bool gauto = g_key_file_get_boolean(kf, *g, "gladius_auto_start", &berr);
                if (berr) {
                    gauto = (!url || !*url);
                }
                p = config_upsert_gladius(cfg, pid, name, url ? url : "", key ? key : "",
                                          (model && *model) ? model : "frontier",
                                          gbin ? gbin : "", gacc ? gacc : "", gauto);
            } else {
                p = config_upsert_provider(cfg, pid, name, url, key, model ? model : "");
                if (p && kind && *kind) {
                    if (g_ascii_strcasecmp(kind, "anthropic") == 0) {
                        g_free(p->kind);
                        p->kind = g_strdup("anthropic");
                    } else if (g_ascii_strcasecmp(kind, "google") == 0 ||
                               g_ascii_strcasecmp(kind, "gemini") == 0) {
                        g_free(p->kind);
                        p->kind = g_strdup("google");
                    } else if (g_ascii_strcasecmp(kind, "openai") == 0) {
                        g_free(p->kind);
                        p->kind = g_strdup("openai");
                    }
                    if (cfg->active_provider && g_str_equal(cfg->active_provider, p->id)) {
                        sync_from_active(cfg);
                    }
                }
            }
            if (p) {
                g_autofree char *me = g_key_file_get_string(kf, *g, "model_explore", NULL);
                g_autofree char *mw = g_key_file_get_string(kf, *g, "model_work", NULL);
                g_autofree char *mr = g_key_file_get_string(kf, *g, "model_review", NULL);
                g_autofree char *mt = g_key_file_get_string(kf, *g, "model_title", NULL);
                if (me && *me && !(is_gladius && config_is_oneshot_prepared(me))) {
                    g_free(p->model_explore);
                    p->model_explore = g_strstrip(g_strdup(me));
                }
                if (mw && *mw && !(is_gladius && config_is_oneshot_prepared(mw))) {
                    g_free(p->model_work);
                    p->model_work = g_strstrip(g_strdup(mw));
                }
                if (mr && *mr && !(is_gladius && config_is_oneshot_prepared(mr))) {
                    g_free(p->model_review);
                    p->model_review = g_strstrip(g_strdup(mr));
                }
                if (mt && *mt && !(is_gladius && config_is_oneshot_prepared(mt))) {
                    g_free(p->model_title);
                    p->model_title = g_strstrip(g_strdup(mt));
                }
                g_autofree char *pua = g_key_file_get_string(kf, *g, "user_agent", NULL);
                if (pua && *pua) {
                    g_free(p->user_agent);
                    p->user_agent = g_strstrip(g_strdup(pua));
                }
                load_recent_csv(p->recent_models, recent);
            }
        }

        // 2. Active provider from [general] or legacy [provider].
        g_autofree char *act = g_key_file_get_string(kf, "general", "active_provider", NULL);
        if (act && *act && config_find_provider(cfg, act)) {
            config_select_provider(cfg, act);
        } else if (cfg->providers->len > 0) {
            ProviderConfig *first = cfg->providers->pdata[0];
            config_select_provider(cfg, first->id);
        }

        // 3. Legacy single [provider] migration if no [provider.<id>] existed.
        if (cfg->providers->len == 0 && g_key_file_has_group(kf, "provider")) {
            g_autofree char *url = g_key_file_get_string(kf, "provider", "base_url", NULL);
            g_autofree char *key = g_key_file_get_string(kf, "provider", "api_key", NULL);
            g_autofree char *model = g_key_file_get_string(kf, "provider", "model", NULL);
            g_autofree char *recent = g_key_file_get_string(kf, "provider", "recent_models", NULL);
            if ((url && *url) || (key && *key) || (model && *model)) {
                ProviderConfig *p =
                    config_upsert_provider(cfg, NULL, NULL, url ? url : "", key ? key : "",
                                           model ? model : "");
                load_recent_csv(p->recent_models, recent);
                config_select_provider(cfg, p->id);
            }
        }

        // 4. Shared settings (read from [general] with fallback to legacy [provider]).
        const char *sec = g_key_file_has_group(kf, "general") ? "general" : "provider";
        g_autofree char *effort = g_key_file_get_string(kf, sec, "effort", NULL);
        if (!effort) {
            effort = g_key_file_get_string(kf, "provider", "effort", NULL);
        }
        if (effort && *effort) {
            config_set_effort(cfg, effort);
        }
        g_autoptr(GError) err = NULL;
        int mt = g_key_file_get_integer(kf, sec, "max_tokens", &err);
        if (err) {
            g_clear_error(&err);
            mt = g_key_file_get_integer(kf, "provider", "max_tokens", &err);
        }
        if (!err && mt >= 256 && mt <= 262144) {
            cfg->max_tokens = mt;
        }
        g_clear_error(&err);
        g_autofree char *gua = g_key_file_get_string(kf, sec, "user_agent", NULL);
        if (!gua) {
            gua = g_key_file_get_string(kf, "provider", "user_agent", NULL);
        }
        if (gua && *gua) {
            g_free(cfg->user_agent);
            cfg->user_agent = g_strstrip(g_strdup(gua));
        }
        bool has_cwm = g_key_file_has_key(kf, sec, "context_window_manual", NULL);
        bool cwm = false;
        if (has_cwm) {
            cwm = g_key_file_get_boolean(kf, sec, "context_window_manual", &err);
            g_clear_error(&err);
        }
        int cw = g_key_file_get_integer(kf, sec, "context_window", &err);
        if (err) {
            g_clear_error(&err);
            cw = g_key_file_get_integer(kf, "provider", "context_window", &err);
        }
        if (!err) {
            if (cw == 0) {
                cfg->context_window = 0;
                cfg->context_window_manual = false;
            } else if (cw >= 4096 && cw <= 4000000) {
                // Migrate legacy auto-written 128000 default to Auto when context_window_manual is absent.
                if (!has_cwm && cw == 128000) {
                    cfg->context_window = 0;
                    cfg->context_window_manual = false;
                } else {
                    cfg->context_window = cw;
                    cfg->context_window_manual = has_cwm ? cwm : true;
                }
            }
        }
        g_clear_error(&err);
        bool st = g_key_file_get_boolean(kf, "ui", "show_thoughts", &err);
        if (!err) {
            cfg->show_thoughts = st;
        }
        g_clear_error(&err);
        bool tp = g_key_file_get_boolean(kf, "protocol", "thoughts", &err);
        if (!err) {
            cfg->thoughts_protocol = tp;
        }
        g_clear_error(&err);
        bool up = g_key_file_get_boolean(kf, "protocol", "primer", &err);
        if (!err) {
            cfg->use_primer = up;
        }
        g_clear_error(&err);
        bool at = g_key_file_get_boolean(kf, "ui", "auto_title", &err);
        if (!err) {
            cfg->auto_title = at;
        }
        g_clear_error(&err);
        g_autofree char *dp = g_key_file_get_string(kf, "protocol", "disabled_packs", NULL);
        if (dp) {
            config_set_disabled_packs(cfg, dp);
        }
        g_autofree char *am = g_key_file_get_string(kf, "protocol", "mode", NULL);
        if (am && *am) {
            config_set_agent_mode(cfg, am);
        }
        g_autofree char *an = g_key_file_get_string(kf, "protocol", "agent_name", NULL);
        g_autofree char *ar = g_key_file_get_string(kf, "protocol", "agent_role", NULL);
        if (an || ar) {
            config_set_agent_identity(cfg, an, ar);
        }
        g_autofree char *sp = g_key_file_get_string(kf, "protocol", "system_prompt", NULL);
        bool rp = g_key_file_get_boolean(kf, "protocol", "replace_prompt", &err);
        if (err) {
            rp = false;
            g_clear_error(&err);
        }
        if (sp || rp) {
            config_set_system_prompt(cfg, sp ? sp : "", rp);
        }
        g_autofree char *dc = g_key_file_get_string(kf, "protocol", "disabled_commands", NULL);
        if (dc) {
            config_set_disabled_commands(cfg, dc);
        }
        g_autofree char *ec = g_key_file_get_string(kf, "protocol", "enabled_commands", NULL);
        if (ec) {
            config_set_enabled_commands(cfg, ec);
        }
    }

    // Environment overrides if config values are empty.
    if (!*cfg->base_url) {
        const char *env_url = g_getenv("COLOSSEUM_BASE_URL");
        if (!env_url || !*env_url) {
            env_url = g_getenv("OPENAI_BASE_URL");
        }
        if (env_url && *env_url) {
            config_set_base_url(cfg, env_url);
        }
    }
    if (!*cfg->api_key) {
        const char *env_key = g_getenv("COLOSSEUM_API_KEY");
        if (!env_key || !*env_key) {
            env_key = g_getenv("OPENAI_API_KEY");
        }
        if (env_key && *env_key) {
            config_set_api_key(cfg, env_key);
        }
    }
    // Native Anthropic / Google env auto-setup when no provider URL is configured yet.
    if (!*cfg->base_url && !*cfg->api_key) {
        const char *ant_key = g_getenv("ANTHROPIC_API_KEY");
        const char *gem_key = g_getenv("GEMINI_API_KEY");
        if (!gem_key || !*gem_key) {
            gem_key = g_getenv("GOOGLE_API_KEY");
        }
        if (ant_key && *ant_key) {
            const char *ant_url = g_getenv("ANTHROPIC_BASE_URL");
            config_set_base_url(cfg, (ant_url && *ant_url) ? ant_url : "https://api.anthropic.com/v1");
            config_set_provider_kind(cfg, "anthropic");
            config_set_api_key(cfg, ant_key);
        } else if (gem_key && *gem_key) {
            const char *gem_url = g_getenv("GEMINI_BASE_URL");
            if (!gem_url || !*gem_url) {
                gem_url = g_getenv("GOOGLE_BASE_URL");
            }
            config_set_base_url(cfg, (gem_url && *gem_url)
                                         ? gem_url
                                         : "https://generativelanguage.googleapis.com/v1beta");
            config_set_provider_kind(cfg, "google");
            config_set_api_key(cfg, gem_key);
        }
    } else if (*cfg->base_url && !*cfg->api_key) {
        if (config_is_anthropic(cfg)) {
            const char *ant_key = g_getenv("ANTHROPIC_API_KEY");
            if (ant_key && *ant_key) {
                config_set_api_key(cfg, ant_key);
            }
        } else if (config_is_google(cfg)) {
            const char *gem_key = g_getenv("GEMINI_API_KEY");
            if (!gem_key || !*gem_key) {
                gem_key = g_getenv("GOOGLE_API_KEY");
            }
            if (gem_key && *gem_key) {
                config_set_api_key(cfg, gem_key);
            }
        }
    }
    const char *env_model = g_getenv("COLOSSEUM_MODEL");
    if (env_model && *env_model && !*cfg->model) {
        config_set_model(cfg, env_model);
    }
    const char *env_me = g_getenv("COLOSSEUM_MODEL_EXPLORE");
    if (env_me && *env_me && (!cfg->model_explore || !*cfg->model_explore)) {
        config_set_slot_model(cfg, MODEL_SLOT_EXPLORE, env_me, NULL);
    }
    const char *env_mw = g_getenv("COLOSSEUM_MODEL_WORK");
    if (env_mw && *env_mw && (!cfg->model_work || !*cfg->model_work)) {
        config_set_slot_model(cfg, MODEL_SLOT_WORK, env_mw, NULL);
    }
    const char *env_mr = g_getenv("COLOSSEUM_MODEL_REVIEW");
    if (env_mr && *env_mr && (!cfg->model_review || !*cfg->model_review)) {
        config_set_slot_model(cfg, MODEL_SLOT_REVIEW, env_mr, NULL);
    }
    const char *env_mt = g_getenv("COLOSSEUM_MODEL_TITLE");
    if (env_mt && *env_mt && (!cfg->model_title || !*cfg->model_title)) {
        config_set_slot_model(cfg, MODEL_SLOT_TITLE, env_mt, NULL);
    }
    const char *env_effort = g_getenv("COLOSSEUM_EFFORT");
    if (env_effort && *env_effort) {
        config_set_effort(cfg, env_effort);
    }
    if (!cfg->gladius_bin || !*cfg->gladius_bin) {
        const char *env_gbin = g_getenv("COLOSSEUM_GLADIUS_BIN");
        if (!env_gbin || !*env_gbin) {
            env_gbin = g_getenv("GLADIUS_BIN");
        }
        if (env_gbin && *env_gbin) {
            g_free(cfg->gladius_bin);
            cfg->gladius_bin = g_strdup(env_gbin);
        }
    }
    if (!cfg->gladius_account || !*cfg->gladius_account) {
        const char *env_gacc = g_getenv("COLOSSEUM_GLADIUS_ACCOUNT");
        if (env_gacc && *env_gacc) {
            g_free(cfg->gladius_account);
            cfg->gladius_account = g_strdup(env_gacc);
        }
    }

    return cfg;
}

bool config_save(const ColoConfig *cfg, GError **err) {
    g_autofree char *path = config_path();
    g_autofree char *dir = g_path_get_dirname(path);
    if (g_mkdir_with_parents(dir, 0700) < 0) {
        g_set_error(err, G_FILE_ERROR, g_file_error_from_errno(errno),
                    "Could not create config directory: %s", g_strerror(errno));
        return false;
    }

    g_autoptr(GKeyFile) kf = g_key_file_new();
    g_key_file_set_string(kf, "general", "active_provider",
                          cfg->active_provider ? cfg->active_provider : "");
    g_key_file_set_string(kf, "general", "effort", cfg->effort ? cfg->effort : "low");
    g_key_file_set_integer(kf, "general", "max_tokens", cfg->max_tokens);
    g_key_file_set_integer(kf, "general", "context_window",
                           cfg->context_window_manual ? cfg->context_window : 0);
    g_key_file_set_boolean(kf, "general", "context_window_manual", cfg->context_window_manual);
    if (cfg->user_agent && *cfg->user_agent) {
        g_key_file_set_string(kf, "general", "user_agent", cfg->user_agent);
    }
    g_key_file_set_boolean(kf, "ui", "show_thoughts", cfg->show_thoughts);
    g_key_file_set_boolean(kf, "ui", "auto_title", cfg->auto_title);
    g_key_file_set_boolean(kf, "protocol", "thoughts", cfg->thoughts_protocol);
    g_key_file_set_boolean(kf, "protocol", "primer", cfg->use_primer);
    if (cfg->disabled_packs && *cfg->disabled_packs) {
        g_key_file_set_string(kf, "protocol", "disabled_packs", cfg->disabled_packs);
    }
    if (cfg->agent_mode && *cfg->agent_mode && !g_str_equal(cfg->agent_mode, "agent-coding")) {
        g_key_file_set_string(kf, "protocol", "mode", cfg->agent_mode);
    }
    if (cfg->agent_name && *cfg->agent_name) {
        g_key_file_set_string(kf, "protocol", "agent_name", cfg->agent_name);
    }
    if (cfg->agent_role && *cfg->agent_role) {
        g_key_file_set_string(kf, "protocol", "agent_role", cfg->agent_role);
    }
    if (cfg->system_prompt && *cfg->system_prompt) {
        g_key_file_set_string(kf, "protocol", "system_prompt", cfg->system_prompt);
    }
    if (cfg->replace_system_prompt) {
        g_key_file_set_boolean(kf, "protocol", "replace_prompt", TRUE);
    }
    if (cfg->disabled_commands && *cfg->disabled_commands) {
        g_key_file_set_string(kf, "protocol", "disabled_commands", cfg->disabled_commands);
    }
    if (cfg->enabled_commands && *cfg->enabled_commands) {
        g_key_file_set_string(kf, "protocol", "enabled_commands", cfg->enabled_commands);
    }

    for (guint i = 0; cfg->providers && i < cfg->providers->len; i++) {
        ProviderConfig *p = cfg->providers->pdata[i];
        g_autofree char *grp = g_strdup_printf("provider.%s", p->id);
        g_key_file_set_string(kf, grp, "name", p->name ? p->name : p->id);
        if (p->kind && *p->kind && !g_str_equal(p->kind, "openai")) {
            g_key_file_set_string(kf, grp, "kind", p->kind);
        }
        g_key_file_set_string(kf, grp, "base_url", p->base_url ? p->base_url : "");
        g_key_file_set_string(kf, grp, "api_key", p->api_key ? p->api_key : "");
        g_key_file_set_string(kf, grp, "model", p->model ? p->model : "");
        if (p->model_explore && *p->model_explore) {
            g_key_file_set_string(kf, grp, "model_explore", p->model_explore);
        }
        if (p->model_work && *p->model_work) {
            g_key_file_set_string(kf, grp, "model_work", p->model_work);
        }
        if (p->model_review && *p->model_review) {
            g_key_file_set_string(kf, grp, "model_review", p->model_review);
        }
        if (p->model_title && *p->model_title) {
            g_key_file_set_string(kf, grp, "model_title", p->model_title);
        }
        if (p->user_agent && *p->user_agent) {
            g_key_file_set_string(kf, grp, "user_agent", p->user_agent);
        }
        if (p->kind && g_str_equal(p->kind, "gladius")) {
            g_key_file_set_boolean(kf, grp, "gladius_auto_start", p->gladius_auto_start);
            if (p->gladius_bin && *p->gladius_bin) {
                g_key_file_set_string(kf, grp, "gladius_bin", p->gladius_bin);
            }
            if (p->gladius_account && *p->gladius_account) {
                g_key_file_set_string(kf, grp, "gladius_account", p->gladius_account);
            }
        }
        if (p->recent_models && p->recent_models->len > 0) {
            g_autoptr(GString) csv = g_string_new(NULL);
            for (guint j = 0; j < p->recent_models->len; j++) {
                g_string_append_printf(csv, "%s%s", j ? "," : "",
                                       (const char *)p->recent_models->pdata[j]);
            }
            g_key_file_set_string(kf, grp, "recent_models", csv->str);
        }
    }

    gsize len = 0;
    g_autofree char *data = g_key_file_to_data(kf, &len, err);
    if (!data) {
        return false;
    }

    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_BINARY, 0600);
    if (fd < 0) {
        g_set_error(err, G_FILE_ERROR, g_file_error_from_errno(errno),
                    "Could not write config: %s", g_strerror(errno));
        return false;
    }
    size_t off = 0;
    while (off < len) {
        ssize_t w = write(fd, data + off, len - off);
        if (w < 0 && errno == EINTR) {
            continue;
        }
        if (w <= 0) {
            int saved = errno;
            close(fd);
            g_set_error(err, G_FILE_ERROR, g_file_error_from_errno(saved),
                        "Could not save config: %s", g_strerror(saved));
            return false;
        }
        off += (size_t)w;
    }
#ifndef _WIN32
    fchmod(fd, 0600);
#endif
    close(fd);
    return true;
}

void config_free(ColoConfig *cfg) {
    if (!cfg) {
        return;
    }
    g_free(cfg->provider_kind);
    g_free(cfg->base_url);
    g_free(cfg->api_key);
    g_free(cfg->model);
    g_free(cfg->model_explore);
    g_free(cfg->model_work);
    g_free(cfg->model_review);
    g_free(cfg->model_title);
    g_free(cfg->gladius_bin);
    g_free(cfg->gladius_account);
    g_free(cfg->user_agent);
    g_free(cfg->effort);
    g_free(cfg->disabled_packs);
    g_free(cfg->agent_mode);
    g_free(cfg->agent_name);
    g_free(cfg->agent_role);
    g_free(cfg->system_prompt);
    g_free(cfg->disabled_commands);
    g_free(cfg->enabled_commands);
    g_free(cfg->active_provider);
    if (cfg->recent_models) {
        g_ptr_array_unref(cfg->recent_models);
    }
    if (cfg->providers) {
        g_ptr_array_unref(cfg->providers);
    }
    g_free(cfg);
}

static ProviderConfig *ensure_active_provider(ColoConfig *cfg) {
    ProviderConfig *p = config_active_provider(cfg);
    if (!p) {
        p = config_upsert_provider(cfg, NULL, NULL, cfg->base_url, cfg->api_key, cfg->model);
    }
    return p;
}

void config_set_base_url(ColoConfig *cfg, const char *url) {
    g_free(cfg->base_url);
    cfg->base_url = normalize_base_url(url);
    if (*cfg->base_url) {
        ProviderConfig *p = ensure_active_provider(cfg);
        g_free(p->base_url);
        p->base_url = g_strdup(cfg->base_url);
        if (!p->kind || !g_str_equal(p->kind, "gladius")) {
            const char *detected = config_detect_provider_kind(cfg->base_url);
            g_free(p->kind);
            p->kind = g_strdup(detected);
            g_free(cfg->provider_kind);
            cfg->provider_kind = g_strdup(detected);
        }
        if (g_str_equal(p->name, "Default")) {
            g_free(p->name);
            p->name = guess_provider_name(p->base_url);
        }
    }
}

void config_set_provider_kind(ColoConfig *cfg, const char *kind) {
    if (!cfg || !kind || !*kind) {
        return;
    }
    const char *norm = "openai";
    if (g_ascii_strcasecmp(kind, "anthropic") == 0) {
        norm = "anthropic";
    } else if (g_ascii_strcasecmp(kind, "google") == 0 ||
               g_ascii_strcasecmp(kind, "gemini") == 0) {
        norm = "google";
    } else if (g_ascii_strcasecmp(kind, "gladius") == 0) {
        norm = "gladius";
    }
    g_free(cfg->provider_kind);
    cfg->provider_kind = g_strdup(norm);
    ProviderConfig *p = config_active_provider(cfg);
    if (p) {
        g_free(p->kind);
        p->kind = g_strdup(norm);
    }
}

void config_set_api_key(ColoConfig *cfg, const char *key) {
    g_free(cfg->api_key);
    cfg->api_key = g_strdup(key ? key : "");
    g_strstrip(cfg->api_key);
    ProviderConfig *p = config_active_provider(cfg);
    if (p) {
        g_free(p->api_key);
        p->api_key = g_strdup(cfg->api_key);
    }
}

void config_set_model(ColoConfig *cfg, const char *model) {
    config_set_slot_model(cfg, MODEL_SLOT_MAIN, model, NULL);
}

const char *config_slot_name(ModelSlot slot) {
    switch (slot) {
    case MODEL_SLOT_MAIN:
        return "main";
    case MODEL_SLOT_EXPLORE:
        return "explore";
    case MODEL_SLOT_WORK:
        return "work";
    case MODEL_SLOT_REVIEW:
        return "review";
    case MODEL_SLOT_TITLE:
        return "title";
    default:
        return "main";
    }
}

bool config_parse_model_slot(const char *name, ModelSlot *out) {
    if (!name || !*name) {
        return false;
    }
    if (g_ascii_strcasecmp(name, "main") == 0 || g_ascii_strcasecmp(name, "default") == 0) {
        if (out) {
            *out = MODEL_SLOT_MAIN;
        }
        return true;
    }
    if (g_ascii_strcasecmp(name, "explore") == 0) {
        if (out) {
            *out = MODEL_SLOT_EXPLORE;
        }
        return true;
    }
    if (g_ascii_strcasecmp(name, "work") == 0 || g_ascii_strcasecmp(name, "worker") == 0) {
        if (out) {
            *out = MODEL_SLOT_WORK;
        }
        return true;
    }
    if (g_ascii_strcasecmp(name, "review") == 0 || g_ascii_strcasecmp(name, "critic") == 0) {
        if (out) {
            *out = MODEL_SLOT_REVIEW;
        }
        return true;
    }
    if (g_ascii_strcasecmp(name, "title") == 0 || g_ascii_strcasecmp(name, "titles") == 0) {
        if (out) {
            *out = MODEL_SLOT_TITLE;
        }
        return true;
    }
    return false;
}

const char *config_get_slot_model(const ColoConfig *cfg, ModelSlot slot) {
    if (!cfg) {
        return "";
    }
    switch (slot) {
    case MODEL_SLOT_MAIN:
        return cfg->model ? cfg->model : "";
    case MODEL_SLOT_EXPLORE:
        return cfg->model_explore ? cfg->model_explore : "";
    case MODEL_SLOT_WORK:
        return cfg->model_work ? cfg->model_work : "";
    case MODEL_SLOT_REVIEW:
        return cfg->model_review ? cfg->model_review : "";
    case MODEL_SLOT_TITLE:
        return cfg->model_title ? cfg->model_title : "";
    default:
        return "";
    }
}

bool config_is_oneshot_prepared(const char *model) {
    if (!model) {
        return false;
    }
    while (*model == ' ' || *model == '\t') {
        model++;
    }
    return g_ascii_strncasecmp(model, "prepared:", 9) == 0;
}

static bool is_gladius_battle_or_frontier_spec(const char *model) {
    if (!model || !*model) {
        return false;
    }
    return config_is_oneshot_prepared(model) || g_ascii_strcasecmp(model, "frontier") == 0 ||
           g_ascii_strcasecmp(model, "battle") == 0 ||
           g_ascii_strncasecmp(model, "battle:", 7) == 0;
}

bool config_set_slot_model(ColoConfig *cfg, ModelSlot slot, const char *model, char **err_out) {
    if (err_out) {
        *err_out = NULL;
    }
    if (!cfg) {
        return false;
    }
    g_autofree char *clean = g_strstrip(g_strdup(model ? model : ""));
    if (slot != MODEL_SLOT_MAIN &&
        (g_ascii_strcasecmp(clean, "inherit") == 0 || g_ascii_strcasecmp(clean, "default") == 0 ||
         g_ascii_strcasecmp(clean, "clear") == 0 || g_ascii_strcasecmp(clean, "none") == 0 ||
         g_str_equal(clean, "-"))) {
        clean[0] = '\0';
    }
    // One-shot prepared chats belong to a single Arena session and can NEVER be saved as
    // reusable subagent or title model defaults.
    if (slot != MODEL_SLOT_MAIN && config_is_gladius(cfg) && *clean) {
        if (config_is_oneshot_prepared(clean)) {
            if (err_out) {
                *err_out = g_strdup(
                    "Prepared chats are single-session only and cannot be reused for subagents or "
                    "titles. Choose 'frontier', 'battle:a', or a direct model instead.");
            }
            return false;
        }
        if (slot == MODEL_SLOT_TITLE && is_gladius_battle_or_frontier_spec(clean)) {
            if (err_out) {
                *err_out = g_strdup(
                    "Session titles require a direct model (e.g. 'max' or a fast direct model), "
                    "not 'frontier' or 'battle:*'.");
            }
            return false;
        }
    }

    char **cfg_field = NULL;
    switch (slot) {
    case MODEL_SLOT_MAIN:
        cfg_field = &cfg->model;
        break;
    case MODEL_SLOT_EXPLORE:
        cfg_field = &cfg->model_explore;
        break;
    case MODEL_SLOT_WORK:
        cfg_field = &cfg->model_work;
        break;
    case MODEL_SLOT_REVIEW:
        cfg_field = &cfg->model_review;
        break;
    case MODEL_SLOT_TITLE:
        cfg_field = &cfg->model_title;
        break;
    default:
        return false;
    }
    g_free(*cfg_field);
    *cfg_field = g_strdup(clean);
    if (*clean && !config_is_oneshot_prepared(clean)) {
        add_recent_to(cfg->recent_models, clean);
    }

    ProviderConfig *p = config_active_provider(cfg);
    if (p) {
        char **p_field = NULL;
        switch (slot) {
        case MODEL_SLOT_MAIN:
            p_field = &p->model;
            break;
        case MODEL_SLOT_EXPLORE:
            p_field = &p->model_explore;
            break;
        case MODEL_SLOT_WORK:
            p_field = &p->model_work;
            break;
        case MODEL_SLOT_REVIEW:
            p_field = &p->model_review;
            break;
        case MODEL_SLOT_TITLE:
            p_field = &p->model_title;
            break;
        default:
            break;
        }
        if (p_field) {
            g_free(*p_field);
            *p_field = g_strdup(clean);
        }
        if (*clean && !config_is_oneshot_prepared(clean)) {
            add_recent_to(p->recent_models, clean);
        }
    }
    return true;
}

bool config_consume_oneshot_prepared(ColoConfig *cfg, const char *claimed_session_id) {
    if (!cfg || !config_is_gladius(cfg) || !config_is_oneshot_prepared(cfg->model)) {
        return false;
    }
    if (claimed_session_id && *claimed_session_id &&
        !strstr(cfg->model, claimed_session_id)) {
        return false;
    }
    config_set_slot_model(cfg, MODEL_SLOT_MAIN, "frontier", NULL);
    return true;
}

static char *sanitize_user_agent(const char *ua) {
    if (!ua) {
        return g_strdup("");
    }
    char *s = g_strdup(ua);
    for (char *p = s; *p; p++) {
        if (*p == '\r' || *p == '\n') {
            *p = ' ';
        }
    }
    g_strstrip(s);
    if (strlen(s) > 256) {
        s[256] = '\0';
        g_strstrip(s);
    }
    return s;
}

void config_set_user_agent(ColoConfig *cfg, const char *ua) {
    if (!cfg) {
        return;
    }
    g_free(cfg->user_agent);
    cfg->user_agent = sanitize_user_agent(ua);
}

void config_set_provider_user_agent(ColoConfig *cfg, const char *provider_id, const char *ua) {
    if (!cfg) {
        return;
    }
    ProviderConfig *p = (provider_id && *provider_id) ? config_find_provider(cfg, provider_id)
                                                      : config_active_provider(cfg);
    if (!p) {
        return;
    }
    g_free(p->user_agent);
    p->user_agent = sanitize_user_agent(ua);
}

const char *config_effective_user_agent(const ColoConfig *cfg) {
    if (cfg) {
        ProviderConfig *p = config_active_provider((ColoConfig *)cfg);
        if (p && p->user_agent && *p->user_agent) {
            return p->user_agent;
        }
        if (cfg->user_agent && *cfg->user_agent) {
            return cfg->user_agent;
        }
    }
    const char *env = g_getenv("COLOSSEUM_USER_AGENT");
    if (env && *env) {
        return env;
    }
    return NULL;
}

void config_set_context_window(ColoConfig *cfg, int context_window) {
    if (!cfg) {
        return;
    }
    if (context_window <= 0) {
        cfg->context_window = 0;
        cfg->context_window_manual = false;
    } else {
        cfg->context_window = CLAMP(context_window, 4096, 4000000);
        cfg->context_window_manual = true;
    }
}

bool config_set_effort(ColoConfig *cfg, const char *effort) {
    if (!effort) {
        return false;
    }
    g_autofree char *low = g_ascii_strdown(effort, -1);
    g_strstrip(low);
    if (g_str_equal(low, "none")) {
        g_free(low);
        low = g_strdup("off");
    }
    for (size_t i = 0; i < G_N_ELEMENTS(EFFORTS); i++) {
        if (g_str_equal(low, EFFORTS[i])) {
            g_free(cfg->effort);
            cfg->effort = g_strdup(EFFORTS[i]);
            return true;
        }
    }
    return false;
}

void config_set_disabled_packs(ColoConfig *cfg, const char *csv) {
    if (!cfg) {
        return;
    }
    g_autoptr(GString) norm = g_string_new(NULL);
    if (csv && *csv) {
        g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
        for (char **p = parts; *p; p++) {
            char *s = g_strstrip(*p);
            if (!*s) {
                continue;
            }
            bool dup = false;
            if (norm->len) {
                g_auto(GStrv) cur = g_strsplit(norm->str, ",", -1);
                for (char **c = cur; *c; c++) {
                    if (g_ascii_strcasecmp(*c, s) == 0) {
                        dup = true;
                        break;
                    }
                }
            }
            if (!dup) {
                g_string_append_printf(norm, "%s%s", norm->len ? "," : "", s);
            }
        }
    }
    g_free(cfg->disabled_packs);
    cfg->disabled_packs = g_string_free(g_steal_pointer(&norm), false);
}

bool config_is_pack_disabled(const ColoConfig *cfg, const char *pack_name) {
    if (!cfg || !cfg->disabled_packs || !*cfg->disabled_packs || !pack_name || !*pack_name) {
        return false;
    }
    g_auto(GStrv) parts = g_strsplit(cfg->disabled_packs, ",", -1);
    for (char **p = parts; *p; p++) {
        char *s = g_strstrip(*p);
        if (*s && g_ascii_strcasecmp(s, pack_name) == 0) {
            return true;
        }
    }
    return false;
}

void config_set_pack_disabled(ColoConfig *cfg, const char *pack_name, bool disabled) {
    if (!cfg || !pack_name || !*pack_name) {
        return;
    }
    g_autoptr(GString) next = g_string_new(NULL);
    if (cfg->disabled_packs && *cfg->disabled_packs) {
        g_auto(GStrv) parts = g_strsplit(cfg->disabled_packs, ",", -1);
        for (char **p = parts; *p; p++) {
            char *s = g_strstrip(*p);
            if (!*s || g_ascii_strcasecmp(s, pack_name) == 0) {
                continue;
            }
            g_string_append_printf(next, "%s%s", next->len ? "," : "", s);
        }
    }
    if (disabled) {
        g_string_append_printf(next, "%s%s", next->len ? "," : "", pack_name);
    }
    g_free(cfg->disabled_packs);
    cfg->disabled_packs = g_string_free(g_steal_pointer(&next), false);
}

void config_set_agent_mode(ColoConfig *cfg, const char *mode) {
    if (!cfg) {
        return;
    }
    g_free(cfg->agent_mode);
    g_autofree char *s = g_strstrip(g_strdup(mode ? mode : ""));
    cfg->agent_mode = g_strdup(*s ? s : "agent-coding");
}

void config_set_agent_identity(ColoConfig *cfg, const char *name, const char *role) {
    if (!cfg) {
        return;
    }
    if (name) {
        g_free(cfg->agent_name);
        cfg->agent_name = g_strstrip(g_strdup(name));
    }
    if (role) {
        g_free(cfg->agent_role);
        cfg->agent_role = g_strstrip(g_strdup(role));
    }
}

void config_set_system_prompt(ColoConfig *cfg, const char *prompt, bool replace) {
    if (!cfg) {
        return;
    }
    if (prompt) {
        g_free(cfg->system_prompt);
        cfg->system_prompt = g_strdup(prompt);
    }
    cfg->replace_system_prompt = replace;
}

static char *normalize_csv_list(const char *csv) {
    g_autoptr(GString) norm = g_string_new(NULL);
    if (csv && *csv) {
        g_auto(GStrv) parts = g_strsplit(csv, ",", -1);
        for (char **p = parts; *p; p++) {
            char *s = g_strstrip(*p);
            if (!*s) {
                continue;
            }
            g_string_append_printf(norm, "%s%s", norm->len ? "," : "", s);
        }
    }
    return g_string_free(g_steal_pointer(&norm), false);
}

void config_set_disabled_commands(ColoConfig *cfg, const char *csv) {
    if (!cfg) {
        return;
    }
    g_free(cfg->disabled_commands);
    cfg->disabled_commands = normalize_csv_list(csv);
}

void config_set_enabled_commands(ColoConfig *cfg, const char *csv) {
    if (!cfg) {
        return;
    }
    g_free(cfg->enabled_commands);
    cfg->enabled_commands = normalize_csv_list(csv);
}

void config_set_gladius_bin(ColoConfig *cfg, const char *bin) {
    if (!cfg) {
        return;
    }
    g_free(cfg->gladius_bin);
    cfg->gladius_bin = g_strstrip(g_strdup(bin ? bin : ""));
    ProviderConfig *p = config_active_provider(cfg);
    if (p) {
        g_free(p->gladius_bin);
        p->gladius_bin = g_strdup(cfg->gladius_bin);
    }
}

void config_set_gladius_account(ColoConfig *cfg, const char *account) {
    if (!cfg) {
        return;
    }
    g_free(cfg->gladius_account);
    cfg->gladius_account = g_strstrip(g_strdup(account ? account : ""));
    ProviderConfig *p = config_active_provider(cfg);
    if (p) {
        g_free(p->gladius_account);
        p->gladius_account = g_strdup(cfg->gladius_account);
    }
}

bool config_is_anthropic(const ColoConfig *cfg) {
    return cfg && cfg->provider_kind && g_str_equal(cfg->provider_kind, "anthropic");
}

bool config_is_google(const ColoConfig *cfg) {
    return cfg && cfg->provider_kind && g_str_equal(cfg->provider_kind, "google");
}

bool config_is_gladius(const ColoConfig *cfg) {
    return cfg && cfg->provider_kind && g_str_equal(cfg->provider_kind, "gladius");
}

bool config_is_connected(const ColoConfig *cfg) {
    if (!cfg) {
        return false;
    }
    if (config_is_gladius(cfg)) {
        return cfg->gladius_auto_start || (cfg->base_url && *cfg->base_url);
    }
    return cfg->base_url && *cfg->base_url && cfg->model && *cfg->model;
}

char *config_chat_url(const ColoConfig *cfg) {
    if (!cfg || !cfg->base_url || !*cfg->base_url) {
        return NULL;
    }
    if (config_is_anthropic(cfg)) {
        return strstr(cfg->base_url, "/v1")
                   ? g_strdup_printf("%s/messages", cfg->base_url)
                   : g_strdup_printf("%s/v1/messages", cfg->base_url);
    }
    if (config_is_google(cfg)) {
        if (!cfg->model || !*cfg->model) {
            return NULL;
        }
        const char *m = cfg->model;
        if (g_str_has_prefix(m, "models/")) {
            m += 7;
        }
        g_autofree char *esc = g_uri_escape_string(m, "-._~", FALSE);
        return strstr(cfg->base_url, "/v1")
                   ? g_strdup_printf("%s/models/%s:streamGenerateContent?alt=sse", cfg->base_url,
                                     esc)
                   : g_strdup_printf("%s/v1beta/models/%s:streamGenerateContent?alt=sse",
                                     cfg->base_url, esc);
    }
    return g_strdup_printf("%s/chat/completions", cfg->base_url);
}

char *config_models_url(const ColoConfig *cfg) {
    if (!cfg || !cfg->base_url || !*cfg->base_url) {
        return NULL;
    }
    if (config_is_anthropic(cfg)) {
        return strstr(cfg->base_url, "/v1")
                   ? g_strdup_printf("%s/models?limit=100", cfg->base_url)
                   : g_strdup_printf("%s/v1/models?limit=100", cfg->base_url);
    }
    if (config_is_google(cfg)) {
        return strstr(cfg->base_url, "/v1")
                   ? g_strdup_printf("%s/models?pageSize=200", cfg->base_url)
                   : g_strdup_printf("%s/v1beta/models?pageSize=200", cfg->base_url);
    }
    return g_strdup_printf("%s/models", cfg->base_url);
}
