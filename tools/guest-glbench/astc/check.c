// 对照 glbench astc / vkastc 读回的像素（<名字>.out、vk-<名字>.out）和 astcenc 自己解出来的结果（ref-<名字>.ktx）。
// 用法：check <参考目录> <读回目录> [vk]（见 make-astc.sh）
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static uint8_t *load(const char *dir, const char *name, long skip, long want) {
    char path[1024];
    snprintf(path, sizeof path, "%s/%s", dir, name);
    FILE *f = fopen(path, "rb");
    if (!f) { printf("打不开 %s\n", path); exit(1); }
    fseek(f, skip, SEEK_SET);
    uint8_t *p = malloc(want);
    long got = fread(p, 1, want, f);
    fclose(f);
    if (got != want) { printf("%s 只有 %ld 字节，要 %ld\n", path, got, want); exit(1); }
    return p;
}

// KTX 文件头 64 字节 + 键值区 0 字节 + 4 字节图像大小，之后是 RGBA8 像素。
static uint8_t *ref(const char *dir, const char *name, int n) {
    char f[256];
    snprintf(f, sizeof f, "ref-%s.ktx", name);
    return load(dir, f, 68, (long)n * n * 4);
}

static int report(const char *name, const uint8_t *want, const uint8_t *got, int n) {
    long bad = 0;
    int max = 0;
    for (long i = 0; i < (long)n * n; i++) {
        int worst = 0;
        for (int c = 0; c < 4; c++) {
            int d = abs(want[i * 4 + c] - got[i * 4 + c]);
            if (d > worst) worst = d;
        }
        if (worst > max) max = worst;
        if (worst > 2) bad++;
    }
    printf("%-8s %4dx%-4d 最大差 %3d，差超过 2 的像素 %ld 个  %s\n", name, n, n, max, bad, bad ? "不对" : "对");
    return bad == 0;
}

int main(int argc, char **argv) {
    if (argc != 3 && argc != 4) return 2;
    const char *rd = argv[1], *od = argv[2];
    int ok = 1;
    if (argc == 4) {
        // vkastc：blit 成 RGBA8 读回的。sRGB 的 blit 到 sRGB 目标，读回的就是 sRGB 编码值，直接比。
        const char *vk[] = {"t4x4", "t8x8", "t12x12", "s4x4"};
        for (int i = 0; i < 4; i++) {
            char f[64], label[64];
            snprintf(f, sizeof f, "vk-%s.out", vk[i]);
            snprintf(label, sizeof label, "vk-%s", vk[i]);
            ok &= report(label, ref(rd, vk[i], 2048), load(od, f, 0, 2048L * 2048 * 4), 2048);
        }
        printf(ok ? "全部对\n" : "有不对的\n");
        return !ok;
    }
    const char *plain[] = {"t4x4", "t6x6", "t8x8", "t12x12"};
    for (int i = 0; i < 4; i++) {
        char f[64];
        snprintf(f, sizeof f, "%s.out", plain[i]);
        ok &= report(plain[i], ref(rd, plain[i], 2048), load(od, f, 0, 2048L * 2048 * 4), 2048);
    }
    // sRGB：astcenc 给的是 sRGB 编码值，采样后写出来的是线性值。
    uint8_t *s = ref(rd, "s4x4", 2048);
    for (long i = 0; i < 2048L * 2048 * 4; i++) {
        if (i % 4 == 3) continue;
        double v = s[i] / 255.0;
        double lin = v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4);
        s[i] = (uint8_t)lrint(lin * 255);
    }
    ok &= report("s4x4", s, load(od, "s4x4.out", 0, 2048L * 2048 * 4), 2048);
    // 局部更新：中间 [512,1024)² 换成了 u8x8 的同一块。
    uint8_t *sub = ref(rd, "t8x8", 2048), *u = ref(rd, "u8x8", 2048);
    for (int y = 512; y < 1024; y++) memcpy(sub + (y * 2048L + 512) * 4, u + (y * 2048L + 512) * 4, 512 * 4);
    ok &= report("sub8x8", sub, load(od, "sub8x8.out", 0, 2048L * 2048 * 4), 2048);
    ok &= report("mip8x8", ref(rd, "m8x8", 1024), load(od, "mip8x8.out", 0, 1024L * 1024 * 4), 1024);
    printf(ok ? "全部对\n" : "有不对的\n");
    return !ok;
}
