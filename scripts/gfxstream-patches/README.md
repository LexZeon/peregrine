# gfxstream 补丁

`scripts/install.sh --with-gpu` 和 `scripts/build-gfxstream.ps1`（Windows，`install.ps1 -WithGpu` 调用它）构建 gfxstream 时，
按文件名顺序把这里的补丁打到固定版本（`GFXSTREAM_REF`）上。

| 补丁 | 做什么 |
|---|---|
| `0001-setup-window-with-dpr.patch` | 加 `gfxstream_backend_setup_window_with_dpr`：把画面直接画到窗口里时按屏幕缩放比例（Retina 是 2）出像素。原来的接口写死 1，高分屏上会糊。 |
| `0002-subwindow-keep-focus.patch` | 在窗口里放子视图时不再 `makeKeyAndOrderFront`：窗口归播放器管，不该被渲染器拉到最前、抢键盘焦点。 |
| `0003-wgl-include-vector.patch` | `egl_os_api_wgl.cpp` 补 `#include <vector>`：上游用 MSVC 的标准库时碰巧间接包含了，换成 llvm-mingw 的 libc++ 编不过。 |
| `0004-astc-native-optimal-tiling.patch` | 主机显卡在优化排布下支持 ASTC 就直接用，不再要求线性排布也支持。Apple 的显卡（MoltenVK）压缩格式只有优化排布，原来因此总是把 ASTC 纹理解压成 RGBA8 再用：Vulkan 下新建纹理慢 17–30 倍、局部更新慢 3.7 倍、显存多占 10 倍（数字见 `docs/research/gpu.md`）。日志里 `ASTC emulation:off` 就是用上了。 |
| `0005-emulate-provoking-vertex-last.patch` | 主机驱动没有 `VK_EXT_provoking_vertex` 时替它报上（`provokingVertexLast=1`），建设备时再拿掉。安卓里的 ANGLE 没有这个扩展就只开放 GLES 2.0，MoltenVK 没有它（Metal 只能取第一个顶点）。代价是 flat 变量取图元的第一个顶点而不是最后一个（`docs/research/gpu.md`「GLES 3.1」）。环境变量 `GFXSTREAM_NO_PROVOKING_VERTEX_EMULATION=1` 关掉。 |

没打补丁的库也能用：播放器会退回每点一个像素画（高分屏上糊一点），或者整个退回 CPU 拷贝画面；ASTC 纹理照旧被解压（慢、占显存，画面一样）；Mac 上安卓里的 GLES 只有 2.0。

更新 gfxstream 版本时，在新版本上重新生成补丁：

```sh
git -C path/to/gfxstream diff > scripts/gfxstream-patches/0001-....patch
```
