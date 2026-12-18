# GPU 加速：virtio-gpu 3D + gfxstream

**现状（2026-12-11）：macOS 和 Windows（ARM64 真机实测）上都能用了。** 安卓的 GLES 走 ANGLE，ANGLE 底下是 gfxstream
的 Vulkan 编码器，命令经 virtio-gpu 送到主机，由 gfxstream 执行：macOS 上在 MoltenVK（Metal）上，Windows 上在显卡驱动
自带的 Vulkan 上。没有 gfxstream 的库时自动退回原来的软件渲染（SwiftShader，全在 vCPU 上算）。

## 实测（M2 Max，同一台机器、同一个镜像）

| 项目 | 软件渲染（SwiftShader） | 主机 GPU（gfxstream + MoltenVK） | 倍数 |
|---|---|---|---|
| GLES 填充：1920×1080，每帧 8 层全屏混合 | 131 帧/秒（22 亿像素/秒） | 3460 帧/秒（574 亿像素/秒） | **26×** |
| GLES 着色器：1920×1080，每像素曼德博 64 次迭代 | 65 帧/秒 | 2843 帧/秒 | **43×** |
| 再次开机到桌面 | 2.8–2.9 秒 | 3.0 秒 | 持平 |
| 触摸到新画面（`bench`） | 25.8 毫秒 | 22.0 毫秒 | |
| 截图取帧（`bench`） | 1.26 毫秒 | 1.17 毫秒 | |

前两行是 `tools/guest-glbench`：在安卓里离屏（pbuffer）画，每 4 帧 `glFinish` 一次，量的是真正画完的帧，不经过
SurfaceFlinger 和显示。`GL_RENDERER` 分别是 `ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device …))` 和
`ANGLE (Apple, Vulkan 1.4.357 (Virtio-GPU GFXStream (Apple M2 Max) …), gfxstream (MoltenVK)-26.2.99)`。
SurfaceFlinger、开机动画、系统界面也都跑在主机 GPU 上（`dumpsys SurfaceFlinger` 的 GLES 一行同上）。

## ASTC 压缩纹理（2026-12-11）

手游的纹理大多是 ASTC。Apple 的显卡本身支持全部 ASTC 格式（MoltenVK 报 `textureCompressionASTC_LDR=1`，4×4 到 12×12
在优化排布下都能采样、过滤、拷贝），但压缩格式没有线性排布。gfxstream 原来要求两种排布都支持，不然就「模拟」：
每张 ASTC 纹理另建一张 RGBA8，数据传上来后用计算着色器解压进去，之后采样的是解压后的那张。补丁 0004
（`scripts/gfxstream-patches`）改成只看优化排布，Mac 上就直接用原生 ASTC。日志里每个应用建 VkDevice 时的
`ASTC emulation:off/on` 说明用的是哪种。

M2 Max 上用 `tools/guest-glbench/vkastc`（安卓里直接调 Vulkan，游戏多半是这样）量的，2048×2048 的纹理：

| 项目 | 模拟（补丁前） | 原生（补丁后） | |
|---|---|---|---|
| 新建并上传 4×4 | 4.30 毫秒 | 0.18 毫秒 | 24× |
| 新建并上传 8×8 | 2.06 毫秒 | 0.12 毫秒 | 17× |
| 新建并上传 12×12 | 3.30 毫秒 | 0.11 毫秒 | 30× |
| 局部更新（已在用的纹理里换 256×256） | 2.48 毫秒 | 0.67 毫秒 | 3.7× |
| 留着 64 张 8×8（原样 64 MiB）时主机进程多占 | 1144 MB | 112 MB | |
| 日志「Compressed image is being transitioned from readable to writable」 | 1211 条 | 0 | |

最后一行就是玩游戏时刷屏的那条警告（一局绝区零 4920 条）。画面对照：把纹理 blit 成 RGBA8 读回，和 astcenc 自己解出来的
结果逐像素比，两种都对（最多差 1，舍入）。数据和对照程序见 `tools/guest-glbench/astc/make-astc.sh`。

走 GLES（ANGLE）时两种几乎没差别：`glbench astc` 量到上传、采样速度一样，画面也都对（另外测了 sRGB、mip、局部更新）。
模拟版日志里 ANGLE 只为 sRGB 的 ASTC 建了解压管线，普通 ASTC 没交给 gfxstream 模拟。另外顺带发现安卓里的 ANGLE
只建得出 GLES 2.0 的上下文，原因和修法见下一节。

## GLES 3.1（2026-12-12）

原来安卓里的 ANGLE 只建得出 GLES 2.0 的上下文（要 3.0 返回 `EGL_BAD_MATCH`，SurfaceFlinger 的 RenderEngine 也是 2.0），
虽然 `ro.opengles.version` 是 3.1。原因在 ANGLE（镜像里的是 `b1320fdb`）的 `vk_renderer.cpp`：`getMaxSupportedESVersion()`
在 `VK_EXT_provoking_vertex` 的 `provokingVertexLast` 不支持时把版本压到 2.0。GLES 的 flat 变量取图元最后一个顶点的值，
Vulkan 默认取第一个，要这个扩展才能改。其他条件（独立混合、标准采样位置、顶点阶段写存储缓冲、描述符数量）都满足，
没有几何着色器所以封顶 3.1。Metal 只有「第一个顶点」一种约定，MoltenVK（1.4.2）没有这个扩展，gfxstream 也就报不出来
（安卓里的 gfxstream 驱动是认识它的）。

补丁 0005 让 gfxstream 在主机驱动没有这个扩展时替它报上（扩展列表里加上，功能里 `provokingVertexLast=1`），
建设备时再把扩展名和功能结构拿掉，不交给 MoltenVK；管线里带的 `VkPipelineRasterizationProvokingVertexStateCreateInfoEXT`
MoltenVK 不认识，直接忽略。设环境变量 `GFXSTREAM_NO_PROVOKING_VERTEX_EMULATION=1` 关掉（ANGLE 退回 2.0）。

| | 补丁前 | 补丁后 |
|---|---|---|
| SurfaceFlinger 的 RenderEngine | OpenGL ES 2.0 | OpenGL ES 3.1 |
| `glbench gles3` 建 ES3 上下文 | 没有合适的 EGL 配置 | 3.1，GLSL ES 3.10 |
| 实例化、变换反馈（ANGLE 用顶点阶段写存储缓冲模拟）、计算着色器 | — | 都对 |
| flat 变量取哪个顶点 | — | 第 1 个（GLES 规定第 3 个） |
| `glbench` 1080p 填充 / 着色器（各两次的平均） | 3480 / 2895 帧/秒 | 3500 / 2870 帧/秒 |

代价就是 flat 变量取的是图元的第一个顶点。一个图元里各顶点的 flat 值相同时（最常见的用法：实例号、材质号、骨骼索引）
没区别；不同时（比如共用顶点的低多边形网格用 flat 法线）会取到另一个顶点的值，面的明暗会不对。Vulkan 应用自己选了
`VK_PROVOKING_VERTEX_MODE_LAST_VERTEX_EXT` 也一样。要彻底解决得在 gfxstream 里按这个模式重排索引（三角形列表把每个
三角形的顶点轮换一下，条带、扇形另算，没有索引的绘制要先生成索引），ANGLE 的 Metal 后端就是这么做的。
补丁后 ASTC 的两套测试（`glbench astc`、`vkastc`）照样逐像素全对，速度没变。

## 设置页只剩色块（2026-12-12）

用显卡渲染时，设置页的文字和图标都画不出来，只剩卡片和色块，状态栏的电池图标成了一团噪点；软件渲染时都正常。
这时 ANGLE 在设置和系统界面里报 `initMemoryAndNonZeroFillIfNeeded` 失败（`VK_ERROR_FEATURE_NOT_PRESENT`）。

ANGLE 在分块渲染的显卡（Apple 的就是）上模拟 `GL_EXT_multisampled_render_to_texture`：给隐式的多重采样图像要
「设备本地 + 延迟分配」的显存，颜色图像还带着「输入附件」用途（`vk_helpers.cpp` 的
`initImplicitMultisampledRenderToTexture`，注释里说找不到合适显存的情况不处理）。MoltenVK 不让带输入附件的图像用
延迟分配（Metal 的无存储纹理不能当纹理读）。在安卓里直接问驱动（4 倍多重采样，显存类型 2 是延迟分配的）：

| 图像用途 | 允许的显存类型 |
|---|---|
| 暂存 + 颜色 + 输入附件（ANGLE 的颜色图像） | 0、1 |
| 暂存 + 颜色 | 0、1、2 |
| 暂存 + 深度模板（ANGLE 的深度模板图像） | 0、2 |

所以 VMA 找不到合适的类型，返回 -8，用到这个扩展的那一遍绘制全丢了。修法是开机参数加
`androidboot.hardware.angle_feature_overrides_disabled=enableMultisampledRenderToTexture`（只在 macOS 上；镜像的
`init_graphics.vendor.rc` 把它转成 `debug.angle.feature_overrides_disabled`），ANGLE 不再提供这个扩展，应用改用普通的
多重采样再解析。之后设置页、电池图标都正常，分配失败 0 次；GLES 3.1 和 `glbench` 的数字不变。

## 绝区零画质（2026-12-12）

觉得画面不够清楚，有两层原因，都在游戏的标题画面上看得出来（国际服 3.4.0，Unity 走 Vulkan）：

1. **安卓分辨率比显示的小，上屏时被拉大。** 「自动」清晰度以前按窗口默认大小（屏幕的 85%）算，2560×1440、2 倍缩放的
   屏上是 2176×1224；窗口放大到 2440×1372（最大化，侧边栏还在）时放大 1.12 倍，全屏时 1.18 倍。gfxstream 上屏是
   `vkCmdBlitImage` 线性过滤，一拉大就糊。现在「自动」按全屏时放得下的最大 16:9 画面算（上限 1440），这块屏上就是
   2560×1440：全屏一比一，窗口里是缩小（多出来的像素当超采样用）。
2. **游戏自己的设置偏保守。** 安卓里的型号是 Cuttlefish（`ro.product.model`），游戏不认识这台设备：画质档位「高」，
   但「渲染精度」「阴影精度」是「中」，帧率只有 30 / 60 两档。这几项在游戏的设置 → 画面里自己改成「高」。改型号能让游戏
   当成认识的手机（解锁 120 帧之类），但那是冒充别的设备，没做。

同一块区域的截图对照：2176×1224 + 渲染精度「中」再拉到 2560×1440，和 2560×1440 + 「高」比，录像带盒上的小字
从糊成一片到能看清。标题画面的帧率和显卡占用（M2 Max，12 核、16 GB，SurfaceFlinger `--timestats` 的游戏图层平均帧率，
`ioreg` 的 AGX「Device Utilization %」每秒一次取 10 秒平均）：

| 分辨率 | 渲染精度 | 帧率 | 显卡占用 |
|---|---|---|---|
| 2176×1224 | 中 | 61.9 | 32% |
| 2176×1224 | 高 | 61.9 | 30% |
| 2560×1440 | 中 | 62.2 | 15% |
| 2560×1440 | 高 | 62.0、61.9 | 12%、12% |

都跑满 60 帧（游戏最高 60）。两种分辨率是两次开机量的，显卡占用的高低多半是两次开机之间的差别（1440 不该更省）；
设置之间看不出差别。标题画面比较轻，进游戏世界后的负担没量（测试用的是用户实例的克隆，没进游戏世界、没动账号）。

顺带发现的：游戏在 `Android/data/com.HoYoverse.Nap/files/` 存了 203 MB 的 `vulkan_pso_cache.bin`（另有 1.6 GB 的
`vulkan_pso_cache-cache.bin`），开局 `vkCreatePipelineCache` 交给驱动。MoltenVK 的 `MVKPipelineCache::readData` 把里面的
着色器一个个交给 MTLCompilerService 编，约 0.6 秒一个、单核跑满，这段时间游戏黑屏。Metal 的编译缓存按程序存：播放器的
（按 bundle id）已经有 379 MB，命令行 `peregrine` 是 ad hoc 签名，标识带哈希、每次编译都变，测试时从头编，一直
黑屏；把这两个文件挪走后 40 秒到标题画面。

## 绝区零建模闪黑（2026-12-13）

用户说绝区零里角色建模有时会闪黑。用户的设置是安卓内存 24 GB、12 核，主机是 32 GB 的 M2 Max。

**先排除了显存一致性。** 主机可见的 blob 直接 `hv_vm_map` 进客户机，客户机按 gfxstream 报的缓存属性映射。如果报的是
写合并、主机这边又是可缓存的，两边属性不一致，主机缓存里的旧数据（比如新页清零留下的脏行）可能盖掉客户机刚写的
骨骼矩阵、光照参数，表现正是某一帧模型变黑。查下来 MoltenVK 在 Apple 芯片上的「主机可见 + 一致」显存同时带
`HOST_CACHED`，gfxstream 的 `computeCaching` 因此报「可缓存」，两边一致。`tools/guest-glbench/vkcoherent` 每轮新分配
4 MiB，CPU 写 → CPU 读、CPU 写 → 显卡读、显卡写 → CPU 读各 100 轮，0 个字不对。

**内存压力是实打实的。** 用户实例的 APFS 克隆按用户的设置开机、进游戏世界（每 5 秒记一次主机内存）：

| 时间 | 虚拟机常驻 | 系统可用 | 压缩器 | 交换区 |
|---|---|---|---|---|
| 标题画面（5 分钟） | 8.7 GB | 74% | 4.8 GB | 0 |
| 点「进入游戏」后 5 秒 | 10.3 GB | 71% | 5.9 GB | 0 |
| 之后 40 秒 | 0.7 GB（其余被压缩、换出） | 38% | 16.5 GB | 0.5 GB |
| 再 40 秒 | 1.0 GB | 34% | 15.1 GB | 4.1 GB |

`top` 里虚拟机占 15 GB，其中 14 GB 是压缩的；安卓里 `free` 只用了 8.7 GB（应用 4.1 GB、文件缓存 3.9 GB）。差的是
安卓用过又释放的内存：客户机碰过的页主机就一直留着（没有内存气球），再加 gfxstream 和 MoltenVK 的分配。用户机器上
同时还开着 8.5 GB 的 wine。安卓给 24 GB 时只会越玩越多。显卡用的是同一块内存，主机开始压缩、换页后，主机这边的
渲染线程、纹理上传都会被拖慢。没能在测试里直接抓到闪黑那一帧，但这是眼下最可能的原因。

改了什么：

- 启动器的内存选项最多到电脑内存的一半（`settings::memory_limit_mb`），只有 8 GB 标「大型游戏推荐」（以前 8 GB 以上
  都标）；已经设得更大的照样显示，下面一行黄字说明为什么不行、建议多少。
- 播放器开机时安卓内存超过电脑一半就在 `player.log` 记一条警告；`host_watch.rs` 每 2 秒看一次主机内存
  （`kern.memorystatus_level`、`vm.swapusage`、本进程的 `phys_footprint`），紧张（可用低于 35%，回到 45% 以上算缓过来）
  和每多换出 512 MB 时记一行，带虚拟机占多少。
- MoltenVK 的警告和报错直接写标准错误，双击打开的播放器以前全丢了。现在 `logging::capture_stderr` 把 fd 2 接到管道，
  每种第一次出现记一行（`STDERR`），之后只在第 10、100、1000……次记次数。

下次用户再看到闪黑，先在 `player.log` 里找同一时间有没有「电脑内存紧张」「往硬盘换页」或 `[mvk-error]`。

后来做了（2026-12-18）：virtio-balloon 的空闲页上报（`VIRTIO_BALLOON_F_REPORTING`，`virtio/balloon.rs`）。镜像里的
`virtio_balloon.ko` 开机时不会自己加载，由开机整备 `insmod`。空闲页还给主机后，虚拟机占的内存跟着安卓实际用的走，
不再停在最高点：安卓 6 GB、占满 4 GB 再释放，约 20 秒内进程占用从 7.7 GB 回到 4.4 GB。做法和坑见 AGENTS.md「内存回收」。

**后来找到的真正原因：MoltenVK 的「快速数学」。** 上面的改动之后，用户按 8 GB 开机，Mac 可用内存 72% 到 85%、没有换页，
绝区零里角色的脸照样满是黑色和亮黄的噪点（用户截图：头发、衣服正常，只有脸部皮肤），连拍几张噪点位置每帧都不一样。
内存那条线索对这一次不成立。游戏走的是 Vulkan（gfxstream 日志里 `application:'Unity'` 的 VkDevice 一直开着），
着色器经 SPIRV-Cross 转成 MSL，MoltenVK 默认带 Metal 的 fast math 编译（`MVK_CONFIG_FAST_MATH_ENABLED`，1.4.2 默认开）：
编译器可以近似计算、假设没有 NaN / 无穷大，卡通渲染里脸部的光照算式在这种假设下出 NaN 或者被改写，就是黑点。

在用户正在玩的那台安卓上对照（同一个角色、同一个地方）：设 `MVK_CONFIG_FAST_MATH_ENABLED=0` 重开，脸干干净净；默认
（开着）满脸噪点。代价：`glbench` 各跑两遍，填充 3527 → 3437 帧/秒、着色器 2874 → 2816 帧/秒，慢 2% 到 3%。
`gfxstream.rs` 现在默认设成 0（用户自己设了的照旧）。改了编译选项后 Metal 的着色器缓存全部失效：第一次进游戏要重新编译，
绝区零从启动到标题画面黑屏约 4 分半，之后正常。

之前说的「整个模型闪一下黑」多半也是同一个原因（某一帧光照出 NaN），还要用户再玩一阵确认；内存给太大照样会让 Mac
换页、拖慢渲染，启动器里的限制和日志里的内存记录留着。

## 画面上屏和刷新率

画面怎么上屏（1080×2400，开机后连续 10 秒开关应用列表，两轮）：

| 显示路径 | 播放器进程 CPU（含 vCPU） | 每帧的额外工作 |
|---|---|---|
| CPU 拷贝（`--copy-frames`，以前的做法） | 58%、64% 个核 | 显存读回 10 MiB → CPU 缩放进窗口缓冲 → 系统合成 |
| GPU 直接画（现在的默认） | 43%、47% 个核 | 无：gfxstream 用 Vulkan 交换链直接贴到窗口的 Metal 层 |

720×1280 时读回一帧平均 1.0–1.1 毫秒（GPU 线程上），1080×2400 约 3 毫秒，120 Hz 下就是帧时间的三分之一多。
命令行（`peregrine boot`，没有窗口）也不再每帧读回：截图时才读，`bench` 量到的触摸到新画面 21.4 毫秒、截图 1.23 毫秒，
和以前一样。

刷新率（安卓从 EDID 读，开机时定下）。触摸到新画面基本就是一到两个帧间隔：

| 分辨率 | 60 Hz | 120 Hz | 240 Hz |
|---|---|---|---|
| 1080×2400 | 18.8 毫秒 | 10.0–10.8 毫秒 | 放不下，降到 120 |
| 720×1280 | | | 8.0 毫秒 |

播放器默认跟主显示器一样（这台 Mac 接的是 240 Hz 的显示器）。EDID 的像素时钟只有 16 位（上限 655 MHz），
1080×2400 就算把消隐压到最窄也只到 235 Hz；这时降到要的刷新率的整数分之一（240 → 120），而不是放得下的最高值
（216 Hz 在 240 Hz 的显示器上每秒要重复二十多帧）。同样滑动 40 次，120 Hz 出了 1370 帧（60 Hz 683 帧），
播放器进程的 CPU 时间多三成（11.2 对 8.5 秒）。安卓空闲时没有区别（60 / 240 Hz 空闲 20 秒，CPU 时间 1.8 / 2.0 秒，
陷出 587 / 588 次）：不画东西时垂直同步是停着的。

软件渲染时不一样（Windows ARM64，720×1280）：120 Hz 的触摸到新画面 15.6 毫秒，反而比 60 Hz 的 13.3 毫秒慢；同样滑动
40 次出帧 1065 对 565，vCPU 时间多两成（78 对 65 秒）。延迟花在 CPU 画图上，帧间隔缩短没有用，所以播放器只在用显卡
渲染时跟显示器走，软件渲染时 60 Hz。

## 实测（Windows 11 ARM64，NVIDIA RTX Spark N1X 显卡，720×1280，60 Hz）

第一次用 macOS 上交叉编译的库（见下面「Windows 的构建」），`peregrine bench`，和同一台机器上软件渲染的结果比：

| | 软件渲染 | 显卡渲染 |
|---|---|---|
| GLES 1080p 填充（每帧 8 层混合） | 188 帧/秒 | 3221 帧/秒 |
| GLES 着色器（每像素 64 次迭代） | 119 帧/秒 | 4696 帧/秒 |
| 触摸到新画面 | 13.4 毫秒 | 7.1 毫秒 |
| 截图（取帧） | 1.8 毫秒 | 2.7 毫秒（多一次从显存读回） |
| 开机到桌面（全新实例） | 7.4 秒 | 8.0 秒 |

之后换成在这台电脑上用 `install.ps1 -WithGpu` 本机编译的库（见下面「Windows 的构建」），结果一样：填充 3269、
着色器 4770 帧/秒，触摸到新画面 6.8–11.9 毫秒（三轮自检），截图 2.4 毫秒，全新实例开机到桌面 7.7 秒、再次开机 5.3 秒。

安卓里看到的渲染器：`ANGLE (NVIDIA, Vulkan 1.4.357 (NVIDIA Virtio-GPU GFXStream (NVIDIA RTX Spark N1X …)))`。
WHPX 给的客户机物理地址是 39 位（512 GiB），放得下 `0x8_0000_0000` 起 8 GiB 的共享内存窗口，blob 映射照常工作。

## 怎么用

安装脚本加 `--with-gpu` 就全做好了（`brew install meson ninja molten-vk` 之后，约多半分钟），`peregrine doctor`
里「显卡渲染」一行说明能不能用。Windows 上是 `install.ps1 -WithGpu`，见下面「Windows 的构建」。macOS 上手工做的话：

1. 装 MoltenVK（Apache-2.0）：`brew install molten-vk`。
2. 构建 gfxstream 的主机库（上游 https://github.com/google/gfxstream，19 秒；安装脚本固定用测过的
   `603c844ab8330772e43a0fdb8b19d56888aeb16c`）：

   ```bash
   git clone --depth 1 https://github.com/google/gfxstream && cd gfxstream
   meson setup -Ddefault_library=shared -Dgfxstream-build=host -Dbuildtype=release build-host
   meson compile -C build-host     # 产物 build-host/host/libgfxstream_backend.dylib
   ```

3. 把 `libgfxstream_backend.dylib` 放到 `peregrine` 旁边，或者用环境变量 `PEREGRINE_GFXSTREAM_LIB` 指过去。
4. `peregrine boot` / `peregrine-player` 默认 `--gpu auto`：找得到库就用主机 GPU，库加载或初始化失败就打一条警告、
   退回软件渲染。`--gpu gfxstream` 是必须用主机 GPU（失败就不开机），`--gpu software` 是强制软件渲染。
   实际用的是哪种，开机时打印「图形渲染：…」，`peregrine info` 的 `gpu` 字段也有。

环境变量都会自动设好，一般不用管：`ANDROID_EMU_VK_LOADER_PATH` 指向找到的 `libMoltenVK.dylib`（依次找 peregrine
旁边、`/opt/homebrew/lib`、`/usr/local/lib`）；`MVK_CONFIG_USE_METAL_ARGUMENT_BUFFERS=0`，不设的话 gfxstream 合成器的
SPIR-V 转 Metal 着色器时失败（"Argument buffer resource base type could not be determined"）；
`MVK_CONFIG_FAST_MATH_ENABLED=0`，不设的话绝区零角色的脸满是噪点（见上面「绝区零建模闪黑」，慢 2% 到 3%）。用户自己设了的不覆盖。

播放器默认让 gfxstream 直接把画面画到窗口上。显示有问题时加 `--copy-frames` 换回 CPU 拷贝（慢一些，但只依赖读回）。
安装脚本构建的 gfxstream 打了 `scripts/gfxstream-patches/` 里的两个小补丁（按屏幕缩放比例出像素、不抢窗口焦点）；
手工构建没打补丁的库也能直接画，只是 Retina 屏上按每点一个像素画，会糊一点。

## Windows 的构建

gfxstream 的 meson 构建在 Windows 上用的是 MinGW 风格的编译参数（比如 `-Wa,-mbig-obj`），不是 MSVC 的，所以用
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw)（clang + lld + libc++）编译。库对外是 C 接口，和 MSVC 编译的
peregrine 混用没问题；链接时加 `-static`，libc++ 和 libunwind 静态链进去，DLL 只依赖 KERNEL32、USER32、ADVAPI32
和系统自带的 UCRT。整个构建只需要补一行头文件（补丁 0003），ARM64 和 x64 都能编（x64 没在真机上跑过）。

`scripts/build-gfxstream.ps1`（`install.ps1 -WithGpu` 调用）在用户机器上做这些，全放在安装目录里、不要管理员权限：
下载固定版本的 llvm-mingw（按这台电脑的 CPU 选包，核对 SHA256）、在单独的 Python 虚拟环境里装 meson 和 ninja、
取固定提交的 gfxstream 打补丁、编译，产物复制成 peregrine 旁边的 `gfxstream_backend.dll`。之后再运行只重新编译改过的部分。

在 macOS 上交叉编译（开发时快速试改动用）：

```bash
# 交叉编译描述文件：c / cpp / ar / strip / windres 指向 llvm-mingw 的 aarch64-w64-mingw32-*（x64 换成 x86_64），
# [host_machine] 写 system = 'windows'、cpu_family = 'aarch64'
meson setup --cross-file win-aarch64.ini -Ddefault_library=shared -Dgfxstream-build=host -Dbuildtype=release \
    -Dc_link_args=-static -Dcpp_link_args=-static build-win-arm64
meson compile -C build-win-arm64     # 产物 build-win-arm64/host/libgfxstream_backend-0.dll，约 8 MB
```

## 实现

客户机这边什么都不用改：镜像里的 pastel APEX（`/apex/com.google.cf.vulkan/lib64/hw/`）同时带着 `vulkan.pastel.so` 和
gfxstream 的 `vulkan.ranchu.so`，bootconfig 改成 `hardware.vulkan=ranchu`、`cpuvulkan.version=0`、
`hardware.gltransport=virtio-gpu-asg` 就换过去了（`egl=angle` 不变）。macOS 上另加
`hardware.angle_feature_overrides_disabled=enableMultisampledRenderToTexture`（原因见「设置页只剩色块」）。

我们这边（`crates/peregrine-vmm`）：

- **64 位可预取 PCI 窗口**：`0x8_0000_0000` 起 8 GiB（`layout.rs`），设备树 `ranges` 加一项；只有设备要共享内存区时才
  开（`machine.rs`），客户机物理地址空间因此变大，HVF 的 IPA 位数按它算。`pci/config.rs` 支持 64 位 BAR（占两个槽）。
- **virtio 共享内存区**（cfg_type 8，`virtio_pci_cap64`）：virtio-gpu 的主机可见区 shmid 1，放在 BAR2，8 GiB。
  激活时把区域地址和一个 `GuestMapper`（运行中映射、撤销主机内存，`hv_vm_map`）交给设备。
- **virtio-gpu 3D 命令**（`virtio/gpu.rs`）：capset、上下文、3D 资源、blob、`MAP_BLOB` / `UNMAP_BLOB`、传输、
  `SUBMIT_3D`、`SET_SCANOUT_BLOB`；特性加 VIRGL、RESOURCE_UUID、RESOURCE_BLOB、CONTEXT_INIT。提供 capset 3（Vulkan）
  和 9（composer）。
- **栅栏**：有渲染器时所有带栅栏的命令都交给 gfxstream（同一条时间线上要按顺序完成），命令挂起，gfxstream 在自己的线程
  回调完成后再把回应放回 used ring。按上下文和 ring_idx 分时间线。
- **blob 映射**：gfxstream 按主机页（16 KiB）对齐 blob，并在 capset 里告诉客户机；客户机按 blob 大小依次分配共享内存区里
  的偏移，所以都对得上。一次开机实测 34 次映射（大多 1 MiB 左右），全部 16 KiB 对齐，没有一次要退回。没对齐的话我们
  拒绝这次映射并打警告（不做拷贝兜底）。
- **显示**：显卡渲染时 `Display` 改成「像素按需取」：客户机 flush 扫描输出时只把帧标成过期、代数加一（等新画面的人照样
  被叫醒），不读回。要像素的人（截图、`--copy-frames` 的窗口）调用 `snapshot` / `fresh_frame`：叫醒 GPU 线程整屏
  `transfer_read` 一次，等它读完（最多 1 秒，等不到就给手上最新的）。
- **直接画到窗口**（`peregrine-player`）：初始化渲染器时带 `VULKAN_NATIVE_SWAPCHAIN` 标志（gfxstream 才会建
  `DisplayVk`；不带的话往窗口上画会直接中止进程）。窗口建好、大小或缩放比例变了时，在界面线程上调用
  `gfxstream_backend_setup_window_with_dpr`（macOS 传 `NSWindow*`，用 Objective-C 运行时的 `[view window]` 取，
  不引入绑定库；Windows 传 `HWND`），按保持宽高比居中的位置放子视图。之后每次 flush 调 `stream_renderer_flush`，
  合成和上屏全在 GPU 上。挂不上（库太旧、没带标志）就退回 CPU 拷贝。四周留的边由 softbuffer 涂一次黑，之后窗口线程
  每帧什么都不做。
- **渲染器接口**（`gfxstream.rs`）：自己 dlopen `stream_renderer_*`，没有用 crates.io 上的 `rutabaga_gfx`。少一层、不受它
  的破坏性改动影响，编译时也不需要 gfxstream，库缺了只是退回软件渲染。
- **退出**：用过 gfxstream 的进程用 `_exit` 结束（`gfxstream::exit`）。正常 `exit()` 析构 C++ 全局对象时，gfxstream
  清理客户机进程的后台线程可能还在用它们，会段错误（播放器上遇到过）。

## 还没做的

- **KosmicKrisp**：MoltenVK 已被 Khronos 弃用（2026-11），macOS 26 以上推荐 KosmicKrisp（Mesa 的 Vulkan-on-Metal，
  通过 Vulkan 1.4 一致性测试）。gfxstream 用 `ANDROID_EMU_VK_ICD=kosmickrisp` 切换，要再测一遍。
- **多重采样渲染到纹理**：现在是关掉 ANGLE 的模拟（见「设置页只剩色块」）。要留着它，得让 gfxstream 在主机不给
  延迟分配时，用普通显存撑起客户机的延迟分配类型（VMA 是整块分配再切的，分配时不知道给哪张图像用）。
- **flat 变量取最后一个顶点**：见上面「GLES 3.1」一节，要在 gfxstream 里重排索引。
- **游戏的大管线缓存**：见「绝区零画质」一节。Metal 的编译缓存冷的时候（换了程序标识、系统清了缓存）开游戏要黑屏很久。
  可以让 gfxstream 不把客户机给的初始数据交给 MoltenVK（管线照样建，只是第一次用时现编），或者放到后台去编。
- **GLES 直通**：现在客户机 GLES 是 ANGLE 翻成 Vulkan。capset 8（gfxstream-gles）+ 主机 ANGLE 是另一条路，等有游戏
  在 ANGLE 上出问题再做。
- **打包**：安装脚本的 `--with-gpu` 现在是在用户机器上构建（要 meson、ninja、MoltenVK）。以后发版时放预编译的
  dylib（连 MoltenVK 一起放在 peregrine 旁边），就不用装这些了；那之前要逐个核对 gfxstream `third_party/` 的许可。
- **Windows x64**：库照样能编，但 x64 上安卓还起不来，没法实测。AMD、Intel 显卡的 Vulkan 驱动也还没测过。
- **Windows 打包**：和 macOS 一样，以后发版时放预编译的 DLL，就不用在用户机器上下载编译器了。
- **游戏实测**：Vulkan 帧率测试、真实游戏；设备复位、渲染器出错时的恢复。

## 调研时记下的（2026-12）

- **源码**：上游在 https://github.com/google/gfxstream（AOSP 的 `hardware/google/gfxstream` main 分支 2025 年初以后
  没有新提交，别用）。客户机端已经并进 Mesa（24.3 起），主机端没有。
- **主机 GLES**：gfxstream 主机端没有 GLES→Vulkan 翻译。macOS 上要么用内置翻译器走 OpenGL.framework（最高 GLES
  3.0），要么 dlopen ANGLE。所以先只做 Vulkan（Cuttlefish 叫 `gfxstream_guest_angle` 模式）。
- **C 接口**：`host/include/gfxstream/virtio-gpu-gfxstream-renderer.h`。初始化参数里 USER_DATA、RENDERER_FLAGS、
  FENCE_CALLBACK 是必需的；只给 `USE_VK` 标志就是只有 Vulkan。`stream_renderer_resource_map` 可重复调用，返回同一个地址；
  `transfer_read_iov` 按资源的线性布局（行宽 = 宽 × 每像素字节数）写，blob 资源不能用它读。
- **客户机需要的设备特性**：VIRGL、EDID、RESOURCE_UUID、RESOURCE_BLOB、CONTEXT_INIT（Linux 驱动要求有 VIRGL 才开
  context_init 和 HOST3D blob）。没有主机可见区时客户机映射直接失败。
- **Cuttlefish 的 bootconfig**（`crosvm_manager.cpp` 的 `ConfigureGraphics`）：`hardware.egl=emulation`（guest-ANGLE 模式为
  `angle`）、`hardware.vulkan=ranchu`、`hardware.gltransport=virtio-gpu-asg`、`opengles.version=196609`、`cpuvulkan.version=0`。
- **先例**：Cuttlefish 在 macOS 上只允许软件渲染；Android Emulator 在 macOS 上用它自己的 goldfish 设备，不是 virtio-gpu。
- **许可**：gfxstream、aemu、MoltenVK 都是 Apache-2.0，KosmicKrisp 属于 Mesa（以 MIT 为主，逐文件看 SPDX）。
