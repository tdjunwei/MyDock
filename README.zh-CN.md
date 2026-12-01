# MyDock

[English](README.md) | **简体中文** | [繁體中文](README.zh-TW.md)

轻量的一体化 Windows 桌面美化工具（Rust + Win32 + DirectComposition / Windows.UI.Composition 自绘）。调研见 [RESEARCH.md](RESEARCH.md)。

## 下载使用
1. 打开 [Releases](https://github.com/tdjunwei/MyDock/releases)，下载最新的 `MyDock-vX.Y.Z-win-x64.zip`。
2. 解压到任意文件夹，双击 `mydock.exe`。
3. 首次运行如果出现 Windows SmartScreen"已保护你的电脑"：点"更多信息" →"仍要运行"（exe 未做付费代码签名）。
4. 右键 Dock 空白处打开 MyDock 菜单，点"设置…"打开设置窗口（任务栏、灵动岛、壁纸、桌面、语言），大部分选项也可以直接在菜单里切换；"开机自动启动"由你自己决定是否开启。
5. 退出：MyDock 菜单 →"退出 MyDock"，系统任务栏会自动恢复。

系统要求：Windows 10/11 64 位。内置 YouTube Music、设置窗口和网页壁纸需要 Microsoft Edge WebView2 运行时（Windows 11 自带）。

## 从源码构建

```powershell
cargo build --release
.\target\release\mydock.exe
```
- 配置文件：`%APPDATA%\MyDock\config.json`

## 功能
- **设置窗口**：任务栏与外观 / 灵动岛 / 壁纸 / 桌面 / 通用，和右键菜单始终同步（WebView2，只在打开时占用资源）。
- **界面语言**：English / 简体中文 / 繁體中文，默认跟随 Windows 显示语言（其他语言用英文），可在设置 → 通用里切换，即时生效。翻译表在 `assets/lang.json`。
- **Wallpaper Engine 壁纸库**：自动找到 Steam 创意工坊里下载的 Wallpaper Engine 壁纸；视频、网页壁纸直接动态播放（网页壁纸支持音频律动 API），场景壁纸提取高清静态图；鼠标悬停卡片平滑预览动态效果。副屏可选择是否也播放动态壁纸（关闭时显示静态画面，省 CPU 和内存）。
- **壁纸**：图片或视频（mp4 / mkv / webm / mov…），铺满并居中裁剪，兼容 Win11 24H2 新桌面层级。视频用 Media Foundation 硬件解码，交换链直接交给 DWM 合成（几乎不占 CPU），静音循环；全屏程序在前台、所有屏幕都被最大化窗口盖住、或使用电池时自动暂停。
- **Dock 任务栏**（替换系统任务栏，AppBar 占位；全屏 / 无边框全屏程序在前台时，该屏的 Dock 和灵动岛自动隐藏）
  - Liquid Glass 材质：DWM 模糊背景 + 可调透明度 + 双层高光边 + 投影；样式可选液态玻璃 / 渐变（无边框）/ 深色亚克力 / 模糊 / 全透明
  - macOS 式悬停放大（以光标为锚点，缓出动画，可开关，`bar.magnify_scale` 调倍数）；关闭放大时图标仍有悬停和按下反馈
  - 窗口状态：打开 = 圆点，前台 = 短横线，最小化 = 图标变淡
  - 右键任务 = Windows 同款跳转列表（应用自己的分类、最近 / 常用、任务，带图标）+ 应用名（新窗口；右键它 = 系统菜单：固定到开始屏幕、属性等）+ 关闭窗口；Shift+右键 = 还原 / 最小化 / 最大化；管理员权限的窗口也能切换；右键开始按钮 = Win+X 菜单
  - 高清图标（Dock、开始菜单、收纳盒共用一套）：按 Explorer 的方式取图标来源再按 256px 提取（不用系统渲染的缩略图，避免"框中小图标"）；开始菜单的 AppID / exe / steam:// 条目按目标程序或 .url 取图标；裁掉透明边后铺满；商店应用用安装包 Logo
- **时钟**：显示到秒。全屏游戏中按 Win 键，Dock 会和开始菜单一起临时出现，回到游戏后自动隐藏。
- **输入法指示**：托盘显示 中 / 英（或键盘语言如 EN），左键切换中英（Shift），右键打开输入法切换（Win+空格）。
- **系统托盘**：接管 `Shell_TrayWnd` 消息并转发给 Explorer（ManagedShell 同款做法）；左/右键转发给图标所属程序，弹出它自己的菜单；悬停高亮在图标间滑动、按下变暗；"^" 展开隐藏图标；网络/音量 → 快速设置；时钟 → 通知中心
- **开始菜单**：Liquid Glass 弹窗，布局同 Win11："已固定"（读取你 Windows 开始菜单的固定项，`Export-StartLayout`）↔ "所有应用"（`shell:AppsFolder`，含商店应用）；即时搜索（I 形指针、闪烁插入光标、聚焦 / 悬停样式，Ctrl+Backspace 清空）、平滑滚动（合成器动画 + 后台线程加载图标）、右键 = 系统原生菜单（固定到开始屏幕、打开文件位置、以管理员身份运行、卸载、属性）、电源菜单；Win 键单按打开（Win+组合键不受影响）
- **灵动岛**：与 Dock 同款液态玻璃（带随形状变化的柔和投影），形状由合成器动画驱动（带轻微回弹的变形）；收起时显示封面 + 随真实音量跳动的声波条（取封面主色）；悬停展开为封面色晕染的卡片：标题/歌手、可点击跳转的进度条、播放控制，点封面切到播放器；优先显示正在播放的媒体会话；音量变化提示（在灵动岛上滚动滚轮可调系统音量）；全屏时隐藏；其他应用（Discord、浏览器等）的通知会带提示音出现在灵动岛上，点击打开应用
- **YouTube Music**（菜单 "YouTube Music"，或灵动岛展开卡片上的音符按钮；按钮也可改为打开其他音乐软件）：灵动岛下方的圆角面板，内嵌 music.youtube.com（系统 WebView2，登录状态保存在 `%APPDATA%\MyDock\WebView2`）；打开时有系统窗口动画 + 从灵动岛滑出，收起时上滑淡出；不会因点别处消失，标题栏可拖动、带音量滑杆（滚轮也可调，音量会记住）和收起按钮（收起后继续播放），边缘可调整大小；照常显示在灵动岛上
- **音乐律动**：WASAPI 回环采集 + FFT 实时频谱（静音时空闲）；灵动岛声波条跟随真实频段、背景光晕随低音呼吸；桌面底部镜像频谱 + 倒影 + 低音光晕（菜单"桌面音乐律动"，被窗口挡住时自动暂停）
- **桌面收纳**（菜单开启）：桌面项目按类型自动分组到玻璃收纳盒（系统 / 应用 / 文件夹 / 文档 / 图片 / 媒体 / 压缩包 / 其他；"系统"盒固定包含此电脑、回收站，以及在 Windows 桌面图标设置里开启的用户文件 / 网络 / 控制面板），**不移动任何文件**，开启期间隐藏系统桌面图标；双击打开、右键系统菜单、拖动标题移动（自动吸附屏幕边距和其他卡片）、单击标题折叠、滚轮滚动，位置自动保存；桌面文件变化自动更新（不闪烁）。
- **桌面组件**（菜单开启）：时钟、日历、系统监控（CPU / 内存 / 所有本地磁盘，右键可勾选显示哪些盘），可拖动（同样吸附）；菜单"收纳盒、组件和律动放在"可选择屏幕（默认主屏幕）；卡片不会重叠：新卡片自动找空位，拖到别的卡片上松手会滑到空位；卡片带投影和悬停高亮，开关时淡入淡出。收纳盒和组件画在壁纸层上（Win+D 显示桌面时仍在），玻璃是背后壁纸（含视频）的实时模糊。
- **安全**：系统任务栏设置先备份；被强制结束时守护进程自动恢复

## 目录结构
- `src/app.rs`：宿主窗口、菜单、弹窗路由、Win 键钩子、消息循环
- `src/gfx.rs` / `src/comp.rs`：GPU 对象、合成层工具、共享 `Glass` 材质
- `src/bar/`：Dock（`panel.rs` 视觉与布局、`tasks.rs` 窗口与图标、`tray.rs` 托盘、`system.rs` 系统任务栏）
- `src/startmenu.rs`、`src/apps.rs`、`src/overflow.rs`、`src/popup.rs`：开始菜单与弹窗
- `src/island.rs`、`src/media.rs`、`src/notify.rs`：灵动岛（媒体读取在后台线程）与通知
- `src/bar/jumplist.rs`：任务右键的跳转列表；`src/shellmenu.rs`：系统原生右键菜单；`src/bar/ime.rs`：输入法指示
- `src/desk.rs`：桌面收纳与组件；`src/wallpaper/video.rs`：视频壁纸
- `src/audio.rs`：实时频谱；`src/viz.rs`：桌面律动；`src/musicpanel.rs`：YouTube Music 面板
- `src/wallpaper/`：壁纸（`web.rs` 网页壁纸）；`src/we.rs`、`src/we_scene.rs`、`src/walllib.rs`、`src/wallpreview.rs`：Wallpaper Engine 壁纸库
- `src/settings.rs` + `assets/settings.html`：设置窗口；`src/i18n.rs` + `assets/lang.json`：界面语言
- `src/autostart.rs`：开机自启与守护进程
- `assets/`：应用图标（`mydock.ico` 由 `make_icon.py` 生成，构建时嵌入 exe）

## 待做
- 收纳盒：拖动文件进出、手动建盒
- 更多组件（天气需要位置与网络服务，暂未做）
