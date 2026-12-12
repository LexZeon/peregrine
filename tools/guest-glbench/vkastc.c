// vkastc：在安卓里直接用 Vulkan 测 ASTC 压缩纹理（游戏多半走这条路，不经过 ANGLE）。
//
// 用法：vkastc <目录> [秒数]。目录里放 astcenc 编码的 .astc 文件（见 make-astc.sh）。
//   1. 画面对照：把 ASTC 纹理 blit 成 RGBA8 读回来，写成 <目录>/vk-<名字>.out（主机用 check-astc 对照）；
//   2. 上传：不停新建 2048×2048 的纹理并传数据，量每秒几张；
//   3. 局部更新：已经在用（着色器只读布局）的纹理换一块 256×256，游戏边玩边换纹理就是这样；
//   4. 占用：建 64 张 2048×2048 的 8×8 纹理停 10 秒，留给主机量内存。
//
// 和 glbench 一样不依赖 NDK：libc 的函数自己声明，链接时用从安卓里拉出来的 libvulkan.so、libc.so（见 build.sh）。

#include <stddef.h>
#include <stdint.h>
#include <vulkan/vulkan_core.h>

int printf(const char *, ...);
int atoi(const char *);
int snprintf(char *, size_t, const char *, ...);
void *malloc(size_t);
void free(void *);
void *memcpy(void *, const void *, size_t);
int open(const char *, int, ...);
long read(int, void *, size_t);
long write(int, const void *, size_t);
int close(int);
unsigned sleep(unsigned);
int fflush(void *);
#define O_RDONLY 0
#define O_WRONLY_CREAT_TRUNC 01101
struct timespec { long tv_sec; long tv_nsec; };
int clock_gettime(int, struct timespec *);

typedef struct {
    void (**preinit_array)(void);
    void (**init_array)(void);
    void (**fini_array)(void);
    size_t preinit_array_count, init_array_count, fini_array_count;
} structors_array_t;
void __libc_init(void *raw_args, void (*onexit)(void), int (*slingshot)(int, char **, char **),
                 structors_array_t const *structors) __attribute__((noreturn));
int main(int argc, char **argv);
__attribute__((used)) static void start_main(void *raw_args) {
    static const structors_array_t structors = {0};
    __libc_init(raw_args, 0, (int (*)(int, char **, char **))main, &structors);
}
__attribute__((naked, noreturn)) void _start(void) {
    __asm__("mov x0, sp\n\tbl start_main\n");
}

static double now(void) {
    struct timespec t;
    clock_gettime(1, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

#define CHECK(x)                                                    \
    do {                                                            \
        VkResult r_ = (x);                                          \
        if (r_ != VK_SUCCESS) {                                     \
            printf("%s 失败：%d（第 %d 行）\n", #x, r_, __LINE__); \
            fflush(0);                                              \
            return 1;                                               \
        }                                                           \
    } while (0)

// ---- .astc 文件 ----

typedef struct {
    int bx, by, w, h, size;
    VkFormat format;
    unsigned char *blocks;
} Astc;

static int load_astc(const char *dir, const char *name, int srgb, Astc *a) {
    char path[512];
    snprintf(path, sizeof path, "%s/%s.astc", dir, name);
    int fd = open(path, O_RDONLY);
    unsigned char h[16];
    if (fd < 0 || read(fd, h, 16) != 16 || h[0] != 0x13 || h[1] != 0xAB) {
        printf("读不了 %s\n", path);
        return 0;
    }
    static const unsigned char dims[][2] = {{4, 4}, {5, 4}, {5, 5}, {6, 5}, {6, 6}, {8, 5}, {8, 6},
                                            {8, 8}, {10, 5}, {10, 6}, {10, 8}, {10, 10}, {12, 10}, {12, 12}};
    a->bx = h[4];
    a->by = h[5];
    a->w = h[7] | h[8] << 8 | h[9] << 16;
    a->h = h[10] | h[11] << 8 | h[12] << 16;
    a->format = VK_FORMAT_UNDEFINED;
    // VK_FORMAT_ASTC_4x4_UNORM_BLOCK 起，每种块尺寸是相邻的 UNORM、SRGB 两个值。
    for (int i = 0; i < 14; i++)
        if (dims[i][0] == a->bx && dims[i][1] == a->by)
            a->format = (VkFormat)(VK_FORMAT_ASTC_4x4_UNORM_BLOCK + 2 * i + (srgb ? 1 : 0));
    a->size = ((a->w + a->bx - 1) / a->bx) * ((a->h + a->by - 1) / a->by) * 16;
    a->blocks = malloc(a->size);
    long got = 0, r;
    while (got < a->size && (r = read(fd, a->blocks + got, a->size - got)) > 0) got += r;
    close(fd);
    return a->format != VK_FORMAT_UNDEFINED && got == a->size;
}

// ---- Vulkan ----

static VkPhysicalDevice phys;
static VkDevice dev;
static VkQueue queue;
static VkCommandBuffer cmd;
static VkFence fence;
static VkPhysicalDeviceMemoryProperties memprops;

static uint32_t memory_type(uint32_t bits, VkMemoryPropertyFlags want) {
    for (uint32_t i = 0; i < memprops.memoryTypeCount; i++)
        if ((bits & (1u << i)) && (memprops.memoryTypes[i].propertyFlags & want) == want) return i;
    return 0;
}

typedef struct {
    VkBuffer buf;
    VkDeviceMemory mem;
    unsigned char *map;
} Buffer;

static int make_buffer(VkDeviceSize size, VkBufferUsageFlags usage, Buffer *b) {
    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = size, .usage = usage};
    CHECK(vkCreateBuffer(dev, &bi, 0, &b->buf));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(dev, b->buf, &req);
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size,
                               .memoryTypeIndex = memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                                                                                      VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)};
    CHECK(vkAllocateMemory(dev, &ai, 0, &b->mem));
    CHECK(vkBindBufferMemory(dev, b->buf, b->mem, 0));
    CHECK(vkMapMemory(dev, b->mem, 0, VK_WHOLE_SIZE, 0, (void **)&b->map));
    return 0;
}

typedef struct {
    VkImage img;
    VkDeviceMemory mem;
} Image;

static int make_image(VkFormat format, int w, int h, VkImageUsageFlags usage, Image *im) {
    VkImageCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                            .imageType = VK_IMAGE_TYPE_2D,
                            .format = format,
                            .extent = {w, h, 1},
                            .mipLevels = 1,
                            .arrayLayers = 1,
                            .samples = VK_SAMPLE_COUNT_1_BIT,
                            .tiling = VK_IMAGE_TILING_OPTIMAL,
                            .usage = usage,
                            .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED};
    CHECK(vkCreateImage(dev, &ci, 0, &im->img));
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(dev, im->img, &req);
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size,
                               .memoryTypeIndex = memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)};
    CHECK(vkAllocateMemory(dev, &ai, 0, &im->mem));
    CHECK(vkBindImageMemory(dev, im->img, im->mem, 0));
    return 0;
}

static void free_image(Image *im) {
    vkDestroyImage(dev, im->img, 0);
    vkFreeMemory(dev, im->mem, 0);
}

static void barrier(VkImage img, VkImageLayout from, VkImageLayout to) {
    VkImageMemoryBarrier b = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                              .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
                              .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
                              .oldLayout = from,
                              .newLayout = to,
                              .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                              .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                              .image = img,
                              .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, 0, 0, 0, 1,
                         &b);
}

static int begin(void) {
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                   .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    CHECK(vkResetCommandBuffer(cmd, 0));
    CHECK(vkBeginCommandBuffer(cmd, &bi));
    return 0;
}

static int submit_wait(void) {
    CHECK(vkEndCommandBuffer(cmd));
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cmd};
    CHECK(vkQueueSubmit(queue, 1, &si, fence));
    CHECK(vkWaitForFences(dev, 1, &fence, VK_TRUE, ~0ull));
    CHECK(vkResetFences(dev, 1, &fence));
    return 0;
}

static Buffer staging, readback;

static void upload(const Astc *a, VkImage img) {
    VkBufferImageCopy c = {.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, .imageExtent = {a->w, a->h, 1}};
    barrier(img, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
    vkCmdCopyBufferToImage(cmd, staging.buf, img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
    barrier(img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL);
}

// 传上去、blit 成 RGBA8、读回来写成 vk-<名字>.out。sRGB 纹理 blit 到 sRGB 目标，读回的仍是 sRGB 编码值。
static int check_one(const char *dir, const char *name, int srgb) {
    Astc a;
    if (!load_astc(dir, name, srgb, &a)) return 1;
    memcpy(staging.map, a.blocks, a.size);
    Image src, dst;
    if (make_image(a.format, a.w, a.h, VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT |
                                           VK_IMAGE_USAGE_TRANSFER_SRC_BIT, &src) ||
        make_image(srgb ? VK_FORMAT_R8G8B8A8_SRGB : VK_FORMAT_R8G8B8A8_UNORM, a.w, a.h,
                   VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT, &dst))
        return 1;
    if (begin()) return 1;
    upload(&a, src.img);
    barrier(src.img, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
    barrier(dst.img, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
    VkImageBlit blit = {.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1},
                        .srcOffsets = {{0, 0, 0}, {a.w, a.h, 1}},
                        .dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1},
                        .dstOffsets = {{0, 0, 0}, {a.w, a.h, 1}}};
    vkCmdBlitImage(cmd, src.img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, dst.img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1,
                   &blit, VK_FILTER_NEAREST);
    barrier(dst.img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
    VkBufferImageCopy c = {.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, .imageExtent = {a.w, a.h, 1}};
    vkCmdCopyImageToBuffer(cmd, dst.img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, readback.buf, 1, &c);
    if (submit_wait()) return 1;
    char path[512];
    snprintf(path, sizeof path, "%s/vk-%s.out", dir, name);
    int fd = open(path, O_WRONLY_CREAT_TRUNC, 0644);
    long left = (long)a.w * a.h * 4, off = 0, r;
    while (left > 0 && (r = write(fd, readback.map + off, left)) > 0) off += r, left -= r;
    close(fd);
    free_image(&src);
    free_image(&dst);
    free(a.blocks);
    printf("  vk-%s：%dx%d 已读回\n", name, a.w, a.h);
    return 0;
}

static const VkImageUsageFlags TEXTURE =
    VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;

static int upload_bench(const char *dir, const char *name, double seconds) {
    Astc a;
    if (!load_astc(dir, name, 0, &a)) return 1;
    memcpy(staging.map, a.blocks, a.size);
    Image im[8];
    int n = 0;
    double start = now();
    while (now() - start < seconds) {
        for (int i = 0; i < 8; i++)
            if (make_image(a.format, a.w, a.h, TEXTURE, &im[i])) return 1;
        if (begin()) return 1;
        for (int i = 0; i < 8; i++) upload(&a, im[i].img);
        if (submit_wait()) return 1;
        for (int i = 0; i < 8; i++) free_image(&im[i]);
        n += 8;
    }
    double t = now() - start;
    printf("上传 %s（%dx%d，新建纹理）：%.0f 张/秒，每张 %.2f 毫秒\n", name + 1, a.w, a.h, n / t, t / n * 1e3);
    printf("RESULT vk_upload_%s_per_s=%.1f\n", name + 1, n / t);
    free(a.blocks);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        printf("用法：vkastc <目录> [秒数]\n");
        return 2;
    }
    const char *dir = argv[1];
    double seconds = argc > 2 ? atoi(argv[2]) : 3;

    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .pApplicationName = "vkastc",
                             .apiVersion = VK_API_VERSION_1_1};
    VkInstanceCreateInfo ici = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance inst;
    CHECK(vkCreateInstance(&ici, 0, &inst));
    uint32_t count = 1;
    vkEnumeratePhysicalDevices(inst, &count, &phys);
    if (!count) {
        printf("没有 Vulkan 设备\n");
        return 1;
    }
    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(phys, &props);
    VkPhysicalDeviceFeatures feat;
    vkGetPhysicalDeviceFeatures(phys, &feat);
    VkFormatProperties fp;
    vkGetPhysicalDeviceFormatProperties(phys, VK_FORMAT_ASTC_8x8_UNORM_BLOCK, &fp);
    printf("设备：%s\n", props.deviceName);
    printf("textureCompressionASTC_LDR=%u；ASTC 8x8 线性排布 %#x，优化排布 %#x\n", feat.textureCompressionASTC_LDR,
           fp.linearTilingFeatures, fp.optimalTilingFeatures);
    if (!feat.textureCompressionASTC_LDR) return 1;
    vkGetPhysicalDeviceMemoryProperties(phys, &memprops);

    float prio = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = 0,
                                  .queueCount = 1, .pQueuePriorities = &prio};
    VkPhysicalDeviceFeatures want = {.textureCompressionASTC_LDR = VK_TRUE};
    VkDeviceCreateInfo dci = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
                              .pQueueCreateInfos = &qi, .pEnabledFeatures = &want};
    CHECK(vkCreateDevice(phys, &dci, 0, &dev));
    vkGetDeviceQueue(dev, 0, 0, &queue);
    VkCommandPoolCreateInfo pci = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                                   .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT};
    VkCommandPool pool;
    CHECK(vkCreateCommandPool(dev, &pci, 0, &pool));
    VkCommandBufferAllocateInfo cai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = pool,
                                       .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
    CHECK(vkAllocateCommandBuffers(dev, &cai, &cmd));
    VkFenceCreateInfo fci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    CHECK(vkCreateFence(dev, &fci, 0, &fence));
    if (make_buffer(4 << 20, VK_BUFFER_USAGE_TRANSFER_SRC_BIT, &staging) ||
        make_buffer(16 << 20, VK_BUFFER_USAGE_TRANSFER_DST_BIT, &readback))
        return 1;

    printf("画面对照（读回的像素写到 %s/vk-*.out）：\n", dir);
    if (check_one(dir, "t4x4", 0) || check_one(dir, "t8x8", 0) || check_one(dir, "t12x12", 0) ||
        check_one(dir, "s4x4", 1))
        return 1;

    if (upload_bench(dir, "t4x4", seconds) || upload_bench(dir, "t8x8", seconds) ||
        upload_bench(dir, "t12x12", seconds))
        return 1;

    // 局部更新：纹理已经在着色器只读布局，每次换一块 256×256（缓冲区里按整张图的行宽取）。
    Astc a;
    if (!load_astc(dir, "u8x8", 0, &a)) return 1;
    memcpy(staging.map, a.blocks, a.size);
    Image im;
    if (make_image(a.format, a.w, a.h, TEXTURE, &im) || begin()) return 1;
    upload(&a, im.img);
    if (submit_wait()) return 1;
    int n = 0;
    double start = now();
    while (now() - start < seconds) {
        int x = (n % 8) * 256, y = (n / 8 % 8) * 256;
        if (begin()) return 1;
        barrier(im.img, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
        VkBufferImageCopy c = {.bufferOffset = ((VkDeviceSize)(y / 8) * (a.w / 8) + x / 8) * 16,
                               .bufferRowLength = a.w,
                               .bufferImageHeight = a.h,
                               .imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1},
                               .imageOffset = {x, y, 0},
                               .imageExtent = {256, 256, 1}};
        vkCmdCopyBufferToImage(cmd, staging.buf, im.img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
        barrier(im.img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL);
        if (submit_wait()) return 1;
        n++;
    }
    double t = now() - start;
    printf("局部更新 8x8（2048x2048 里换 256x256）：%.0f 次/秒，每次 %.3f 毫秒\n", n / t, t / n * 1e3);
    printf("RESULT vk_update_8x8_per_s=%.1f\n", n / t);
    free_image(&im);

    // 占用：64 张 2048×2048 的 8×8 纹理，原样共 64 MiB。
    Image keep[64];
    for (int i = 0; i < 64; i++) {
        if (make_image(a.format, a.w, a.h, TEXTURE, &keep[i]) || begin()) return 1;
        upload(&a, keep[i].img);
        if (submit_wait()) return 1;
    }
    printf("HOLD 64 张 8x8 纹理已建好，停 10 秒\n");
    fflush(0);
    sleep(10);
    for (int i = 0; i < 64; i++) free_image(&keep[i]);
    vkDeviceWaitIdle(dev);
    printf("RESULT vk_done=1\n");
    return 0;
}
