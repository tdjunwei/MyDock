# 一体化 Windows 桌面美化软件 —— 调研报告

> 目标：一个软件替代 Wallpaper Engine / Nexus(Dock) / TranslucentTB / Rainmeter(雨滴) / Fences(桌面收纳)，覆盖 **壁纸、灵动岛、Dock、桌面收纳、各类组件**，且 **资源占用低**。
> 调研日期：2026-12-01

---

## 1. 竞品现状

| 产品 | 覆盖能力 | 技术/价格 | 优点 | 缺点（=我们的机会） |
|---|---|---|---|---|
| **MyDockFinder** | Dock、顶部菜单栏、Launchpad、台前调度、热角、系统监控、动态壁纸、创意工坊 | WinUI + GPU 渲染，Steam 约 $5 买断，Steam 约 72% 好评 | 最接近"一站式"，仿 macOS 完成度高 | 强绑 macOS 风格；无原生灵动岛、无桌面收纳；闭源；部分用户反馈占用和稳定性问题 |
| **Seelen UI** | Dock、顶栏替换任务栏、开始菜单、平铺窗口管理、HTML 交互壁纸、桌面组件、Alt+Tab | Rust + Tauri(WebView2)，开源免费 | 功能最全的开源方案，组件/主题可扩展 | 偏极客（平铺 WM）；WebView 进程带来内存开销；无灵动岛；要求先关闭其他任务栏/壁纸工具 |
| **Lively Wallpaper** | 仅壁纸（视频/GIF/网页/程序） | WinUI 3，GPL-3.0 | 全屏/电池时自动暂停，可借鉴的暂停策略 | 单一功能 |
| **Wallpaper Engine** | 仅壁纸 + 工坊 | 付费 | 内容生态最大 | 单一功能；24H2 曾出现兼容问题 |
| **Rainmeter（雨滴）** | 组件 | 开源，皮肤脚本 | 极轻、生态大 | 门槛高，需改 ini |
| **TranslucentTB** | 任务栏透明/模糊 | 开源 | 轻量 | 单一功能 |
| **Fences / NoFences / DeskFrame / Desktop Fences+** | 桌面收纳 | Fences 付费；后三个开源(MIT 等) | 成熟交互参考 | 单一功能 |
| **灵动岛类**：DynamicWin、WinIsland、Lumen(Rust+Slint)、Dynamic-Island-for-Windows(Direct2D)、WinLand(WinUI3+插件)、eIsland(Electron) | 仅灵动岛 | 多为个人项目 | 有可参考实现 | 质量参差、维护不稳定 |

**结论**：市面上 **没有** 一个产品同时做好"壁纸 + 灵动岛 + Dock + 收纳 + 组件 + 低占用"。MyDockFinder 最接近但缺灵动岛/收纳且只有 macOS 风格；Seelen UI 最全但偏极客且基于 WebView。**"非 macOS 克隆、模块化、低占用的一体化美化套件"** 是明确的空位。

---

## 2. 产品定义建议

### 2.1 模块（全部可单独开关，关掉 = 不加载、零占用）
1. **壁纸**：静态 / 视频 / 网页(可选) / 着色器壁纸；多显示器；全屏、电池、锁屏、遮挡时暂停
2. **任务栏美化**：透明 / 模糊 / 亚克力 / 隐藏（替代 TranslucentTB）
3. **Dock**：固定应用、运行指示、窗口预览、放大动画、角标、多显示器
4. **灵动岛**：媒体播放(封面/进度/控制)、音量/亮度 OSD 替换、通知、下载/复制提示、计时器、充电
5. **桌面收纳**：分区格子、按规则自动归类(类型/日期)、双击桌面隐藏图标、折叠
6. **组件**：时钟、日历、天气、CPU/内存/网速/GPU、待办、便签、媒体、电池；拖拽摆放
7. **主题中心**：统一配色/圆角/模糊/字体一处设置，全模块联动；导入导出主题包

### 2.2 差异化卖点
- **一个进程 / 一个托盘图标 / 一个设置中心**，统一主题联动
- **资源预算公开**：设置页实时显示本软件 CPU/内存/GPU 占用
- **游戏模式**：检测全屏/独占应用 → 全部模块暂停渲染

---

## 3. 低占用技术方案

### 3.1 技术栈对比

| 方案 | 空闲内存（量级，二手数据仅供参考） | 开发效率 | 适合度 |
|---|---|---|---|
| Win32 + Direct2D/DirectComposition（C++ 或 Rust） | 个位数~几十 MB | 低 | ⭐ 最省，但 UI 开发成本高 |
| Rust + Slint / 自绘 + windows-rs | 十几~几十 MB | 中 | ⭐ 省资源与开发效率的平衡 |
| WinUI 3 / WPF（C#） | 几十~上百 MB | 高 | MyDockFinder/Lively 路线，Mica/亚克力原生 |
| Tauri（WebView2） | 每个 WebView 数十 MB 起 | 高 | Seelen UI 路线，多窗口时开销叠加 |
| Electron | 150 MB+ | 高 | ❌ 不符合"不占资源" |

**推荐**：
- **核心（Dock、灵动岛、任务栏、收纳、内置组件）**：Rust + `windows-rs` + DirectComposition/Direct2D 自绘（或 Slint）。所有浮层共用一个渲染设备、一个进程，事件驱动，**静止时 0 帧渲染**。
- **视频壁纸**：Media Foundation 硬件解码直接输出到 DComp 表面，不用浏览器内核。
- **网页壁纸 / 第三方组件**：作为 *可选插件*，按需懒加载 WebView2，关闭即释放——把"重"的东西隔离出去。
- 备选（想更快出 MVP）：C# + WinUI 3/WPF，但要严格控制常驻内存。

### 3.2 关键系统技术点
| 功能 | 实现要点 |
|---|---|
| 壁纸层嵌入 | 向 `Progman` 发送 `0x052C` 生成 `WorkerW`，把壁纸窗口挂到图标层后面。**Win11 24H2 改变了 WorkerW/Progman 层级**，导致多款壁纸软件出问题、微软曾因此阻止升级，必须针对 24H2+ 单独适配并持续回归测试 |
| 任务栏透明 | `SetWindowCompositionAttribute`(未公开 API) / DWM 属性；需随 Explorer 重启自动恢复 |
| 灵动岛媒体 | `GlobalSystemMediaTransportControlsSessionManager`(WinRT SMTC) 获取播放信息与控制 |
| 音量/亮度 OSD | Core Audio `IAudioEndpointVolume` 回调；WMI/`SetMonitorBrightness`；隐藏系统 OSD 需特殊处理 |
| 通知 | `UserNotificationListener`（需用户授权） |
| Dock 窗口跟踪 | `SetWinEventHook`（EVENT_OBJECT_CREATE/DESTROY/FOREGROUND），`DwmRegisterThumbnail` 做预览 |
| 全屏检测 | `SHQueryUserNotificationState` + 前台窗口矩形比对 + 遮挡检测（Lively 有完整暂停策略可参考） |
| 系统监控 | PDH / `GetSystemTimes` / IP Helper，1–2 秒采样，组件不可见时停止采样 |
| 桌面收纳 | 读取桌面 `SysListView32` 或直接管理桌面文件夹；Shell API 获取图标；注意与 Explorer 图标布局冲突 |

### 3.3 省资源设计原则
1. **单进程、共享渲染设备**；模块是 DLL/crate 内部插件，关闭即卸载
2. **事件驱动**，动画结束立即停帧；不用定时器轮询 UI
3. 全屏 / 电池 / 锁屏 / 窗口完全遮挡 → 暂停壁纸与动画
4. 图片/图标纹理按需加载、LRU 缓存、空闲时 `EmptyWorkingSet`
5. 视频壁纸硬解 + 降帧选项（30fps / 跟随显示器）
6. 目标预算（建议写进 CI 基准测试）：**空闲 < 60 MB 内存、CPU ≈ 0%；视频壁纸播放 CPU < 2%**

---

## 4. 风险
- **Windows 更新破坏未公开 API**（24H2 WorkerW 已有先例）→ 抽象兼容层 + 多版本测试机
- **与其他美化软件冲突**（ExplorerPatcher、StartAllBack、Windhawk）→ 启动检测并提示
- **杀软误报**（全局钩子、注入）→ 代码签名、避免 DLL 注入
- **创意工坊内容版权** → 不直接收录他人素材，做主题包格式 + 用户上传

---

## 5. 建议路线图
1. **MVP（4–6 周）**：壁纸(静态+视频，带暂停) + 任务栏透明 + 统一设置/托盘
2. **v0.2**：Dock
3. **v0.3**：灵动岛（媒体 + 音量 OSD）
4. **v0.4**：桌面收纳
5. **v0.5**：组件系统 + 主题包导入导出
6. **v1.0**：插件/网页壁纸（可选 WebView2）、主题社区

---

## 参考来源
- MyDockFinder：[Steam](https://store.steampowered.com/app/1787090) · [TechSpot](https://www.techspot.com/downloads/7932-mydockfinder.html) · [AlternativeTo](https://alternativeto.net/software/mydockfinder/about)
- Seelen UI：[GitHub](https://github.com/eythaann/Seelen-UI) · [seelen.io](https://seelen.io/apps/seelen-ui)
- Lively：[GitHub](https://github.com/rocksdanister/lively) · [Performance wiki](https://github.com/rocksdanister/lively/wiki/Performance) · [issue #474](https://github.com/rocksdanister/lively/issues/474)
- 灵动岛：[DynamicWin](https://github.com/FlorianButz/DynamicWin) · [WinIsland](https://alternativeto.net/software/winisland/about/) · [WinIsland X](https://fttawa.github.io/WinIsland-X/) · [WindowslandOverlay](https://github.com/FrigonTech/WindowslandOverlay)
- 桌面收纳：[NoFences](https://awesome.ecosyste.ms/projects/github.com%2Ftwometer%2Fnofences) · [Fences 替代品](https://alternativeto.net/software/fences/?license=free) · [DeskFrame](https://alternativeto.net/software/deskframe/about/)
- 24H2 壁纸兼容问题：[The Register](https://www.theregister.com/2025/04/14/windows_11_24h2_hold/) · [TechRadar](https://www.techradar.com/computing/windows/couldnt-install-windows-11-24h2-because-of-your-wallpaper-microsoft-has-finally-lifted-blocks-on-upgrades-due-to-customization-apps-with-some-catches) · [Lively issue #2506](https://github.com/rocksdanister/lively/issues/2506)
- 内存对比（二手、仅供参考）：[Win32 vs Electron](https://dev.to/gerus_team/your-electron-app-is-bloatware-we-tested-win32-and-got-a-27x-memory-reduction-8nl) · [Tauri 做浮层](https://dev.to/manasightgg/why-i-chose-tauri-v2-for-a-desktop-overlay-in-2026-597h)
- 中文美化方案综述：[爱范儿](https://www.ifanr.com/app/1230327) · [少数派](https://sspai.com/post/41307)
