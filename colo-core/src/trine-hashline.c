/* trine-critical hashline hashing.
 *
 * trine anchors edits with LINE#HASH. The hash is xxh32(seed 0) over the
 * line with trailing spaces/tabs/CR removed (empty lines hash their line
 * number), folded to two characters of a fixed alphabet. Keeping it in the
 * shared core means both harnesses can agree on an anchor's meaning. */
#include "trine_hashline.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define PRIME32_1 2654435761U
#define PRIME32_2 2246822519U
#define PRIME32_3 3266489917U
#define PRIME32_4 668265263U
#define PRIME32_5 374761393U

static const char HASH_ALPHABET[17] = "ZPMQVRWSNKTXJBYH";

static uint32_t rotl(uint32_t value, int bits) {
    return (value << bits) | (value >> (32 - bits));
}

static uint32_t read32le(const unsigned char *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

/* Standard xxHash32. */
static uint32_t xxh32(const void *input, size_t len, uint32_t seed) {
    const unsigned char *p = input;
    const unsigned char *end = p + len;
    uint32_t h;
    if (len >= 16) {
        uint32_t v1 = seed + PRIME32_1 + PRIME32_2;
        uint32_t v2 = seed + PRIME32_2;
        uint32_t v3 = seed;
        uint32_t v4 = seed - PRIME32_1;
        const unsigned char *limit = end - 16;
        while (p <= limit) {
            v1 = rotl(v1 + read32le(p) * PRIME32_2, 13) * PRIME32_1;
            p += 4;
            v2 = rotl(v2 + read32le(p) * PRIME32_2, 13) * PRIME32_1;
            p += 4;
            v3 = rotl(v3 + read32le(p) * PRIME32_2, 13) * PRIME32_1;
            p += 4;
            v4 = rotl(v4 + read32le(p) * PRIME32_2, 13) * PRIME32_1;
            p += 4;
        }
        h = rotl(v1, 1) + rotl(v2, 7) + rotl(v3, 12) + rotl(v4, 18);
    } else {
        h = seed + PRIME32_5;
    }
    h += (uint32_t)len;
    while (p + 4 <= end) {
        h = rotl(h + read32le(p) * PRIME32_3, 17) * PRIME32_4;
        p += 4;
    }
    while (p < end) {
        h = rotl(h + (*p) * PRIME32_5, 11) * PRIME32_1;
        p++;
    }
    h ^= h >> 15;
    h *= PRIME32_2;
    h ^= h >> 13;
    h *= PRIME32_3;
    h ^= h >> 16;
    return h;
}

char *trine_line_hash(const char *content, size_t len, size_t line_number) {
    if (!content) {
        len = 0;
    }
    while (len > 0 && (content[len - 1] == ' ' || content[len - 1] == '\t' ||
                      content[len - 1] == '\r')) {
        len--;
    }
    char number[32];
    const char *input = content;
    size_t input_len = len;
    if (len == 0) {
        int written = snprintf(number, sizeof number, "%zu", line_number);
        input = number;
        input_len = written > 0 ? (size_t)written : 0;
    }
    uint32_t hash = xxh32(input, input_len, 0);
    unsigned char low = (unsigned char)hash;
    char *out = malloc(3);
    if (!out) {
        return NULL;
    }
    out[0] = HASH_ALPHABET[(low >> 4) & 0x0f];
    out[1] = HASH_ALPHABET[low & 0x0f];
    out[2] = '\0';
    return out;
}
