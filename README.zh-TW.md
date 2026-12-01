# MyDock

[English](README.md) | [简体中文](README.zh-CN.md) | **繁體中文**

輕量的一體化 Windows 桌面美化工具（Rust + Win32 + DirectComposition / Windows.UI.Composition 自繪）。研究筆記見 [RESEARCH.md](RESEARCH.md)。

## 下載使用
1. 開啟 [Releases](https://github.com/tdjunwei/MyDock/releases)，下載最新的 `MyDock-vX.Y.Z-win-x64.zip`。
2. 解壓縮到任意資料夾，按兩下 `mydock.exe`。
3. 第一次執行如果出現 Windows SmartScreen「Windows 已保護您的電腦」：按「其他資訊」→「仍要執行」（exe 沒有付費程式碼簽章）。
4. 在 Dock 空白處按右鍵開啟 MyDock 選單，點「設定…」開啟設定視窗（工作列、動態島、桌布、桌面、語言），大部分選項也可以直接在選單裡切換；「開機自動啟動」由你自己決定是否開啟。
5. 結束：MyDock 選單 →「結束 MyDock」，系統工作列會自動還原。

系統需求：Windows 10/11 64 位元。內建 YouTube Music、設定視窗和網頁桌布需要 Microsoft Edge WebView2 執行階段（Windows 11 內建）。

## 從原始碼建置

```powershell
cargo build --release
.\target\release\mydock.exe
```
- 設定檔：`%APPDATA%\MyDock\config.json`

## 功能
- **設定視窗**：工作列與外觀 / 動態島 / 桌布 / 桌面 / 一般，和右鍵選單隨時同步（WebView2，只在開啟時佔用資源）。
- **介面語言**：English / 简体中文 / 繁體中文，預設跟隨 Windows 顯示語言（其他語言使用英文），可在設定 → 一般中切換，立即生效。翻譯表在 `assets/lang.json`。
- **Wallpaper Engine 桌布庫**：自動找到從 Steam 工作坊下載的 Wallpaper Engine 桌布；影片、網頁桌布直接動態播放（網頁桌布支援音訊律動 API），場景桌布擷取高畫質靜態圖；滑鼠停在卡片上會平滑預覽動態效果。副螢幕可選擇是否也播放動態桌布（關閉時顯示靜態畫面，節省 CPU 和記憶體）。
- **桌布**：圖片或影片（mp4 / mkv / webm / mov…），填滿並置中裁切，相容 Win11 24H2 新的桌面層級。影片以 Media Foundation 硬體解碼，交換鏈直接交給 DWM 合成（幾乎不佔 CPU），靜音循環播放；全螢幕程式在前景、所有螢幕都被最大化視窗蓋住、或使用電池時自動暫停。
- **Dock 工作列**（取代系統工作列，以 AppBar 保留空間；全螢幕 / 無邊框全螢幕程式在前景時，該螢幕的 Dock 和動態島自動隱藏）
  - Liquid Glass 材質：DWM 模糊背景 + 可調透明度 + 雙層高光邊 + 陰影；樣式可選液態玻璃 / 漸層（無邊框）/ 深色壓克力 / 模糊 / 全透明
  - macOS 式滑鼠停留放大（以游標為錨點，緩出動畫，可開關，`bar.magnify_scale` 調整倍數）；關閉放大時圖示仍有停留和按下回饋
  - 視窗狀態：開啟 = 圓點，前景 = 短橫線，最小化 = 圖示變淡
  - 右鍵工作 = Windows 同款跳躍清單（應用程式自己的分類、最近 / 常用、工作，附圖示）+ 應用程式名稱（新視窗；對它按右鍵 = 系統選單：釘選到開始、內容等）+ 關閉視窗；Shift+右鍵 = 還原 / 最小化 / 最大化；以系統管理員身分執行的視窗也能切換；右鍵開始按鈕 = Win+X 選單
  - 高畫質圖示（Dock、開始功能表、收納盒共用一套）：依 Explorer 的方式取得圖示來源再以 256px 擷取（不用系統繪製的縮圖，避免「框中小圖示」）；開始功能表的 AppID / exe / steam:// 項目依目標程式或 .url 取得圖示；裁掉透明邊後填滿；市集應用程式使用安裝套件 Logo
- **時鐘**：顯示到秒。全螢幕遊戲中按 Win 鍵，Dock 會和開始功能表一起暫時出現，回到遊戲後自動隱藏。
- **輸入法指示**：系統匣顯示 中 / 英（或鍵盤語言如 EN），左鍵切換中英（Shift），右鍵開啟輸入法切換（Win+空白鍵）。
- **系統匣**：接管 `Shell_TrayWnd` 訊息並轉送給 Explorer（與 ManagedShell 相同做法）；左 / 右鍵轉送給圖示所屬程式，彈出它自己的選單；停留醒目提示會在圖示間滑動、按下變暗；「^」展開隱藏的圖示；網路 / 音量 → 快速設定；時鐘 → 通知中心
- **開始功能表**：Liquid Glass 彈出視窗，版面同 Win11：「已釘選」（讀取你 Windows 開始功能表的釘選項目，`Export-StartLayout`）↔「所有應用程式」（`shell:AppsFolder`，含市集應用程式）；即時搜尋（I 形指標、閃爍插入點、焦點 / 停留樣式，Ctrl+Backspace 清除）、平滑捲動（合成器動畫 + 背景執行緒載入圖示）、右鍵 = 系統原生選單（釘選到開始、開啟檔案位置、以系統管理員身分執行、解除安裝、內容）、電源選單；單按 Win 鍵開啟（Win+組合鍵不受影響）
- **動態島**：與 Dock 同款液態玻璃（附隨形狀變化的柔和陰影），形狀由合成器動畫驅動（帶輕微回彈的變形）；收起時顯示封面 + 隨真實音量跳動的聲波條（取封面主色）；滑鼠停留時展開為封面色暈染的卡片：標題 / 歌手、可點選跳轉的進度列、播放控制，點封面切換到播放器；優先顯示正在播放的媒體工作階段；音量變化提示（在動態島上捲動滑鼠滾輪可調整系統音量）；全螢幕時隱藏；其他應用程式（Discord、瀏覽器等）的通知會帶提示音出現在動態島上，點選即開啟應用程式
- **YouTube Music**（選單「YouTube Music」，或動態島展開卡片上的音符按鈕；按鈕也可改為開啟其他音樂軟體）：動態島下方的圓角面板，內嵌 music.youtube.com（系統 WebView2，登入狀態保存在 `%APPDATA%\MyDock\WebView2`）；開啟時有系統視窗動畫 + 從動態島滑出，收起時向上滑出淡出；不會因點選其他地方而消失，標題列可拖曳、附音量滑桿（滾輪也可調整，音量會記住）和收起按鈕（收起後繼續播放），邊緣可調整大小；照常顯示在動態島上
- **音樂律動**：WASAPI 迴路擷取 + FFT 即時頻譜（靜音時閒置）；動態島聲波條跟隨真實頻段、背景光暈隨低音呼吸；桌面底部鏡像頻譜 + 倒影 + 低音光暈（選單「桌面音樂律動」，被視窗擋住時自動暫停）
- **桌面收納**（在選單中開啟）：桌面項目依類型自動分組到玻璃收納盒（系統 / 應用程式 / 資料夾 / 文件 / 圖片 / 媒體 / 壓縮檔 / 其他；「系統」盒固定包含本機、資源回收筒，以及在 Windows 桌面圖示設定中開啟的使用者檔案 / 網路 / 控制台），**不會移動任何檔案**，開啟期間隱藏系統桌面圖示；按兩下開啟、右鍵系統選單、拖曳標題移動（自動貼齊螢幕邊距和其他卡片）、單按標題摺疊、滾輪捲動，位置自動儲存；桌面檔案變更時自動更新（不閃爍）。
- **桌面小工具**（在選單中開啟）：時鐘、日曆、系統監控（CPU / 記憶體 / 所有本機磁碟，右鍵可勾選要顯示哪些磁碟），可拖曳（同樣會貼齊）；選單「收納盒、小工具和律動顯示在」可選擇螢幕（預設主螢幕）；卡片不會重疊：新卡片自動找空位，拖到其他卡片上放開會滑到空位；卡片附陰影和停留醒目提示，開關時淡入淡出。收納盒和小工具繪製在桌布層上（Win+D 顯示桌面時仍在），玻璃是背後桌布（含影片）的即時模糊。
- **安全**：系統工作列設定會先備份；被強制結束時由守護程序自動還原

## 目錄結構
- `src/app.rs`：主視窗、選單、彈出視窗路由、Win 鍵掛勾、訊息迴圈
- `src/gfx.rs` / `src/comp.rs`：GPU 物件、合成層工具、共用 `Glass` 材質
- `src/bar/`：Dock（`panel.rs` 外觀與版面、`tasks.rs` 視窗與圖示、`tray.rs` 系統匣、`system.rs` 系統工作列）
- `src/startmenu.rs`、`src/apps.rs`、`src/overflow.rs`、`src/popup.rs`：開始功能表與彈出視窗
- `src/island.rs`、`src/media.rs`、`src/notify.rs`：動態島（媒體讀取在背景執行緒）與通知
- `src/bar/jumplist.rs`：工作右鍵的跳躍清單；`src/shellmenu.rs`：系統原生右鍵選單；`src/bar/ime.rs`：輸入法指示
- `src/desk.rs`：桌面收納與小工具；`src/wallpaper/video.rs`：影片桌布
- `src/audio.rs`：即時頻譜；`src/viz.rs`：桌面律動；`src/musicpanel.rs`：YouTube Music 面板
- `src/wallpaper/`：桌布（`web.rs` 網頁桌布）；`src/we.rs`、`src/we_scene.rs`、`src/walllib.rs`、`src/wallpreview.rs`：Wallpaper Engine 桌布庫
- `src/settings.rs` + `assets/settings.html`：設定視窗；`src/i18n.rs` + `assets/lang.json`：介面語言
- `src/autostart.rs`：開機自動啟動與守護程序
- `assets/`：應用程式圖示（`mydock.ico` 由 `make_icon.py` 產生，建置時嵌入 exe）

## 待辦
- 收納盒：拖曳檔案進出、手動建立收納盒
- 更多小工具（天氣需要位置與網路服務，尚未實作）
