/* Thin adapter from the veins runtime to the vendored BLAKE3 C library. */

#include "blake3/blake3.h"

#include <stddef.h>
#include <stdint.h>

void veins_blake3(const uint8_t *data, size_t len, uint8_t out[32]) {
    blake3_hasher hasher;
    blake3_hasher_init(&hasher);
    blake3_hasher_update(&hasher, data, len);
    blake3_hasher_finalize(&hasher, out, 32);
}

size_t veins_blake3_state_size(void) {
    return sizeof(blake3_hasher);
}

void veins_blake3_init(void *state) {
    blake3_hasher_init((blake3_hasher *)state);
}

void veins_blake3_update(void *state, const uint8_t *data, size_t len) {
    blake3_hasher_update((blake3_hasher *)state, data, len);
}

void veins_blake3_final(void *state, uint8_t out[32]) {
    blake3_hasher_finalize((const blake3_hasher *)state, out, 32);
}
