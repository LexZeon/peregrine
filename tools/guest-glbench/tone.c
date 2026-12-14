// tone：在安卓里用 AAudio 放一段 1 kHz 正弦波，测声音从应用到主机的整条路（音量、MMAP）。
//
// 用法：tone [shared|mmap] [秒数] [振幅 0..1]
//   shared：普通的共享流，经过 AudioFlinger 的混音线程（大多数应用走这条）；
//   mmap：低延迟 + 独占，能用 MMAP 就走 MMAP（游戏的声音引擎常走这条，绝区零就是）。
// 用途「媒体」，所以受安卓的媒体音量控制。配合 `--audio wav:<文件>` 在主机上量电平：振幅 0.5 是 -6 dBFS，
// 媒体音量开到最大时录到的也该是 -6 dBFS 左右。
//
// 和 glbench 一样不依赖 NDK：函数自己声明，链接时用从安卓里拉出来的 libaaudio.so、libc.so（见 build.sh）。

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

int printf(const char *, ...);
int strcmp(const char *, const char *);
double atof(const char *);
double sin(double);
int fflush(void *);

typedef struct AAudioStreamBuilderStruct AAudioStreamBuilder;
typedef struct AAudioStreamStruct AAudioStream;
int32_t AAudio_createStreamBuilder(AAudioStreamBuilder **builder);
void AAudioStreamBuilder_setDirection(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setSampleRate(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setChannelCount(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setFormat(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setSharingMode(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setPerformanceMode(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setUsage(AAudioStreamBuilder *, int32_t);
void AAudioStreamBuilder_setContentType(AAudioStreamBuilder *, int32_t);
int32_t AAudioStreamBuilder_openStream(AAudioStreamBuilder *, AAudioStream **);
int32_t AAudioStreamBuilder_delete(AAudioStreamBuilder *);
int32_t AAudioStream_requestStart(AAudioStream *);
int32_t AAudioStream_requestStop(AAudioStream *);
int32_t AAudioStream_close(AAudioStream *);
int32_t AAudioStream_write(AAudioStream *, const void *, int32_t frames, int64_t timeout_ns);
int32_t AAudioStream_getSampleRate(AAudioStream *);
int32_t AAudioStream_getSharingMode(AAudioStream *);
int32_t AAudioStream_getPerformanceMode(AAudioStream *);
bool AAudioStream_isMMapUsed(AAudioStream *);
const char *AAudio_convertResultToText(int32_t);

enum {
    DIRECTION_OUTPUT = 0,
    FORMAT_PCM_FLOAT = 2,
    SHARING_EXCLUSIVE = 0,
    SHARING_SHARED = 1,
    PERFORMANCE_NONE = 10,
    PERFORMANCE_LOW_LATENCY = 12,
    USAGE_MEDIA = 1,
    CONTENT_MUSIC = 2,
};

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

int main(int argc, char **argv) {
    bool mmap = argc > 1 && strcmp(argv[1], "mmap") == 0;
    double seconds = argc > 2 ? atof(argv[2]) : 3.0;
    double amplitude = argc > 3 ? atof(argv[3]) : 0.5;

    AAudioStreamBuilder *builder;
    int32_t r = AAudio_createStreamBuilder(&builder);
    if (r != 0) {
        printf("AAudio_createStreamBuilder 失败：%s\n", AAudio_convertResultToText(r));
        return 1;
    }
    AAudioStreamBuilder_setDirection(builder, DIRECTION_OUTPUT);
    AAudioStreamBuilder_setSampleRate(builder, 48000);
    AAudioStreamBuilder_setChannelCount(builder, 2);
    AAudioStreamBuilder_setFormat(builder, FORMAT_PCM_FLOAT);
    AAudioStreamBuilder_setSharingMode(builder, mmap ? SHARING_EXCLUSIVE : SHARING_SHARED);
    AAudioStreamBuilder_setPerformanceMode(builder, mmap ? PERFORMANCE_LOW_LATENCY : PERFORMANCE_NONE);
    AAudioStreamBuilder_setUsage(builder, USAGE_MEDIA);
    AAudioStreamBuilder_setContentType(builder, CONTENT_MUSIC);
    AAudioStream *stream;
    r = AAudioStreamBuilder_openStream(builder, &stream);
    AAudioStreamBuilder_delete(builder);
    if (r != 0) {
        printf("打开输出流失败：%s\n", AAudio_convertResultToText(r));
        return 1;
    }
    int32_t rate = AAudioStream_getSampleRate(stream);
    printf("流：%d Hz，共享方式 %d，性能模式 %d，MMAP %s\n", rate, AAudioStream_getSharingMode(stream),
           AAudioStream_getPerformanceMode(stream), AAudioStream_isMMapUsed(stream) ? "是" : "否");
    fflush(0);

    r = AAudioStream_requestStart(stream);
    if (r != 0) {
        printf("开始放音失败：%s\n", AAudio_convertResultToText(r));
        return 1;
    }
    static float buffer[480 * 2];
    long total = (long)(seconds * rate), done = 0;
    double phase = 0, step = 2 * 3.14159265358979 * 1000 / rate;
    while (done < total) {
        for (int i = 0; i < 480; i++) {
            float v = (float)(amplitude * sin(phase));
            buffer[2 * i] = buffer[2 * i + 1] = v;
            phase += step;
        }
        r = AAudioStream_write(stream, buffer, 480, 1000000000LL);
        if (r < 0) {
            printf("写入失败：%s\n", AAudio_convertResultToText(r));
            break;
        }
        done += r;
    }
    AAudioStream_requestStop(stream);
    AAudioStream_close(stream);
    printf("放完 %.1f 秒\n", (double)done / rate);
    return 0;
}
