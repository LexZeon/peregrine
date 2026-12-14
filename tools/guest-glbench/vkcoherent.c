// vkcoherent：在安卓里检查「主机可见 + 一致」显存是不是真的一致。
//
// 用法：vkcoherent [轮数] [每块 MiB]
//
// 游戏每帧把骨骼矩阵、光照参数这类数据写进这种显存，显卡直接读；写的和读的对不上，某一帧的模型就会变黑、闪一下。
// 每一轮都新分配显存（新分配的最容易出事：主机给的新页刚被清零，缓存里可能还留着这些零），三项检查：
//   1. CPU 写、CPU 读：写满一块，稍等再读回来；
//   2. CPU 写、显卡读：写满 A，显卡把 A 拷到 B，CPU 读 B；
//   3. 显卡写、CPU 读：显卡把 A 填成一个值，CPU 读 A。
// 每项打印对不上的 32 位字数（其中多少是 0）。全是 0 才对。
//
// 和 vkastc 一样不依赖 NDK：libc 的函数自己声明，链接时用从安卓里拉出来的 libvulkan.so、libc.so（见 build.sh）。

#include <stddef.h>
#include <stdint.h>
#include <vulkan/vulkan_core.h>

int printf(const char *, ...);
int atoi(const char *);
int fflush(void *);
int usleep(unsigned);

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

#define CHECK(x)                                                    \
    do {                                                            \
        VkResult r_ = (x);                                          \
        if (r_ != VK_SUCCESS) {                                     \
            printf("%s 失败：%d（第 %d 行）\n", #x, r_, __LINE__); \
            fflush(0);                                              \
            return 1;                                               \
        }                                                           \
    } while (0)

static VkPhysicalDevice phys;
static VkDevice dev;
static VkQueue queue;
static VkCommandBuffer cmd;
static VkFence fence;
static VkPhysicalDeviceMemoryProperties memprops;
static uint32_t coherent_type = ~0u;

typedef struct {
    VkBuffer buf;
    VkDeviceMemory mem;
    volatile uint32_t *map;
} Buffer;

static int make_buffer(VkDeviceSize size, Buffer *b) {
    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                             .size = size,
                             .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT};
    CHECK(vkCreateBuffer(dev, &bi, 0, &b->buf));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(dev, b->buf, &req);
    if (!(req.memoryTypeBits & (1u << coherent_type))) {
        printf("缓冲区不能用显存类型 %u\n", coherent_type);
        return 1;
    }
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                               .allocationSize = req.size,
                               .memoryTypeIndex = coherent_type};
    CHECK(vkAllocateMemory(dev, &ai, 0, &b->mem));
    CHECK(vkBindBufferMemory(dev, b->buf, b->mem, 0));
    CHECK(vkMapMemory(dev, b->mem, 0, VK_WHOLE_SIZE, 0, (void **)&b->map));
    return 0;
}

static void free_buffer(Buffer *b) {
    vkUnmapMemory(dev, b->mem);
    vkDestroyBuffer(dev, b->buf, 0);
    vkFreeMemory(dev, b->mem, 0);
}

static int begin(void) {
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                   .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    CHECK(vkResetCommandBuffer(cmd, 0));
    CHECK(vkBeginCommandBuffer(cmd, &bi));
    return 0;
}

// 显卡写完之后让主机这边看得见（一致显存不用 vkInvalidateMappedMemoryRanges，但要有这道屏障）。
static void host_barrier(void) {
    VkMemoryBarrier mb = {.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                          .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
                          .dstAccessMask = VK_ACCESS_HOST_READ_BIT};
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &mb, 0, 0, 0, 0);
}

static int submit_wait(void) {
    CHECK(vkEndCommandBuffer(cmd));
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cmd};
    CHECK(vkQueueSubmit(queue, 1, &si, fence));
    CHECK(vkWaitForFences(dev, 1, &fence, VK_TRUE, ~0ull));
    CHECK(vkResetFences(dev, 1, &fence));
    return 0;
}

static uint32_t pattern(uint32_t round, uint32_t i) {
    return (round * 0x9E3779B9u) ^ (i * 2654435761u) ^ 0xA5A5A5A5u;
}

typedef struct {
    unsigned long bad, zero;
} Count;

static void compare(volatile uint32_t *p, uint32_t words, uint32_t round, int fill, uint32_t fill_value, Count *c) {
    for (uint32_t i = 0; i < words; i++) {
        uint32_t want = fill ? fill_value : pattern(round, i);
        uint32_t got = p[i];
        if (got != want) {
            c->bad++;
            if (got == 0) c->zero++;
        }
    }
}

int main(int argc, char **argv) {
    int rounds = argc > 1 ? atoi(argv[1]) : 200;
    uint32_t mib = argc > 2 ? (uint32_t)atoi(argv[2]) : 4;
    VkDeviceSize size = (VkDeviceSize)mib << 20;
    uint32_t words = (uint32_t)(size / 4);

    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .pApplicationName = "vkcoherent",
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
    printf("设备：%s\n", props.deviceName);
    vkGetPhysicalDeviceMemoryProperties(phys, &memprops);
    for (uint32_t i = 0; i < memprops.memoryTypeCount; i++) {
        VkMemoryPropertyFlags f = memprops.memoryTypes[i].propertyFlags;
        printf("显存类型 %u：%s%s%s%s%s（堆 %u）\n", i, f & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT ? "设备本地 " : "",
               f & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT ? "主机可见 " : "",
               f & VK_MEMORY_PROPERTY_HOST_COHERENT_BIT ? "一致 " : "",
               f & VK_MEMORY_PROPERTY_HOST_CACHED_BIT ? "主机缓存 " : "",
               f & VK_MEMORY_PROPERTY_LAZILY_ALLOCATED_BIT ? "延迟分配 " : "", memprops.memoryTypes[i].heapIndex);
        const VkMemoryPropertyFlags want = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
        if (coherent_type == ~0u && (f & want) == want) coherent_type = i;
    }
    if (coherent_type == ~0u) {
        printf("没有主机可见 + 一致的显存\n");
        return 1;
    }
    printf("用显存类型 %u，每轮新分配 %u MiB，%d 轮\n", coherent_type, mib, rounds);

    float prio = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = 0,
                                  .queueCount = 1, .pQueuePriorities = &prio};
    VkDeviceCreateInfo dci = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
                              .pQueueCreateInfos = &qi};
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

    Count cpu = {0}, to_gpu = {0}, from_gpu = {0};
    int bad_rounds[3] = {0};
    for (int r = 0; r < rounds; r++) {
        Buffer a, b;
        if (make_buffer(size, &a) || make_buffer(size, &b)) return 1;

        // 1. CPU 写、CPU 读。
        for (uint32_t i = 0; i < words; i++) a.map[i] = pattern(r, i);
        usleep(20000);
        unsigned long before = cpu.bad;
        compare(a.map, words, r, 0, 0, &cpu);
        bad_rounds[0] += cpu.bad != before;

        // 2. CPU 写、显卡读。A 刚刚整块写过一遍，这里换一个图案再写一遍，看显卡读到的是不是新的。
        for (uint32_t i = 0; i < words; i++) a.map[i] = pattern(r + 1000000, i);
        if (begin()) return 1;
        VkBufferCopy region = {0, 0, size};
        vkCmdCopyBuffer(cmd, a.buf, b.buf, 1, &region);
        host_barrier();
        if (submit_wait()) return 1;
        before = to_gpu.bad;
        compare(b.map, words, r + 1000000, 0, 0, &to_gpu);
        bad_rounds[1] += to_gpu.bad != before;

        // 3. 显卡写、CPU 读。
        uint32_t value = 0x5A000000u | (uint32_t)r;
        if (begin()) return 1;
        vkCmdFillBuffer(cmd, a.buf, 0, VK_WHOLE_SIZE, value);
        host_barrier();
        if (submit_wait()) return 1;
        before = from_gpu.bad;
        compare(a.map, words, 0, 1, value, &from_gpu);
        bad_rounds[2] += from_gpu.bad != before;

        free_buffer(&a);
        free_buffer(&b);
    }
    printf("CPU 写 → CPU 读：%lu 个字不对（其中 %lu 个是 0），出错的轮数 %d / %d\n", cpu.bad, cpu.zero, bad_rounds[0],
           rounds);
    printf("CPU 写 → 显卡读：%lu 个字不对（其中 %lu 个是 0），出错的轮数 %d / %d\n", to_gpu.bad, to_gpu.zero,
           bad_rounds[1], rounds);
    printf("显卡写 → CPU 读：%lu 个字不对（其中 %lu 个是 0），出错的轮数 %d / %d\n", from_gpu.bad, from_gpu.zero,
           bad_rounds[2], rounds);
    printf("RESULT cpu=%lu to_gpu=%lu from_gpu=%lu\n", cpu.bad, to_gpu.bad, from_gpu.bad);
    fflush(0);
    return 0;
}
