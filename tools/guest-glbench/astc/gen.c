// 生成测试图片（未压缩 32 位 TGA），给 astcenc 编码用（见 make-astc.sh）。
// 用法：gen <图案 0|1> <边长> <输出.tga>
// 图案混了渐变、条纹、噪点、锐利边缘和不同透明度，让编码器用上各种块模式和分区。
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static uint32_t hash(uint32_t x) {
    x ^= x >> 16; x *= 0x7feb352d; x ^= x >> 15; x *= 0x846ca68b; x ^= x >> 16;
    return x;
}

int main(int argc, char **argv) {
    if (argc != 4) return 2;
    int pat = atoi(argv[1]), n = atoi(argv[2]);
    FILE *f = fopen(argv[3], "wb");
    uint8_t h[18] = {0, 0, 2};
    h[12] = n & 255; h[13] = n >> 8; h[14] = n & 255; h[15] = n >> 8; h[16] = 32; h[17] = 8;
    fwrite(h, 1, 18, f);
    uint8_t *row = malloc(n * 4);
    for (int y = 0; y < n; y++) {
        for (int x = 0; x < n; x++) {
            double u = (double)x / n, v = (double)y / n;
            double r, g, b, a;
            if (pat == 0) {
                r = 128 + 127 * sin(u * 23 + v * 7);
                g = 255 * v;
                b = (hash(x * 7919 + y * 104729) & 255) * 0.6 + 100 * u;
                a = ((x / 96 + y / 96) % 5) ? 255 : 96 + 150 * u;
                double dx = u - 0.6, dy = v - 0.4;
                if (dx * dx + dy * dy < 0.04) { r = 250; g = 30; b = 40; }
            } else {
                r = 255 * u;
                g = 128 + 127 * cos(v * 31 - u * 5);
                b = ((x / 32) % 2) ^ ((y / 32) % 2) ? 220 : 35;
                a = 255 - (hash(x / 4 + y / 4 * 4096) & 63);
            }
            uint8_t *p = row + x * 4;
            p[0] = b < 0 ? 0 : b > 255 ? 255 : b;  // TGA 是 BGRA
            p[1] = g < 0 ? 0 : g > 255 ? 255 : g;
            p[2] = r < 0 ? 0 : r > 255 ? 255 : r;
            p[3] = a < 0 ? 0 : a > 255 ? 255 : a;
        }
        fwrite(row, 1, n * 4, f);
    }
    fclose(f);
    return 0;
}
