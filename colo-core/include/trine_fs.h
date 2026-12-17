#ifndef COLO_CORE_TRINE_FS_H
#define COLO_CORE_TRINE_FS_H
#include <stddef.h>

/* trine-critical exact file IO. Returns 0 or a negative errno. */
int trine_fs_read_text(const char *path, char **out, size_t *out_len);
int trine_fs_write_text(const char *path, const char *content, size_t len);
void trine_free(void *pointer);

/* Resolve a user path against a workspace root exactly like trine:
 * lexical normalization, canonicalize the longest existing prefix, then
 * reject anything outside the root. Returns 0 and a malloc'd absolute path,
 * -EPERM when it escapes, or another negative errno. */
int trine_resolve_workspace_path(const char *root, const char *user_path, char **out);

#endif
