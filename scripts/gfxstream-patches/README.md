# gfxstream 补丁

`scripts/install.sh --with-gpu` 和 `scripts/build-gfxstream.ps1`（Windows，`install.ps1 -WithGpu` 调用它）构建 gfxstream 时，
按文件名顺序把这里的补丁打到固定版本（`GFXSTREAM_REF`）上。

| 补丁 | 做什么 |
|---|---|
| `0001-setup-window-with-dpr.patch` | 加 `gfxstream_backend_setup_window_with_dpr`：把画面直接画到窗口里时按屏幕缩放比例（Retina 是 2）出像素。原来的接口写死 1，高分屏上会糊。 |
| `0002-subwindow-keep-focus.patch` | 在窗口里放子视图时不再 `makeKeyAndOrderFront`：窗口归播放器管，不该被渲染器拉到最前、抢键盘焦点。 |
| `0003-wgl-include-vector.patch` | `egl_os_api_wgl.cpp` 补 `#include <vector>`：上游用 MSVC 的标准库时碰巧间接包含了，换成 llvm-mingw 的 libc++ 编不过。 |
| `0004-swapchain-prefer-mailbox.patch` | 直接画到窗口时，交换链有 MAILBOX 就用它（环境变量 `GFXSTREAM_PRESENT_MODE=fifo` 退回原来的 FIFO）。FIFO 下队列满了，下一次呈现要等显示器刷新，客户机的 `RESOURCE_FLUSH` 跟着卡最多一帧；MAILBOX 直接替换排队的那张，同样不撕裂。macOS（MoltenVK）不提供 MAILBOX，不受影响。 |

没打补丁的库也能用：播放器会退回每点一个像素画（高分屏上糊一点），或者整个退回 CPU 拷贝画面。

更新 gfxstream 版本时，在新版本上重新生成补丁：

```sh
git -C path/to/gfxstream diff > scripts/gfxstream-patches/0001-....patch
```
