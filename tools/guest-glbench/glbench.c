// guest-glbench：在安卓里量 GLES 的吞吐（离屏 pbuffer，不经过 SurfaceFlinger）。
//
// 不依赖 NDK：EGL / GLES / libc 的函数和常量都在这里自己声明，链接时用从镜像里拉出来的
// libEGL.so、libGLESv2.so、libc.so（见 build.sh）。程序入口也是自己写的，交给 bionic 的
// __libc_init。
//
// 用法：glbench [宽 高 秒数]，默认 1920 1080 3。输出每项的帧率，以及 GL_RENDERER。
//
//       glbench astc <目录> [秒数]：ASTC 压缩纹理。目录里放 astcenc 编码的 .astc 文件（见 make-astc.sh）：
//       逐张 1:1 画出来、读回像素写成 <名字>.out（主机对照 astcenc 自己解出来的结果，见 check-astc.py），
//       再量上传和采样的速度，最后建 64 张 2048×2048 的 8×8 纹理停 10 秒，留给主机量显存占用。
//
//       glbench gles3：建 GLES 3 上下文，逐项检查 3.0 / 3.1 的功能（flat 着色取哪个顶点、实例化、
//       变换反馈、计算着色器），每项打印结果，最后一行 RESULT 汇总。

#include <stddef.h>
#include <stdint.h>

int printf(const char *, ...);
int atoi(const char *);
int strcmp(const char *, const char *);
char *strstr(const char *, const char *);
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
#define CLOCK_MONOTONIC 1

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

// ---- EGL ----
typedef void *EGLDisplay, *EGLConfig, *EGLSurface, *EGLContext;
typedef int32_t EGLint;
typedef unsigned int EGLBoolean, EGLenum;
#define EGL_DEFAULT_DISPLAY ((void *)0)
#define EGL_NONE 0x3038
#define EGL_RED_SIZE 0x3024
#define EGL_GREEN_SIZE 0x3023
#define EGL_BLUE_SIZE 0x3022
#define EGL_ALPHA_SIZE 0x3021
#define EGL_SURFACE_TYPE 0x3033
#define EGL_PBUFFER_BIT 0x0001
#define EGL_RENDERABLE_TYPE 0x3040
#define EGL_OPENGL_ES2_BIT 0x0004
#define EGL_OPENGL_ES3_BIT 0x0040
#define EGL_WIDTH 0x3057
#define EGL_HEIGHT 0x3056
#define EGL_CONTEXT_CLIENT_VERSION 0x3098
#define EGL_OPENGL_ES_API 0x30A0
EGLDisplay eglGetDisplay(void *);
EGLBoolean eglInitialize(EGLDisplay, EGLint *, EGLint *);
EGLBoolean eglChooseConfig(EGLDisplay, const EGLint *, EGLConfig *, EGLint, EGLint *);
EGLSurface eglCreatePbufferSurface(EGLDisplay, EGLConfig, const EGLint *);
EGLBoolean eglBindAPI(EGLenum);
EGLContext eglCreateContext(EGLDisplay, EGLConfig, EGLContext, const EGLint *);
EGLBoolean eglMakeCurrent(EGLDisplay, EGLSurface, EGLSurface, EGLContext);
EGLint eglGetError(void);

// ---- GLES 2 ----
typedef unsigned int GLenum, GLuint;
typedef int GLint, GLsizei;
typedef float GLfloat;
typedef unsigned char GLubyte;
typedef char GLchar;
#define GL_RENDERER 0x1F01
#define GL_VERSION 0x1F02
#define GL_COLOR_BUFFER_BIT 0x4000
#define GL_TRIANGLES 0x0004
#define GL_TRIANGLE_STRIP 0x0005
#define GL_FLOAT 0x1406
#define GL_ARRAY_BUFFER 0x8892
#define GL_STATIC_DRAW 0x88E4
#define GL_FRAGMENT_SHADER 0x8B30
#define GL_VERTEX_SHADER 0x8B31
#define GL_COMPILE_STATUS 0x8B81
#define GL_LINK_STATUS 0x8B82
#define GL_BLEND 0x0BE2
#define GL_ONE 1
#define GL_RGBA 0x1908
#define GL_UNSIGNED_BYTE 0x1401
#define GL_EXTENSIONS 0x1F03
#define GL_TEXTURE_2D 0x0DE1
#define GL_TEXTURE_MIN_FILTER 0x2801
#define GL_TEXTURE_MAG_FILTER 0x2800
#define GL_NEAREST 0x2600
#define GL_LINEAR 0x2601
#define GL_NEAREST_MIPMAP_NEAREST 0x2700
#define GL_PACK_ALIGNMENT 0x0D05
#define GL_COMPRESSED_RGBA_ASTC_4x4 0x93B0
#define GL_COMPRESSED_SRGB8_ALPHA8_ASTC_4x4 0x93D0
const GLubyte *glGetString(GLenum);
GLuint glCreateShader(GLenum);
void glShaderSource(GLuint, GLsizei, const GLchar *const *, const GLint *);
void glCompileShader(GLuint);
void glGetShaderiv(GLuint, GLenum, GLint *);
void glGetShaderInfoLog(GLuint, GLsizei, GLsizei *, GLchar *);
GLuint glCreateProgram(void);
void glAttachShader(GLuint, GLuint);
void glBindAttribLocation(GLuint, GLuint, const GLchar *);
void glLinkProgram(GLuint);
void glGetProgramiv(GLuint, GLenum, GLint *);
void glUseProgram(GLuint);
GLint glGetUniformLocation(GLuint, const GLchar *);
void glUniform1f(GLint, GLfloat);
void glViewport(GLint, GLint, GLsizei, GLsizei);
void glClearColor(GLfloat, GLfloat, GLfloat, GLfloat);
void glClear(GLenum);
void glGenBuffers(GLsizei, GLuint *);
void glBindBuffer(GLenum, GLuint);
void glBufferData(GLenum, ptrdiff_t, const void *, GLenum);
void glVertexAttribPointer(GLuint, GLint, GLenum, unsigned char, GLsizei, const void *);
void glEnableVertexAttribArray(GLuint);
void glDrawArrays(GLenum, GLint, GLsizei);
void glEnable(GLenum);
void glDisable(GLenum);
void glBlendFunc(GLenum, GLenum);
void glReadPixels(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void *);
void glFinish(void);
GLenum glGetError(void);
void glUniform1i(GLint, GLint);
void glGenTextures(GLsizei, GLuint *);
void glDeleteTextures(GLsizei, const GLuint *);
void glBindTexture(GLenum, GLuint);
void glTexParameteri(GLenum, GLenum, GLint);
void glPixelStorei(GLenum, GLint);
void glCompressedTexImage2D(GLenum, GLint, GLenum, GLsizei, GLsizei, GLint, GLsizei, const void *);
void glCompressedTexSubImage2D(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLsizei, const void *);

// ---- GLES 3.0 / 3.1（glbench gles3 用）----
#define GL_SHADING_LANGUAGE_VERSION 0x8B8C
#define GL_MAJOR_VERSION 0x821B
#define GL_MINOR_VERSION 0x821C
#define GL_POINTS 0x0000
#define GL_INTERLEAVED_ATTRIBS 0x8C8C
#define GL_RASTERIZER_DISCARD 0x8C89
#define GL_TRANSFORM_FEEDBACK_BUFFER 0x8C8E
#define GL_SHADER_STORAGE_BUFFER 0x90D2
#define GL_COMPUTE_SHADER 0x91B9
#define GL_DYNAMIC_READ 0x88E9
#define GL_MAP_READ_BIT 0x0001
#define GL_ALL_BARRIER_BITS 0xFFFFFFFFu
void glGetIntegerv(GLenum, GLint *);
void glDisableVertexAttribArray(GLuint);
void glDrawArraysInstanced(GLenum, GLint, GLsizei, GLsizei);
void glTransformFeedbackVaryings(GLuint, GLsizei, const GLchar *const *, GLenum);
void glBeginTransformFeedback(GLenum);
void glEndTransformFeedback(void);
void glBindBufferBase(GLenum, GLuint, GLuint);
void *glMapBufferRange(GLenum, ptrdiff_t, ptrdiff_t, unsigned int);
unsigned char glUnmapBuffer(GLenum);
void glDispatchCompute(GLuint, GLuint, GLuint);
void glMemoryBarrier(unsigned int);

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

static GLuint compile(GLenum kind, const char *src) {
    GLuint s = glCreateShader(kind);
    glShaderSource(s, 1, &src, 0);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[1024];
        glGetShaderInfoLog(s, sizeof log, 0, log);
        printf("着色器编译失败：%s\n", log);
    }
    return s;
}

static GLuint program(const char *vs, const char *fs) {
    GLuint p = glCreateProgram();
    glAttachShader(p, compile(GL_VERTEX_SHADER, vs));
    glAttachShader(p, compile(GL_FRAGMENT_SHADER, fs));
    glBindAttribLocation(p, 0, "pos");
    glLinkProgram(p);
    GLint ok = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &ok);
    if (!ok) printf("程序链接失败\n");
    return p;
}

static const char *VS =
    "attribute vec2 pos; varying vec2 uv;\n"
    "void main() { uv = pos * 0.5 + 0.5; gl_Position = vec4(pos, 0.0, 1.0); }\n";

// 填充率：每像素几乎不算东西，一帧叠画 8 层（开混合），量的是像素吞吐。
static const char *FS_FILL =
    "precision mediump float; varying vec2 uv; uniform float t;\n"
    "void main() { gl_FragColor = vec4(uv, fract(t), 0.125); }\n";

// 计算：每像素迭代 64 次曼德博集合，量的是着色器算力。
static const char *FS_ALU =
    "precision highp float; varying vec2 uv; uniform float t;\n"
    "void main() {\n"
    "  vec2 c = (uv - vec2(0.7, 0.5)) * vec2(3.0, 2.0) * (1.0 + 0.1 * sin(t));\n"
    "  vec2 z = vec2(0.0); float n = 0.0;\n"
    "  for (int i = 0; i < 64; i++) {\n"
    "    z = vec2(z.x * z.x - z.y * z.y, 2.0 * z.x * z.y) + c;\n"
    "    if (dot(z, z) > 4.0) break;\n"
    "    n += 1.0;\n"
    "  }\n"
    "  gl_FragColor = vec4(n / 64.0, sqrt(n / 64.0), 0.5, 1.0);\n"
    "}\n";

// 跑 `seconds` 秒，返回帧率。每帧 `layers` 个全屏四边形；每 4 帧 glFinish 一次，
// 不让命令无限排队（量的是真正做完的帧）。
static double run(GLuint prog, int layers, double seconds) {
    glUseProgram(prog);
    GLint t = glGetUniformLocation(prog, "t");
    // 先热身：着色器第一次用时才真正编译。
    glUniform1f(t, 0.0f);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glFinish();
    int frames = 0;
    double start = now(), end = start + seconds;
    for (;;) {
        glClear(GL_COLOR_BUFFER_BIT);
        for (int l = 0; l < layers; l++) {
            glUniform1f(t, frames * 0.01f + l * 0.001f);
            glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
        }
        frames++;
        if (frames % 4 == 0) {
            glFinish();
            if (now() >= end) break;
        }
    }
    return frames / (now() - start);
}

// ---- ASTC ----

typedef struct {
    int bx, by, w, h;  // 块的宽高、图的宽高（像素）
    GLenum format;
    unsigned char *blocks;
    int size;  // 压缩数据的字节数
} Astc;

// 读 astcenc 的 .astc 文件：16 字节文件头（魔数、块尺寸、图尺寸）后面紧跟各个 16 字节的块。
static int load_astc(const char *dir, const char *name, int srgb, Astc *a) {
    char path[512];
    snprintf(path, sizeof path, "%s/%s.astc", dir, name);
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        printf("打不开 %s\n", path);
        return 0;
    }
    unsigned char h[16];
    if (read(fd, h, 16) != 16 || h[0] != 0x13 || h[1] != 0xAB || h[2] != 0xA1 || h[3] != 0x5C) {
        printf("%s 不是 .astc 文件\n", path);
        close(fd);
        return 0;
    }
    static const unsigned char dims[][2] = {{4, 4}, {5, 4}, {5, 5}, {6, 5}, {6, 6}, {8, 5}, {8, 6},
                                            {8, 8}, {10, 5}, {10, 6}, {10, 8}, {10, 10}, {12, 10}, {12, 12}};
    a->bx = h[4];
    a->by = h[5];
    a->w = h[7] | h[8] << 8 | h[9] << 16;
    a->h = h[10] | h[11] << 8 | h[12] << 16;
    a->format = 0;
    for (int i = 0; i < 14; i++)
        if (dims[i][0] == a->bx && dims[i][1] == a->by)
            a->format = (srgb ? GL_COMPRESSED_SRGB8_ALPHA8_ASTC_4x4 : GL_COMPRESSED_RGBA_ASTC_4x4) + i;
    a->size = ((a->w + a->bx - 1) / a->bx) * ((a->h + a->by - 1) / a->by) * 16;
    a->blocks = malloc(a->size);
    long got = 0, r;
    while (got < a->size && (r = read(fd, a->blocks + got, a->size - got)) > 0) got += r;
    close(fd);
    if (!a->format || got != a->size) {
        printf("%s 读不全或块尺寸 %dx%d 不认识\n", path, a->bx, a->by);
        return 0;
    }
    return 1;
}

static GLuint new_texture(GLenum min_filter) {
    GLuint t;
    glGenTextures(1, &t);
    glBindTexture(GL_TEXTURE_2D, t);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, min_filter);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, min_filter == GL_LINEAR ? GL_LINEAR : GL_NEAREST);
    return t;
}

// 把纹理铺满 w×h 画出来，读回像素写到 <目录>/<名字>.out。
static int draw_and_save(int w, int h, const char *dir, const char *name) {
    glViewport(0, 0, w, h);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    unsigned char *px = malloc((size_t)w * h * 4);
    glReadPixels(0, 0, w, h, GL_RGBA, GL_UNSIGNED_BYTE, px);
    GLenum err = glGetError();
    char path[512];
    snprintf(path, sizeof path, "%s/%s.out", dir, name);
    int fd = open(path, O_WRONLY_CREAT_TRUNC, 0644);
    long left = (long)w * h * 4, off = 0, r;
    while (left > 0 && (r = write(fd, px + off, left)) > 0) off += r, left -= r;
    close(fd);
    free(px);
    printf("  %s：%dx%d 已读回%s\n", name, w, h, err ? "（有 GL 错误）" : "");
    return err == 0;
}

// 一直传新纹理（每张都画一下，逼驱动真的传完），量每秒能传多少。
static void upload_bench(const Astc *a, const char *name, double seconds) {
    glViewport(0, 0, 64, 64);
    GLuint tex[8];
    int n = 0;
    double start = now();
    while (now() - start < seconds) {
        for (int i = 0; i < 8; i++) {
            tex[i] = new_texture(GL_NEAREST);
            glCompressedTexImage2D(GL_TEXTURE_2D, 0, a->format, a->w, a->h, 0, a->size, a->blocks);
            glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
        }
        glFinish();
        glDeleteTextures(8, tex);
        n += 8;
    }
    double t = now() - start;
    printf("上传 %s（%dx%d）：%.0f 张/秒，%.0f MB/秒（压缩数据），每张 %.2f 毫秒\n", name, a->w, a->h, n / t,
           n * (double)a->size / t / 1e6, t / n * 1e3);
    printf("RESULT upload_%s_per_s=%.1f\n", name, n / t);
}

static const char *FS_TEX =
    "precision highp float; varying vec2 uv; uniform sampler2D tex;\n"
    "void main() { gl_FragColor = texture2D(tex, uv); }\n";

// 采样：每像素从纹理里取 4 个错开的点再平均，量的是纹理带宽。
static const char *FS_SAMPLE =
    "precision highp float; varying vec2 uv; uniform sampler2D tex; uniform float t;\n"
    "void main() {\n"
    "  vec2 p = uv * 1.7 + vec2(t, t * 0.3);\n"
    "  gl_FragColor = (texture2D(tex, p) + texture2D(tex, p + 0.31) + texture2D(tex, p * 1.13)\n"
    "                  + texture2D(tex, p.yx)) * 0.03;\n"
    "}\n";

static int astc_main(const char *dir, double seconds) {
    const char *ext = (const char *)glGetString(GL_EXTENSIONS);
    if (!ext || !strstr(ext, "GL_KHR_texture_compression_astc_ldr")) {
        printf("GL 不支持 ASTC（没有 GL_KHR_texture_compression_astc_ldr）\n");
        return 1;
    }
    static const float quad[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    GLuint vbo;
    glGenBuffers(1, &vbo);
    glBindBuffer(GL_ARRAY_BUFFER, vbo);
    glBufferData(GL_ARRAY_BUFFER, sizeof quad, quad, GL_STATIC_DRAW);
    glVertexAttribPointer(0, 2, GL_FLOAT, 0, 0, 0);
    glEnableVertexAttribArray(0);
    glPixelStorei(GL_PACK_ALIGNMENT, 1);
    glClearColor(0, 0, 0, 0);

    GLuint tex_prog = program(VS, FS_TEX);
    glUseProgram(tex_prog);
    glUniform1i(glGetUniformLocation(tex_prog, "tex"), 0);
    int ok = 1;

    printf("画面对照（读回的像素写到 %s/*.out）：\n", dir);
    static const char *names[] = {"t4x4", "t6x6", "t8x8", "t12x12"};
    Astc a[4], s4, u8, m8;
    for (int i = 0; i < 4; i++) {
        if (!load_astc(dir, names[i], 0, &a[i])) return 1;
        GLuint t = new_texture(GL_NEAREST);
        glCompressedTexImage2D(GL_TEXTURE_2D, 0, a[i].format, a[i].w, a[i].h, 0, a[i].size, a[i].blocks);
        ok &= draw_and_save(a[i].w, a[i].h, dir, names[i]);
        glDeleteTextures(1, &t);
    }
    // sRGB：采样时转成线性值。
    if (!load_astc(dir, "s4x4", 1, &s4)) return 1;
    GLuint t = new_texture(GL_NEAREST);
    glCompressedTexImage2D(GL_TEXTURE_2D, 0, s4.format, s4.w, s4.h, 0, s4.size, s4.blocks);
    ok &= draw_and_save(s4.w, s4.h, dir, "s4x4");
    glDeleteTextures(1, &t);

    // 局部更新：先画过一次（纹理已经在用），再把中间 512×512 换成另一张图的同一块。游戏边玩边换纹理就是这样。
    if (!load_astc(dir, "u8x8", 0, &u8)) return 1;
    const Astc *t8 = &a[2];
    t = new_texture(GL_NEAREST);
    glCompressedTexImage2D(GL_TEXTURE_2D, 0, t8->format, t8->w, t8->h, 0, t8->size, t8->blocks);
    glViewport(0, 0, 64, 64);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glFinish();
    {
        const int x0 = 512, y0 = 512, w = 512, h = 512, row = u8.w / 8;
        unsigned char *sub = malloc(w / 8 * h / 8 * 16);
        for (int r = 0; r < h / 8; r++)
            memcpy(sub + r * (w / 8) * 16, u8.blocks + ((y0 / 8 + r) * row + x0 / 8) * 16, w / 8 * 16);
        glCompressedTexSubImage2D(GL_TEXTURE_2D, 0, x0, y0, w, h, t8->format, w / 8 * h / 8 * 16, sub);
        free(sub);
    }
    ok &= draw_and_save(t8->w, t8->h, dir, "sub8x8");
    glDeleteTextures(1, &t);

    // mip：0 级是 t8x8，1 级是另一张 1024×1024 的图，再往下各级是纯色（「空范围」块）。
    // 缩到 1024×1024 画，正好取 1 级。
    if (!load_astc(dir, "m8x8", 0, &m8)) return 1;
    t = new_texture(GL_NEAREST_MIPMAP_NEAREST);
    glCompressedTexImage2D(GL_TEXTURE_2D, 0, t8->format, t8->w, t8->h, 0, t8->size, t8->blocks);
    glCompressedTexImage2D(GL_TEXTURE_2D, 1, m8.format, m8.w, m8.h, 0, m8.size, m8.blocks);
    {
        // 空范围块：低 64 位是固定的标记，高 64 位是 RGBA 各 16 位。
        // 2 级是 512×512，最多 64×64 个块。
        unsigned char *solid = malloc(64 * 64 * 16);
        for (int i = 0; i < 64 * 64; i++) {
            static const unsigned char block[16] = {0xFC, 0xFD, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                                                    0x00, 0x80, 0x00, 0x40, 0x00, 0xC0, 0xFF, 0xFF};
            memcpy(solid + i * 16, block, 16);
        }
        for (int level = 2, size = 512; size >= 1; level++, size /= 2) {
            int blocks = (size + 7) / 8;
            glCompressedTexImage2D(GL_TEXTURE_2D, level, t8->format, size, size, 0, blocks * blocks * 16, solid);
        }
        free(solid);
    }
    ok &= draw_and_save(m8.w, m8.h, dir, "mip8x8");
    glDeleteTextures(1, &t);

    upload_bench(&a[0], "4x4", seconds);
    upload_bench(&a[2], "8x8", seconds);
    upload_bench(&a[3], "12x12", seconds);

    // 采样：1920×1080，每帧画 16 层、每层换一张纹理（每像素 4 次线性采样）。
    // 16 张 2048×2048 的 8×8 纹理原样是 16 MiB；要是被解压成 RGBA8 就是 256 MiB，放不进显卡的缓存。
    GLuint sample = program(VS, FS_SAMPLE);
    glUseProgram(sample);
    glUniform1i(glGetUniformLocation(sample, "tex"), 0);
    GLint tu = glGetUniformLocation(sample, "t");
    GLuint many[16];
    for (int i = 0; i < 16; i++) {
        many[i] = new_texture(GL_LINEAR);
        glCompressedTexImage2D(GL_TEXTURE_2D, 0, t8->format, t8->w, t8->h, 0, t8->size, t8->blocks);
    }
    glViewport(0, 0, 1920, 1080);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glFinish();
    int frames = 0;
    double start = now();
    while (now() - start < seconds) {
        glClear(GL_COLOR_BUFFER_BIT);
        for (int l = 0; l < 16; l++) {
            glBindTexture(GL_TEXTURE_2D, many[l]);
            glUniform1f(tu, frames * 0.01f + l * 0.07f);
            glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
        }
        if (++frames % 4 == 0) glFinish();
    }
    glFinish();
    double fps = frames / (now() - start);
    glDisable(GL_BLEND);
    glDeleteTextures(16, many);
    printf("采样 8x8（1920x1080，每帧 16 层、每层一张纹理、每像素 4 次）：%.1f 帧/秒\n", fps);
    printf("RESULT sample_8x8_fps=%.1f\n", fps);

    // 占用：建 64 张 2048×2048 的 8×8 纹理（压缩数据共 64 MiB），停 10 秒让主机量。
    glUseProgram(tex_prog);
    glViewport(0, 0, 64, 64);
    GLuint keep[64];
    for (int i = 0; i < 64; i++) {
        keep[i] = new_texture(GL_NEAREST);
        glCompressedTexImage2D(GL_TEXTURE_2D, 0, t8->format, t8->w, t8->h, 0, t8->size, t8->blocks);
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }
    glFinish();
    printf("HOLD 64 张 8x8 纹理已建好，停 10 秒\n");
    fflush(0);
    sleep(10);
    glDeleteTextures(64, keep);
    glFinish();
    printf("RESULT astc_draw_ok=%d\n", ok);
    return ok ? 0 : 1;
}

// ---- glbench gles3 ----
// 64×64 的 pbuffer。每项不过就打印原因，返回 0 / 1。

static GLuint link_checked(GLuint p, const char *what) {
    glLinkProgram(p);
    GLint ok = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &ok);
    if (!ok) printf("%s：程序链接失败\n", what);
    return ok ? p : 0;
}

static GLuint program3(const char *vs, const char *fs, const char *what) {
    GLuint p = glCreateProgram();
    glAttachShader(p, compile(GL_VERTEX_SHADER, vs));
    glAttachShader(p, compile(GL_FRAGMENT_SHADER, fs));
    glBindAttribLocation(p, 0, "pos");
    glBindAttribLocation(p, 1, "color");
    return link_checked(p, what);
}

static void pixel(int x, int y, GLubyte out[4]) {
    glReadPixels(x, y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, out);
}

// flat 变量取哪个顶点的值。GLES 规定取图元的最后一个顶点（provoking vertex），Vulkan 默认取第一个，
// 要 VK_EXT_provoking_vertex 才能改。三个顶点分别是红、绿、蓝，盖满画面，看中间是什么颜色。
// 返回取的是第几个顶点（1..3），看不出来返回 0。
static int check_flat(void) {
    static const char *vs = "#version 300 es\n"
        "in vec2 pos; in vec4 color; flat out vec4 c;\n"
        "void main() { c = color; gl_Position = vec4(pos, 0.0, 1.0); }\n";
    static const char *fs = "#version 300 es\n"
        "precision mediump float; flat in vec4 c; out vec4 o;\n"
        "void main() { o = c; }\n";
    static const float v[] = {-1, -1, 1, 0, 0, 1,   3, -1, 0, 1, 0, 1,   -1, 3, 0, 0, 1, 1};
    GLuint p = program3(vs, fs, "flat");
    if (!p) return 0;
    GLuint vbo;
    glGenBuffers(1, &vbo);
    glBindBuffer(GL_ARRAY_BUFFER, vbo);
    glBufferData(GL_ARRAY_BUFFER, sizeof v, v, GL_STATIC_DRAW);
    glVertexAttribPointer(0, 2, GL_FLOAT, 0, 24, 0);
    glVertexAttribPointer(1, 4, GL_FLOAT, 0, 24, (void *)8);
    glEnableVertexAttribArray(0);
    glEnableVertexAttribArray(1);
    glUseProgram(p);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    GLubyte c[4];
    pixel(32, 32, c);
    glDisableVertexAttribArray(1);
    printf("flat 着色：画面中间是 (%d,%d,%d)，", c[0], c[1], c[2]);
    int which = c[0] > 200 && c[1] < 50 && c[2] < 50 ? 1 : c[1] > 200 && c[0] < 50 && c[2] < 50 ? 2
              : c[2] > 200 && c[0] < 50 && c[1] < 50 ? 3 : 0;
    if (which) printf("取的是第 %d 个顶点（GLES 规定第 3 个）\n", which);
    else printf("看不出取的是哪个顶点\n");
    return which;
}

// 实例化：画 4 个实例，每个占一个象限，颜色由 flat 的 gl_InstanceID 决定（一个图元里各顶点相同，
// 是 flat 最常见的用法，和取哪个顶点无关）。
static int check_instanced(void) {
    static const char *vs = "#version 300 es\n"
        "in vec2 pos; flat out int inst;\n"
        "void main() {\n"
        "  inst = gl_InstanceID;\n"
        "  vec2 o = vec2(float(gl_InstanceID % 2), float(gl_InstanceID / 2)) - 0.5;\n"
        "  gl_Position = vec4(pos * 0.5 + o, 0.0, 1.0);\n"
        "}\n";
    static const char *fs = "#version 300 es\n"
        "precision mediump float; flat in int inst; out vec4 o;\n"
        "void main() { o = vec4(float(inst) * 0.25, 1.0 - float(inst) * 0.25, 0.5, 1.0); }\n";
    static const float quad[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    GLuint p = program3(vs, fs, "实例化");
    if (!p) return 0;
    GLuint vbo;
    glGenBuffers(1, &vbo);
    glBindBuffer(GL_ARRAY_BUFFER, vbo);
    glBufferData(GL_ARRAY_BUFFER, sizeof quad, quad, GL_STATIC_DRAW);
    glVertexAttribPointer(0, 2, GL_FLOAT, 0, 0, 0);
    glUseProgram(p);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArraysInstanced(GL_TRIANGLE_STRIP, 0, 4, 4);
    int ok = 1;
    for (int i = 0; i < 4; i++) {
        GLubyte c[4];
        pixel(16 + 32 * (i % 2), 16 + 32 * (i / 2), c);
        int r = (int)(i * 0.25f * 255 + 0.5f), g = 255 - r;
        if (c[0] < r - 2 || c[0] > r + 2 || c[1] < g - 2 || c[1] > g + 2) {
            printf("实例化：第 %d 个实例颜色是 (%d,%d,%d)，应该是 (%d,%d,128)\n", i, c[0], c[1], c[2], r, g);
            ok = 0;
        }
    }
    if (ok) printf("实例化：4 个实例的位置和颜色都对\n");
    return ok;
}

// 变换反馈：顶点着色器写 gl_VertexID * 2 + 1，抓进缓冲读回来。MoltenVK 上 ANGLE 用顶点阶段写存储缓冲来模拟。
static int check_xfb(void) {
    static const char *vs = "#version 300 es\n"
        "out float v;\n"
        "void main() { v = float(gl_VertexID) * 2.0 + 1.0; gl_Position = vec4(0.0); gl_PointSize = 1.0; }\n";
    static const char *fs = "#version 300 es\n"
        "precision mediump float; out vec4 o; void main() { o = vec4(1.0); }\n";
    GLuint p = glCreateProgram();
    glAttachShader(p, compile(GL_VERTEX_SHADER, vs));
    glAttachShader(p, compile(GL_FRAGMENT_SHADER, fs));
    const char *names[] = {"v"};
    glTransformFeedbackVaryings(p, 1, names, GL_INTERLEAVED_ATTRIBS);
    if (!link_checked(p, "变换反馈")) return 0;
    GLuint buf;
    glGenBuffers(1, &buf);
    glBindBuffer(GL_TRANSFORM_FEEDBACK_BUFFER, buf);
    glBufferData(GL_TRANSFORM_FEEDBACK_BUFFER, 8 * sizeof(float), 0, GL_DYNAMIC_READ);
    glBindBufferBase(GL_TRANSFORM_FEEDBACK_BUFFER, 0, buf);
    glDisableVertexAttribArray(0);
    glUseProgram(p);
    glEnable(GL_RASTERIZER_DISCARD);
    glBeginTransformFeedback(GL_POINTS);
    glDrawArrays(GL_POINTS, 0, 8);
    glEndTransformFeedback();
    glDisable(GL_RASTERIZER_DISCARD);
    glEnableVertexAttribArray(0);
    const float *f = glMapBufferRange(GL_TRANSFORM_FEEDBACK_BUFFER, 0, 8 * sizeof(float), GL_MAP_READ_BIT);
    if (!f) {
        printf("变换反馈：映射缓冲失败 %#x\n", glGetError());
        return 0;
    }
    int ok = 1;
    for (int i = 0; i < 8; i++) ok &= f[i] == i * 2 + 1;
    printf("变换反馈：读回 %g %g %g … %g，%s\n", f[0], f[1], f[2], f[7], ok ? "对" : "不对（应该是 1 3 5 … 15）");
    glUnmapBuffer(GL_TRANSFORM_FEEDBACK_BUFFER);
    return ok;
}

// 计算着色器（GLES 3.1）：256 个线程各写 i*i 进存储缓冲，读回来核对。
static int check_compute(void) {
    static const char *cs = "#version 310 es\n"
        "layout(local_size_x = 64) in;\n"
        "layout(std430, binding = 0) buffer B { uint d[]; };\n"
        "void main() { uint i = gl_GlobalInvocationID.x; d[i] = i * i; }\n";
    GLuint p = glCreateProgram();
    glAttachShader(p, compile(GL_COMPUTE_SHADER, cs));
    if (!link_checked(p, "计算着色器")) return 0;
    GLuint buf;
    glGenBuffers(1, &buf);
    glBindBuffer(GL_SHADER_STORAGE_BUFFER, buf);
    glBufferData(GL_SHADER_STORAGE_BUFFER, 256 * 4, 0, GL_DYNAMIC_READ);
    glBindBufferBase(GL_SHADER_STORAGE_BUFFER, 0, buf);
    glUseProgram(p);
    glDispatchCompute(4, 1, 1);
    glMemoryBarrier(GL_ALL_BARRIER_BITS);
    const uint32_t *d = glMapBufferRange(GL_SHADER_STORAGE_BUFFER, 0, 256 * 4, GL_MAP_READ_BIT);
    if (!d) {
        printf("计算着色器：映射缓冲失败 %#x\n", glGetError());
        return 0;
    }
    int bad = 0;
    for (uint32_t i = 0; i < 256; i++) bad += d[i] != i * i;
    printf("计算着色器：256 个值 %s\n", bad ? "有错" : "全对");
    glUnmapBuffer(GL_SHADER_STORAGE_BUFFER);
    return !bad;
}

static int gles3_main(void) {
    GLint major = 0, minor = 0;
    glGetIntegerv(GL_MAJOR_VERSION, &major);
    glGetIntegerv(GL_MINOR_VERSION, &minor);
    printf("GL_VERSION: %s\n", (const char *)glGetString(GL_VERSION));
    printf("GLSL: %s\n", (const char *)glGetString(GL_SHADING_LANGUAGE_VERSION));
    glViewport(0, 0, 64, 64);
    glClearColor(0, 0, 0, 1);
    int flat = check_flat();
    int inst = check_instanced();
    int xfb = check_xfb();
    int comp = major > 3 || (major == 3 && minor >= 1) ? check_compute() : -1;
    if (comp < 0) printf("计算着色器：不是 GLES 3.1，跳过\n");
    GLenum err = glGetError();
    if (err) printf("还有没取走的 GL 错误：%#x\n", err);
    printf("RESULT version=%d.%d flat_vertex=%d instanced=%d xfb=%d compute=%d\n", major, minor, flat, inst,
           xfb, comp);
    return !(inst && xfb && comp != 0);
}

int main(int argc, char **argv) {
    // glbench gles3：64×64 的 pbuffer、GLES 3 上下文。
    int gles3 = argc > 1 && strcmp(argv[1], "gles3") == 0;
    // glbench astc <目录> [秒数]：2048×2048 的 pbuffer 放得下按 1:1 画的纹理。
    int astc = argc > 2 && strcmp(argv[1], "astc") == 0;
    int width = gles3 ? 64 : astc ? 2048 : argc > 2 ? atoi(argv[1]) : 1920;
    int height = gles3 ? 64 : astc ? 2048 : argc > 2 ? atoi(argv[2]) : 1080;
    double seconds = argc > 3 ? atoi(argv[3]) : 3;

    EGLDisplay dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    if (!eglInitialize(dpy, 0, 0)) {
        printf("eglInitialize 失败：%#x\n", eglGetError());
        return 1;
    }
    const EGLint attrs[] = {EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
                            EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_RENDERABLE_TYPE,
                            gles3 ? EGL_OPENGL_ES3_BIT : EGL_OPENGL_ES2_BIT, EGL_NONE};
    EGLConfig config;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, attrs, &config, 1, &n) || n == 0) {
        printf("没有合适的 EGL 配置：%#x\n", eglGetError());
        return 1;
    }
    const EGLint surface_attrs[] = {EGL_WIDTH, width, EGL_HEIGHT, height, EGL_NONE};
    EGLSurface surface = eglCreatePbufferSurface(dpy, config, surface_attrs);
    eglBindAPI(EGL_OPENGL_ES_API);
    const EGLint ctx_attrs[] = {EGL_CONTEXT_CLIENT_VERSION, gles3 ? 3 : 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, config, 0, ctx_attrs);
    if (!surface || !ctx || !eglMakeCurrent(dpy, surface, surface, ctx)) {
        printf("建上下文失败：%#x\n", eglGetError());
        return 1;
    }
    printf("GL_RENDERER: %s\n", (const char *)glGetString(GL_RENDERER));
    if (gles3) return gles3_main();
    printf("分辨率 %dx%d，每项 %d 秒\n", width, height, (int)seconds);
    if (astc) return astc_main(argv[2], seconds);

    static const float quad[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    GLuint vbo;
    glGenBuffers(1, &vbo);
    glBindBuffer(GL_ARRAY_BUFFER, vbo);
    glBufferData(GL_ARRAY_BUFFER, sizeof quad, quad, GL_STATIC_DRAW);
    glVertexAttribPointer(0, 2, GL_FLOAT, 0, 0, 0);
    glEnableVertexAttribArray(0);
    glViewport(0, 0, width, height);
    glClearColor(0, 0, 0, 1);

    GLuint fill = program(VS, FS_FILL), alu = program(VS, FS_ALU);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE);
    double fill_fps = run(fill, 8, seconds);
    glDisable(GL_BLEND);
    double alu_fps = run(alu, 1, seconds);
    double mpix = (double)width * height / 1e6;
    printf("填充（每帧 8 层混合）：%.1f 帧/秒，%.0f 百万像素/秒\n", fill_fps, fill_fps * 8 * mpix);
    printf("着色器（曼德博 64 次迭代）：%.1f 帧/秒\n", alu_fps);
    printf("RESULT fill_fps=%.2f alu_fps=%.2f\n", fill_fps, alu_fps);
    return 0;
}
