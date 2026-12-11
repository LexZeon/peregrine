// guest-glbench：在安卓里量 GLES 的吞吐（离屏 pbuffer，不经过 SurfaceFlinger）。
//
// 不依赖 NDK：EGL / GLES / libc 的函数和常量都在这里自己声明，链接时用从镜像里拉出来的
// libEGL.so、libGLESv2.so、libc.so（见 build.sh）。程序入口也是自己写的，交给 bionic 的
// __libc_init。
//
// 用法：glbench [宽 高 秒数]，默认 1920 1080 3。输出每项的帧率，以及 GL_RENDERER。

#include <stddef.h>
#include <stdint.h>

int printf(const char *, ...);
int atoi(const char *);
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

int main(int argc, char **argv) {
    int width = argc > 2 ? atoi(argv[1]) : 1920;
    int height = argc > 2 ? atoi(argv[2]) : 1080;
    double seconds = argc > 3 ? atoi(argv[3]) : 3;

    EGLDisplay dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    if (!eglInitialize(dpy, 0, 0)) {
        printf("eglInitialize 失败：%#x\n", eglGetError());
        return 1;
    }
    const EGLint attrs[] = {EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
                            EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_NONE};
    EGLConfig config;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, attrs, &config, 1, &n) || n == 0) {
        printf("没有合适的 EGL 配置：%#x\n", eglGetError());
        return 1;
    }
    const EGLint surface_attrs[] = {EGL_WIDTH, width, EGL_HEIGHT, height, EGL_NONE};
    EGLSurface surface = eglCreatePbufferSurface(dpy, config, surface_attrs);
    eglBindAPI(EGL_OPENGL_ES_API);
    const EGLint ctx_attrs[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, config, 0, ctx_attrs);
    if (!surface || !ctx || !eglMakeCurrent(dpy, surface, surface, ctx)) {
        printf("建上下文失败：%#x\n", eglGetError());
        return 1;
    }
    printf("GL_RENDERER: %s\n", (const char *)glGetString(GL_RENDERER));
    printf("分辨率 %dx%d，每项 %d 秒\n", width, height, (int)seconds);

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
