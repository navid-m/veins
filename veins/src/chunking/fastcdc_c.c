/* FastCDC next-chunk scan used by the format's chunker. */

#include <stddef.h>
#include <stdint.h>
#include <string.h>

#define VN_CDC_MIN 16384
#define VN_CDC_AVG 65536
#define VN_CDC_MAX 262144
#define VN_CDC_MASK_S 0x3ffffULL
#define VN_CDC_MASK_L 0x3fffULL

static uint64_t gear_at(const uint8_t *gear, uint8_t c) {
    uint64_t v;
    memcpy(&v, gear + (size_t)c * 8, sizeof(v));
    return v;
}

size_t vn_fastcdc_next(const uint8_t *data, size_t len, const uint8_t *gear) {
    if (len <= VN_CDC_MIN) {
        return len;
    }
    size_t limit = len < VN_CDC_MAX ? len : VN_CDC_MAX;
    size_t normal = VN_CDC_AVG < limit ? VN_CDC_AVG : limit;
    uint64_t fp = 0;
    for (size_t i = VN_CDC_MIN; i < normal; i++) {
        fp = (fp >> 1) + gear_at(gear, data[i]);
        if ((fp & VN_CDC_MASK_S) == 0) {
            return i + 1;
        }
    }
    for (size_t i = normal; i < limit; i++) {
        fp = (fp >> 1) + gear_at(gear, data[i]);
        if ((fp & VN_CDC_MASK_L) == 0) {
            return i + 1;
        }
    }
    return limit;
}
