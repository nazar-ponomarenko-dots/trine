#ifndef COLO_CORE_TRINE_HASHLINE_H
#define COLO_CORE_TRINE_HASHLINE_H
#include <stddef.h>

/* Two-character content hash for one hashline line (xxh32, seed 0).
   Returns a malloc'd 3-byte string (caller frees with trine_free), or NULL
   on allocation failure. */
char *trine_line_hash(const char *content, size_t len, size_t line_number);

#endif
