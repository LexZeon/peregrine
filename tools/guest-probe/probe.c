/*
 * guest-probe：在安卓客户机里跑、和主机上 `peregrine bench` 完全相同的两段代码，
 * 用来直接对比「同一段代码在虚拟机里比在主机上慢多少」。
 *
 *   compute  3 亿次 xorshift，只用寄存器：量 CPU 本身（应该和主机一样快）
 *   chase    在 512 MiB 里做 2000 万次互相依赖的随机读：每次都缺 TLB 和缓存，
 *            量的是地址翻译和内存延迟（虚拟机里多一层页表，这里会看出差别）
 *   syscall  100 万次 getppid：进出客户机内核一次的代价。正常不经过 hypervisor；
 *            如果内核每次进出都要调固件（某些 Spectre 缓解），这里会很慢
 *   fault    新映射 256 MiB、每页写一个字节，每页多少纳秒：客户机缺页一次的代价；
 *            refault 是释放后马上再来一遍（这次用到的客户机物理页之前一定被碰过，
 *            hypervisor 那层不会再缺页），两者之差就是 hypervisor 那层补映射的代价
 *   pingpong 两个进程钉在不同的核上，用两根管道来回传一个字节 2 万次：跨核唤醒一次的代价
 *            （发 IPI、对方从 WFI 里醒来），虚拟机里这要经过 hypervisor
 *   cntvct   读 100 万次虚拟计数器（CNTVCT_EL0，取时间都靠它）：正常几纳秒；hypervisor 拦截
 *            这条指令的话要微秒级，而且我们的 VMM 看不到这种陷出
 *   wfe      100 万次 sevl + wfe（自旋锁等待用的指令）：hypervisor 拦截 WFE 的话也会很慢
 *   dc / ic  各 100 万次「dc cvau + dsb」「ic ivau + dsb」「dc civac + dsb」，每次换一条缓存行：
 *            内核改写自己的代码时每一处都要清缓存（打开 static key 用前两条，开机打补丁用
 *            dc civac）。hypervisor 拦截缓存维护指令的话每次要微秒级，开机会因此慢上百毫秒
 *   icpage   像内核那样清一页（4 KiB）的指令缓存：64 条 ic ivau 再一个 dsb，每页多少纳秒
 *   xfault   往 /data/local/tmp 写一个 64 MiB 的文件，按可执行映射、每页读一个字节：第一次
 *            要缺页并且内核要替每页清一遍指令缓存（安卓开机时每一页第一次执行的代码都这样），
 *            xrefault 是马上再映射一遍（这次不用清了），rfault 是只读映射；
 *            xfault - xrefault 就是每页清指令缓存的真实代价
 *   sleep    nanosleep 1 毫秒、100 微秒实际睡多久（微秒）：客户机定时器到点后多久能把睡着的
 *            vCPU 叫醒。主机那边如果按 15.6 毫秒的时钟节拍叫醒，这里会看到十几毫秒
 *   wfewake  两个进程钉在不同的核上，一个用 ldaxr + wfe 等（内核里等锁、等标志都这样），另一个
 *            改那个值：每次多久醒（纳秒）。正常是几百纳秒；hypervisor 把 WFE 当成「睡到下个
 *            中断」的话是毫秒级
 *   mprot    对一页反复 mprotect（只读 / 读写来回切），每次多少纳秒：这页有映射时每次都要刷 TLB
 *            （广播到所有核），没映射时不用刷；两者之差就是一次刷 TLB 的代价。安卓开机时 fork、
 *            mprotect、munmap 都要刷，Windows 上采样看到这些路径占了大量内核时间
 *
 * 不依赖 libc：直接用系统调用，静态链接，几 KB。构建见 build.sh。
 * 输出一行 JSON：{"compute_ms":…,"chase_ns":…,"syscall_ns":…,"fault_ns":…,"refault_ns":…,"pingpong_ns":…,
 *                 "cntvct_ns":…,"wfe_ns":…,"dc_ns":…,"ic_ns":…,"civac_ns":…,"icpage_ns":…,
 *                 "rfault_ns":…,"xfault_ns":…,"xrefault_ns":…,"sleep1ms_us":…,"sleep100us_us":…,
 *                 "wfewake_ns":…,"mprot_ns":…,"mprot_empty_ns":…}
 */
typedef unsigned long u64;
typedef long i64;

static i64 sys6(i64 n, i64 a, i64 b, i64 c, i64 d, i64 e, i64 f) {
    register i64 x8 __asm__("x8") = n;
    register i64 x0 __asm__("x0") = a;
    register i64 x1 __asm__("x1") = b;
    register i64 x2 __asm__("x2") = c;
    register i64 x3 __asm__("x3") = d;
    register i64 x4 __asm__("x4") = e;
    register i64 x5 __asm__("x5") = f;
    __asm__ volatile("svc 0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5) : "memory");
    return x0;
}

enum {
    SYS_unlinkat = 35, SYS_openat = 56, SYS_close = 57, SYS_pipe2 = 59, SYS_nanosleep = 101, SYS_read = 63, SYS_write = 64, SYS_exit = 93, SYS_clock_gettime = 113,
    SYS_sched_setaffinity = 122, SYS_kill = 129, SYS_getppid = 173, SYS_munmap = 215, SYS_clone = 220,
    SYS_mmap = 222,
    SYS_mprotect = 226,
    SYS_wait4 = 260,
};

static void pin(int cpu) {
    u64 mask = 1ul << cpu;
    sys6(SYS_sched_setaffinity, 0, sizeof mask, (i64)&mask, 0, 0, 0);
}

static u64 now_ns(void) {
    i64 ts[2];
    sys6(SYS_clock_gettime, 1 /* CLOCK_MONOTONIC */, (i64)ts, 0, 0, 0, 0);
    return (u64)ts[0] * 1000000000ul + (u64)ts[1];
}

static char out[1024];
static int pos;
static void put(const char *s) { while (*s) out[pos++] = *s++; }
static void put_num(u64 v) {
    char tmp[24];
    int n = 0;
    do { tmp[n++] = (char)('0' + v % 10); v /= 10; } while (v);
    while (n) out[pos++] = tmp[--n];
}

#define FAULT_BYTES (256ul << 20)

static u64 touch_pages(void) {
    char *p = (char *)sys6(SYS_mmap, 0, FAULT_BYTES, 3, 0x22, -1, 0);
    u64 t = now_ns();
    for (u64 off = 0; off < FAULT_BYTES; off += 4096) p[off] = 1;
    u64 ns = (now_ns() - t) / (FAULT_BYTES / 4096);
    sys6(SYS_munmap, (i64)p, FAULT_BYTES, 0, 0, 0, 0);
    return ns;
}

#define EXEC_BYTES (64ul << 20)
static const char exec_path[] = "/data/local/tmp/peregrine-probe-exec";
static u64 sink;

/* 把文件按 prot 映射进来，每页读一个字节，返回每页多少纳秒（映射失败返回 0）。 */
static u64 map_touch(i64 fd, i64 prot) {
    i64 p = sys6(SYS_mmap, 0, EXEC_BYTES, prot, 1 /* SHARED */, fd, 0);
    if (p < 0 && p > -4096) return 0;
    u64 sum = 0;
    u64 t = now_ns();
    for (u64 off = 0; off < EXEC_BYTES; off += 4096) sum += *(volatile char *)(p + off);
    u64 ns = (now_ns() - t) / (EXEC_BYTES / 4096);
    sys6(SYS_munmap, p, EXEC_BYTES, 0, 0, 0, 0);
    sink ^= sum;
    return ns;
}

/* 睡 ns 纳秒 n 次，返回每次实际多少微秒。 */
static u64 sleep_us(u64 ns, unsigned n) {
    i64 ts[2] = {0, (i64)ns};
    u64 t = now_ns();
    for (unsigned i = 0; i < n; i++) sys6(SYS_nanosleep, (i64)ts, 0, 0, 0, 0, 0);
    return (now_ns() - t) / n / 1000;
}

/* wfewake：flag / ack 在两个进程共享的一页里。子进程在 1 号核上用 ldaxr + wfe 等 flag 变成 i，
 * 然后把 ack 写成 i；父进程在 0 号核上写 flag、自旋等 ack。最多 2000 次或 0.3 秒。 */
static u64 wfe_wake_ns(void) {
    unsigned *shared = (unsigned *)sys6(SYS_mmap, 0, 4096, 3, 0x21 /* SHARED|ANON */, -1, 0);
    volatile unsigned *flag = shared, *ack = shared + 16;
    const unsigned stop = 0xffffffffu;
    i64 child = sys6(SYS_clone, 17, 0, 0, 0, 0, 0);
    if (child == 0) {
        pin(1);
        for (unsigned i = 1;; i++) {
            unsigned v;
            for (;;) {
                __asm__ volatile("ldaxr %w0, [%1]" : "=&r"(v) : "r"(flag) : "memory");
                if (v == i || v == stop) break;
                __asm__ volatile("wfe" ::: "memory");
            }
            if (v == stop) sys6(SYS_exit, 0, 0, 0, 0, 0, 0);
            __atomic_store_n(ack, i, __ATOMIC_RELEASE);
        }
    }
    pin(0);
    /* 先来回几次，等子进程搬到 1 号核上。 */
    unsigned i = 1;
    for (; i <= 20; i++) {
        __atomic_store_n(flag, i, __ATOMIC_RELEASE);
        while (__atomic_load_n(ack, __ATOMIC_ACQUIRE) != i) {}
    }
    unsigned first = i;
    u64 t = now_ns();
    for (; i < 2020; i++) {
        __atomic_store_n(flag, i, __ATOMIC_RELEASE);
        while (__atomic_load_n(ack, __ATOMIC_ACQUIRE) != i) {}
        if (now_ns() - t > 300000000ul) { i++; break; }
    }
    u64 ns = (now_ns() - t) / (i - first);
    __atomic_store_n(flag, stop, __ATOMIC_RELEASE);
    if (child > 0) sys6(SYS_wait4, child, 0, 0, 0, 0, 0);
    sys6(SYS_munmap, (i64)shared, 4096, 0, 0, 0, 0);
    return ns;
}

/* 对 p 开始的一页来回切只读 / 读写 n 次，返回每次 mprotect 多少纳秒。 */
static u64 mprotect_ns(char *p, unsigned n) {
    u64 t = now_ns();
    for (unsigned i = 0; i < n; i++) {
        sys6(SYS_mprotect, (i64)p, 4096, 1, 0, 0, 0);
        sys6(SYS_mprotect, (i64)p, 4096, 3, 0, 0, 0);
    }
    return (now_ns() - t) / (2 * n);
}

#define CHASE_BYTES (512ul << 20)
#define CHASE_STEPS 20000000ul

void _start(void) {
    /* compute：与 bench.rs 的 host_cpu_ms 一致。 */
    u64 t0 = now_ns();
    u64 x = 0x9E3779B97F4A7C15ul;
    for (unsigned i = 0; i < 300000000u; i++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        __asm__ volatile("" : "+r"(x));
    }
    u64 compute = now_ns() - t0;

    /* chase：与 bench.rs 的 host_chase_ns 一致。先把每页写一遍，不把缺页算进去。 */
    u64 *buf = (u64 *)sys6(SYS_mmap, 0, CHASE_BYTES, 3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    u64 n = CHASE_BYTES / 8;
    for (u64 i = 0; i < n; i++) buf[i] = i * 0x9E3779B97F4A7C15ul;
    u64 v = 1;
    t0 = now_ns();
    for (u64 i = 0; i < CHASE_STEPS; i++) {
        v ^= buf[v % n];
        v ^= v << 13;
        v ^= v >> 7;
        v ^= v << 17;
    }
    u64 chase = (now_ns() - t0) / CHASE_STEPS;

    u64 fault = touch_pages();
    u64 refault = touch_pages();

    /* syscall */
    t0 = now_ns();
    for (unsigned i = 0; i < 1000000u; i++) sys6(SYS_getppid, 0, 0, 0, 0, 0, 0);
    u64 syscall = (now_ns() - t0) / 1000000u;

    /* cntvct：isb 保证每次都真的去读，不被乱序合并。isb 本身也算在里面（几纳秒）。 */
    u64 tick = 0;
    t0 = now_ns();
    for (unsigned i = 0; i < 1000000u; i++) {
        u64 c;
        __asm__ volatile("isb\n\tmrs %0, cntvct_el0" : "=r"(c));
        tick += c;
    }
    u64 cntvct = (now_ns() - t0) / 1000000u;

    /* wfe：sevl 先置位本核的事件寄存器，wfe 看到它就立刻返回，不会真的睡。 */
    t0 = now_ns();
    for (unsigned i = 0; i < 1000000u; i++) __asm__ volatile("sevl\n\twfe" ::: "memory");
    u64 wfe = (now_ns() - t0) / 1000000u;

    /* dc / ic：在 chase 用过的那块内存里每次换一条 64 字节的缓存行，覆盖 64 MiB。 */
    char *lines = (char *)buf;
    t0 = now_ns();
    for (u64 i = 0; i < 1000000u; i++)
        __asm__ volatile("dc cvau, %0\n\tdsb ish" ::"r"(lines + (i % (1u << 20)) * 64) : "memory");
    u64 dc = (now_ns() - t0) / 1000000u;
    t0 = now_ns();
    for (u64 i = 0; i < 1000000u; i++)
        __asm__ volatile("ic ivau, %0\n\tdsb ish" ::"r"(lines + (i % (1u << 20)) * 64) : "memory");
    u64 ic = (now_ns() - t0) / 1000000u;
    t0 = now_ns();
    for (u64 i = 0; i < 1000000u; i++)
        __asm__ volatile("dc civac, %0\n\tdsb ish" ::"r"(lines + (i % (1u << 20)) * 64) : "memory");
    u64 civac = (now_ns() - t0) / 1000000u;

    /* icpage：和内核的 caches_clean_inval_pou 一样，一页 64 条 ic ivau 之后一个 dsb，共 16384 页。 */
    t0 = now_ns();
    for (u64 pg = 0; pg < 16384u; pg++) {
        char *base = lines + pg * 4096;
        for (u64 l = 0; l < 4096; l += 64) __asm__ volatile("ic ivau, %0" ::"r"(base + l) : "memory");
        __asm__ volatile("dsb ish\n\tisb" ::: "memory");
    }
    u64 icpage = (now_ns() - t0) / 16384u;

    /* xfault：新写的文件页第一次以可执行方式映射时，内核要替它清指令缓存。 */
    u64 rfault = 0, xfault = 0, xrefault = 0;
    i64 fd = sys6(SYS_openat, -100 /* AT_FDCWD */, (i64)exec_path, 2 | 0x40 | 0x200 /* RDWR|CREAT|TRUNC */, 0600, 0, 0);
    if (fd >= 0) {
        u64 done = 0;
        while (done < EXEC_BYTES) {
            i64 n = sys6(SYS_write, fd, (i64)lines + (i64)done, (i64)(EXEC_BYTES - done), 0, 0, 0);
            if (n <= 0) break;
            done += (u64)n;
        }
        if (done == EXEC_BYTES) {
            rfault = map_touch(fd, 1 /* READ */);
            xfault = map_touch(fd, 5 /* READ|EXEC */);
            xrefault = map_touch(fd, 5);
        }
        sys6(SYS_close, fd, 0, 0, 0, 0, 0);
        sys6(SYS_unlinkat, -100, (i64)exec_path, 0, 0, 0, 0);
    }

    /* pingpong：父进程在 0 号核，子进程在 1 号核。 */
    int ab[2], ba[2];
    sys6(SYS_pipe2, (i64)ab, 0, 0, 0, 0, 0);
    sys6(SYS_pipe2, (i64)ba, 0, 0, 0, 0, 0);
    char byte = 0;
    const unsigned rounds = 20000;
    i64 child = sys6(SYS_clone, 17 /* SIGCHLD：就是 fork */, 0, 0, 0, 0, 0);
    if (child == 0) {
        pin(1);
        for (unsigned i = 0; i < rounds; i++) {
            sys6(SYS_read, ab[0], (i64)&byte, 1, 0, 0, 0);
            sys6(SYS_write, ba[1], (i64)&byte, 1, 0, 0, 0);
        }
        sys6(SYS_exit, 0, 0, 0, 0, 0, 0);
    }
    pin(0);
    /* 先来回几次，等子进程搬到 1 号核上。 */
    for (unsigned i = 0; i < 100; i++) {
        sys6(SYS_write, ab[1], (i64)&byte, 1, 0, 0, 0);
        sys6(SYS_read, ba[0], (i64)&byte, 1, 0, 0, 0);
    }
    t0 = now_ns();
    for (unsigned i = 100; i < rounds; i++) {
        sys6(SYS_write, ab[1], (i64)&byte, 1, 0, 0, 0);
        sys6(SYS_read, ba[0], (i64)&byte, 1, 0, 0, 0);
    }
    u64 pingpong = (now_ns() - t0) / (rounds - 100);
    if (child > 0) sys6(SYS_wait4, child, 0, 0, 0, 0, 0);

    u64 wfewake = wfe_wake_ns();

    /* mprot：两页，第一页写过（有映射），第二页从没碰过（没映射）。 */
    char *pages = (char *)sys6(SYS_mmap, 0, 8192, 3, 0x22, -1, 0);
    pages[0] = 1;
    u64 mprot = mprotect_ns(pages, 20000);
    u64 mprot_empty = mprotect_ns(pages + 4096, 20000);
    sys6(SYS_munmap, (i64)pages, 8192, 0, 0, 0, 0);
    u64 sleep1ms = sleep_us(1000000, 20);
    u64 sleep100us = sleep_us(100000, 50);

    put("{\"compute_ms\":");
    put_num(compute / 1000000ul);
    put(",\"chase_ns\":");
    put_num(chase);
    put(",\"syscall_ns\":");
    put_num(syscall);
    put(",\"fault_ns\":");
    put_num(fault);
    put(",\"refault_ns\":");
    put_num(refault);
    put(",\"pingpong_ns\":");
    put_num(pingpong);
    put(",\"cntvct_ns\":");
    put_num(cntvct);
    put(",\"wfe_ns\":");
    put_num(wfe);
    put(",\"dc_ns\":");
    put_num(dc);
    put(",\"ic_ns\":");
    put_num(ic);
    put(",\"civac_ns\":");
    put_num(civac);
    put(",\"icpage_ns\":");
    put_num(icpage);
    put(",\"rfault_ns\":");
    put_num(rfault);
    put(",\"xfault_ns\":");
    put_num(xfault);
    put(",\"xrefault_ns\":");
    put_num(xrefault);
    put(",\"sleep1ms_us\":");
    put_num(sleep1ms);
    put(",\"sleep100us_us\":");
    put_num(sleep100us);
    put(",\"wfewake_ns\":");
    put_num(wfewake);
    put(",\"mprot_ns\":");
    put_num(mprot);
    put(",\"mprot_empty_ns\":");
    put_num(mprot_empty);
    put(",\"check\":");
    put_num((x ^ v ^ tick ^ sink) & 0xffff);
    put("}\n");
    sys6(SYS_write, 1, (i64)out, pos, 0, 0, 0);
    sys6(SYS_exit, 0, 0, 0, 0, 0, 0);
    for (;;) {}
}
