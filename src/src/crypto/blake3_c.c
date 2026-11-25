/*
 * Minimal scalar BLAKE3 (unkeyed, 256-bit output).
 *
 * This is a direct C transcription of the format's reference implementation.
 * It is linked into vn to keep object-ID hashing practical during large
 * imports. The pure Spectre implementation remains in blake3.sx for tests and
 * for environments where the C object is not linked.
 */

#include <stddef.h>
#include <stdint.h>
#include <string.h>

static const uint32_t IV[8] = {
    0x6a09e667u, 0xbb67ae85u, 0x3c6ef372u, 0xa54ff53au,
    0x510e527fu, 0x9b05688cu, 0x1f83d9abu, 0x5be0cd19u,
};

static const uint8_t MSG[16 * 7] = {
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8,
    3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1,
    10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6,
    12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4,
    9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7,
    11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13,
};

enum {
    CHUNK_START = 1,
    CHUNK_END = 2,
    PARENT = 4,
    ROOT = 8,
};

static inline uint32_t rotr32(uint32_t x, unsigned n) {
    return (x >> n) | (x << (32 - n));
}

static inline void g(uint32_t s[16], int a, int b, int c, int d, uint32_t mx, uint32_t my) {
    uint32_t x0 = s[a] + s[b] + mx;
    uint32_t x3 = rotr32(s[d] ^ x0, 16);
    uint32_t x2 = s[c] + x3;
    uint32_t x1 = rotr32(s[b] ^ x2, 12);
    x0 = x0 + x1 + my;
    x3 = rotr32(x3 ^ x0, 8);
    x2 = x2 + x3;
    x1 = rotr32(x1 ^ x2, 7);
    s[a] = x0;
    s[b] = x1;
    s[c] = x2;
    s[d] = x3;
}

static void compress_into(
    const uint32_t cv[8],
    const uint32_t block[16],
    uint64_t counter,
    uint32_t block_len,
    uint32_t flags,
    uint32_t out[16]
) {
    for (int i = 0; i < 8; i++) out[i] = cv[i];
    out[8] = IV[0];
    out[9] = IV[1];
    out[10] = IV[2];
    out[11] = IV[3];
    out[12] = (uint32_t)counter;
    out[13] = (uint32_t)(counter >> 32);
    out[14] = block_len;
    out[15] = flags;

    for (int r = 0; r < 7; r++) {
        const uint8_t *m = MSG + r * 16;
        g(out, 0, 4, 8, 12, block[m[0]], block[m[1]]);
        g(out, 1, 5, 9, 13, block[m[2]], block[m[3]]);
        g(out, 2, 6, 10, 14, block[m[4]], block[m[5]]);
        g(out, 3, 7, 11, 15, block[m[6]], block[m[7]]);
        g(out, 0, 5, 10, 15, block[m[8]], block[m[9]]);
        g(out, 1, 6, 11, 12, block[m[10]], block[m[11]]);
        g(out, 2, 7, 8, 13, block[m[12]], block[m[13]]);
        g(out, 3, 4, 9, 14, block[m[14]], block[m[15]]);
    }

    for (int i = 0; i < 8; i++) {
        uint32_t lo = out[i];
        uint32_t hi = out[i + 8];
        out[i] = lo ^ hi;
        out[i + 8] = hi ^ cv[i];
    }
}

static void load_block(const uint8_t *src, size_t len, uint32_t block[16]) {
    uint8_t tmp[64];
    memset(tmp, 0, sizeof(tmp));
    if (len > 0) memcpy(tmp, src, len);
    for (int i = 0; i < 16; i++) {
        block[i] = (uint32_t)tmp[i * 4]
            | ((uint32_t)tmp[i * 4 + 1] << 8)
            | ((uint32_t)tmp[i * 4 + 2] << 16)
            | ((uint32_t)tmp[i * 4 + 3] << 24);
    }
}

static void chunk_cv(
    const uint8_t *data,
    size_t len,
    uint64_t chunk_index,
    uint32_t cv[8],
    uint32_t final_block[16],
    uint32_t *final_flags,
    uint32_t *final_len,
    uint64_t *final_counter
) {
    size_t blocks = len == 0 ? 1 : (len + 63) / 64;
    for (int i = 0; i < 8; i++) cv[i] = IV[i];

    uint32_t state[16];
    for (size_t i = 0; i + 1 < blocks; i++) {
        uint32_t block[16];
        load_block(data + i * 64, 64, block);
        uint32_t flags = (i == 0) ? CHUNK_START : 0;
        compress_into(cv, block, chunk_index, 64, flags, state);
        for (int j = 0; j < 8; j++) cv[j] = state[j];
    }

    size_t last = blocks - 1;
    size_t last_len = len - last * 64;
    load_block(data + last * 64, last_len, final_block);
    *final_flags = CHUNK_END | ((last == 0) ? CHUNK_START : 0);
    *final_len = (uint32_t)last_len;
    *final_counter = chunk_index;
}

static void output_cv(
    const uint32_t cv[8],
    const uint32_t block[16],
    uint64_t counter,
    uint32_t block_len,
    uint32_t flags,
    uint32_t out_cv[8]
) {
    uint32_t state[16];
    compress_into(cv, block, counter, block_len, flags, state);
    for (int i = 0; i < 8; i++) out_cv[i] = state[i];
}

static void parent_cv(const uint32_t left[8], const uint32_t right[8], uint32_t out_cv[8]) {
    uint32_t block[16];
    for (int i = 0; i < 8; i++) block[i] = left[i];
    for (int i = 0; i < 8; i++) block[i + 8] = right[i];
    output_cv(IV, block, 0, 64, PARENT, out_cv);
}

void vein_blake3(const uint8_t *data, size_t len, uint8_t out[32]) {
    uint32_t stack[54][8];
    int depth = 0;
    uint64_t chunks = len == 0 ? 1 : (uint64_t)((len + 1023) / 1024);

    for (uint64_t i = 0; i + 1 < chunks; i++) {
        uint32_t cv[8], block[16], flags, block_len;
        uint64_t counter;
        chunk_cv(data + (size_t)i * 1024, 1024, i, cv, block, &flags, &block_len, &counter);
        uint32_t new_cv[8];
        output_cv(cv, block, counter, block_len, flags, new_cv);
        uint64_t total = i + 1;
        while ((total & 1) == 0) {
            depth--;
            parent_cv(stack[depth], new_cv, new_cv);
            total >>= 1;
        }
        memcpy(stack[depth], new_cv, sizeof(new_cv));
        depth++;
    }

    uint64_t last_index = chunks - 1;
    size_t last_off = (size_t)last_index * 1024;
    size_t last_len = len - last_off;
    uint32_t cv[8], block[16], flags, block_len;
    uint64_t counter;
    chunk_cv(data + last_off, last_len, last_index, cv, block, &flags, &block_len, &counter);

    uint32_t cur_cv[8];
    while (depth > 0) {
        output_cv(cv, block, counter, block_len, flags, cur_cv);
        depth--;
        for (int i = 0; i < 8; i++) {
            block[i] = stack[depth][i];
            block[i + 8] = cur_cv[i];
            cv[i] = IV[i];
        }
        flags = PARENT;
        block_len = 64;
        counter = 0;
    }

    uint32_t state[16];
    compress_into(cv, block, counter, block_len, flags | ROOT, state);
    for (int i = 0; i < 8; i++) {
        out[i * 4] = (uint8_t)(state[i] & 255);
        out[i * 4 + 1] = (uint8_t)((state[i] >> 8) & 255);
        out[i * 4 + 2] = (uint8_t)((state[i] >> 16) & 255);
        out[i * 4 + 3] = (uint8_t)((state[i] >> 24) & 255);
    }
}


typedef struct {
    uint32_t stack[54][8];
    int depth;
    uint8_t buf[1024];
    size_t buf_len;
    uint64_t chunk_counter;
} vein_b3_state;

size_t vein_blake3_state_size(void) {
    return sizeof(vein_b3_state);
}

static void state_merge(vein_b3_state *st, uint32_t cv[8]) {
    uint64_t total = st->chunk_counter + 1;
    while ((total & 1) == 0) {
        st->depth--;
        parent_cv(st->stack[st->depth], cv, cv);
        total >>= 1;
    }
    memcpy(st->stack[st->depth], cv, sizeof(uint32_t) * 8);
    st->depth++;
    st->chunk_counter++;
}

static void state_process_full(vein_b3_state *st, const uint8_t *data) {
    uint32_t cv[8], block[16], flags, block_len;
    uint64_t counter;
    chunk_cv(data, 1024, st->chunk_counter, cv, block, &flags, &block_len, &counter);
    uint32_t out_cv[8];
    output_cv(cv, block, counter, block_len, flags, out_cv);
    state_merge(st, out_cv);
}

void vein_blake3_init(void *opaque) {
    vein_b3_state *st = (vein_b3_state *)opaque;
    st->depth = 0;
    st->buf_len = 0;
    st->chunk_counter = 0;
}

void vein_blake3_update(void *opaque, const uint8_t *data, size_t len) {
    vein_b3_state *st = (vein_b3_state *)opaque;
    while (len > 0) {
        if (st->buf_len == 1024) {
            state_process_full(st, st->buf);
            st->buf_len = 0;
        }
        size_t room = 1024 - st->buf_len;
        size_t take = len < room ? len : room;
        memcpy(st->buf + st->buf_len, data, take);
        st->buf_len += take;
        data += take;
        len -= take;
    }
}

void vein_blake3_final(void *opaque, uint8_t out[32]) {
    vein_b3_state *st = (vein_b3_state *)opaque;
    uint32_t cv[8], block[16], flags, block_len;
    uint64_t counter;
    chunk_cv(st->buf, st->buf_len, st->chunk_counter, cv, block, &flags, &block_len, &counter);

    uint32_t cur_cv[8];
    while (st->depth > 0) {
        output_cv(cv, block, counter, block_len, flags, cur_cv);
        st->depth--;
        for (int i = 0; i < 8; i++) {
            block[i] = st->stack[st->depth][i];
            block[i + 8] = cur_cv[i];
            cv[i] = IV[i];
        }
        flags = PARENT;
        block_len = 64;
        counter = 0;
    }

    uint32_t state[16];
    compress_into(cv, block, counter, block_len, flags | ROOT, state);
    for (int i = 0; i < 8; i++) {
        out[i * 4] = (uint8_t)(state[i] & 255);
        out[i * 4 + 1] = (uint8_t)((state[i] >> 8) & 255);
        out[i * 4 + 2] = (uint8_t)((state[i] >> 16) & 255);
        out[i * 4 + 3] = (uint8_t)((state[i] >> 24) & 255);
    }
}
