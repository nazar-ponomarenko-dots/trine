#pragma once

// Look up a model's context window in the embedded models.dev-derived catalog.
// Returns 0 when the model is not present. Matching is case-insensitive and supports
// provider-prefixed ids (e.g. "vendor/model"), ":variant" suffixes, and basenames.
int models_db_context_window(const char *model_id);
