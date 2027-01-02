# sandbox-mcp (v0.2.2)

轻量级 Rust **MCP Server + 本地 TCP Daemon + 全功能 CLI**，基于 **Win32 私有隐藏桌面 (`CreateDesktopW` + `SetThreadDesktop`) + Job Object 全量 UI 限制 + WASAPI 按进程实时静音守卫 + 内置零泄漏三模式截图引擎**，让 AI Agent 在 Windows 11 家庭版（无需 Hyper-V `WindowsSandbox.exe`）中**并行运行多沙箱/多项目测试**并执行**完整零干扰 Computer Use**，**全程零弹窗、零抢焦点、零鼠标漂移、零宿主机剪贴板污染、默认静音不打扰宿主机音频、绝不泄漏宿主机桌面像素**。

- 仓库：https://github.com/yaoming00268/sandbox-mcp
- 发布包：`sandbox-mcp-v0.2.2-win64.zip`（含 `sandbox-mcp.exe`、`sandbox_gl_mirror.dll`、`install.ps1` 及完整 Skill 包）

## v0.2.2 内置截图工具（避免原生截图泄漏/白屏）

- **统一内置三模式截图**（MCP `sandbox_screenshot`、CLI `capture` / `screenshot`、沙箱内命令 **`sandbox-capture`**）：
  - **窗口截图 (`window`)**：支持 `hwnd`/`title_contains`/`class_name`/`pid` 筛选与 `client_only` 纯客户区裁剪；
  - **全屏截图 (`fullscreen` / `desktop`)**：在隐藏桌面按 Z 序合成所有可见窗口至完整 `(0, 0, screen_w, screen_h)` 画布（零窗口时也返回干净深色底板，可选 `fit_windows` 紧凑外框）；
  - **矩形截图 (`region` / `rect`)**：支持 `{x,y,w,h}` 与 `{x1,y1,x2,y2}`、`relative_to: "screen" | "window"` 及 `pixel` / `normalized_1000` 坐标，负边界（如 Win11 不可见边框）精确裁剪不偏移。
- **沙箱内直连**：自动在 `<root>/bin/sandbox-capture.cmd` 生成轻量垫片并置顶加入沙箱 `PATH`（导出 `SANDBOX_MCP_EXE`/`SANDBOX_MCP_BIN`），沙箱内脚本可直接调用 `sandbox-capture window|fullscreen|region --out ...`，全程走当前线程隐藏桌面 `PrintWindow` / `GlMirror`，不启动嵌套 Daemon，也不调用 `BitBlt(GetDC)`。

## v0.2.1 修复与核心特性

0. **沙箱音频默认静音（v0.2.1 新增修复）**：
   - 新增 OS 级 **WASAPI 按 PID 实时静音守卫**（[src/win32_audio.rs](src/win32_audio.rs)）：监听所有活跃渲染设备的 `IAudioSessionNotification::OnSessionCreated` 并配合启动突发巡检，自动将沙箱 Job Object 内所有进程（含子进程）的音频会话静音；
   - 跳过 `System Sounds` / PID 0，绝不影响宿主机系统音效与其它应用；进程退出或销毁沙箱时**自动还原原始 `mute` 状态与 `grouping param`**，不会在 Windows 音量合成器 `PolicyConfig\PropertyStore` 中永久留下静音记录；
   - 同时注入 `SANDBOX_MCP_MUTE_AUDIO=1`、`SDL_AUDIODRIVER=dummy`（未自定义时）以及 WebView2 `--mute-audio` 参数；
   - 如确需放开声音，可在 `sandbox_create` 中传入 `mute_audio: false` 或 CLI 传入 `--unmute-audio`。

1. **多沙箱并行与项目级隔离**：
   - `sandbox_create` 新增 `project`、`tags`、`reuse_if_exists`，按 `sandbox_id`、`project/name` 或唯一 `name` 寻址；
   - `sandbox_list` 支持按 `project`、`tag`、`mode` 过滤；`sandbox_destroy` 支持批量 `sandbox_ids`、按 `project` 或 `--all` 销毁；
   - 新增 **`sandbox_parallel_exec`**（CLI: `parallel-run`）：多线程并发在多个独立沙箱中执行任务，支持 `max_concurrency`、`fail_fast` 与临时沙箱自动回收；
   - MCP stdio 升级为并发线程分发（不再串行阻塞并行工具调用）；
   - 新增中性环境变量 `SANDBOX_MCP_ID` / `SANDBOX_MCP_NAME` / `SANDBOX_MCP_PROJECT` / `SANDBOX_MCP_ROOT` / `SANDBOX_MCP_TMP` / `SANDBOX_MCP_SHOTS`（保留原有 `CHIERI_*` 兼容）。
2. **完整零干扰 Computer Use（19 个 MCP 工具）**：
   - **统一观察-动作-观察闭环** `sandbox_computer_use`（支持单步/多步、`coord_space: "normalized_1000" | "pixel"`、`observe: "screenshot" | "scan_ui" | "none"`、坐标网格与虚拟光标准星）；
   - **隐藏桌面合成截图** `sandbox_screenshot(scope="desktop")`：按 Z 序合成所有可见顶层窗口，支持 `grid` / `grid_normalized` / `show_cursor` 与 OpenGL `GlMirror` 回退；
   - **增强鼠标与键盘**：支持 `triple_click`、`hover(dwell_ms)`、`hscroll`、`button`/`direction`/`clicks`、`normalized_1000` 坐标映射、完整 VK 键表（OEM 标点、导航键、小键盘、Win/Apps）+ `MapVirtualKeyW` 扫描码 `lParam`、`key_down`/`key_up`、`repeat`、`clear_first`、`char_delay_ms`；
   - **零干扰窗口管理** `sandbox_window`（`focus`/`move`/`resize`/`set_bounds`/`minimize`/`maximize`/`restore`/`close`/`info`/`find`/`read_text`，全程不调 `SetForegroundWindow`）；
   - **智能等待** `sandbox_wait`（`window`/`ui`/`visual_change`/`idle`/`exit`）；
   - **每沙箱隔离虚拟剪贴板** `sandbox_clipboard`（`get`/`set`/`clear`/`paste`/`copy_control`，零接触宿主机剪贴板）。
3. **持久化本地 TCP Daemon + 完整 CLI + 封装 Skill 包**：
   - 新增 `daemon [start|stop|status]`（监听 `127.0.0.1` + 随机令牌，状态文件位于 `%LOCALAPPDATA%\Temp\sandbox_mcp\daemon.json`），所有 CLI 子命令跨进程共享活跃沙箱；
   - `mcp --connect-daemon` 可让 MCP 客户端与 CLI 共享同一组沙箱；
   - 完整 Skill 包位于 `skill/sandbox-mcp/`，附 `install.ps1` 一键安装脚本。

## 19 个 MCP 工具

| 分类 | 工具 | 作用 |
| --- | --- | --- |
| 生命周期与并行 | `sandbox_status` | 引擎健康状态、活跃沙箱及零干扰标志 |
| | `sandbox_create` | 创建隔离沙箱（支持 `project`、`tags`、`reuse_if_exists`、`software_render`、`mute_audio` 默认 `true` 等） |
| | `sandbox_list` | 列出活跃沙箱（支持按 `project` / `tag` / `mode` 过滤） |
| | `sandbox_destroy` | 销毁单个、多个、整项目或全部沙箱 |
| | `sandbox_exec` | 同步执行命令（超时、双管道并发排空） |
| | `sandbox_parallel_exec` | 并发在多个独立沙箱中执行任务并自动清理临时沙箱 |
| | `sandbox_launch` | 将 GUI/后台进程启动到私有隐藏桌面 |
| | `sandbox_process` | 查询 Job Object PID 与峰值内存，按成员校验终结进程 |
| 文件 | `sandbox_file_ops` | 沙箱根目录内受限 `list`/`read`/`read_image`/`write`/`delete`（图片自动回传 MCP `image` 块） |
| Computer Use | `sandbox_computer_use` | 统一观察-动作-观察闭环（支持批量、`normalized_1000`、网格与光标准星） |
| | `sandbox_windows` | 枚举隐藏桌面内的顶层窗口 |
| | `sandbox_window` | 零干扰窗口管理（`focus`/`move`/`resize`/`set_bounds`/`minimize`/`maximize`/`restore`/`close`/`info`/`find`/`read_text`） |
| | `sandbox_scan_ui` | 扫描子控件生成 SoM 编号标签 `#1`/`#2` 与标注 PNG |
| | `sandbox_screenshot` | 内置三模式截图：`window`（支持 `client_only`）/ `fullscreen` / `region`（支持 `xywh`/`x1y1x2y2`、`screen`/`window`、网格、光标准星与 `GlMirror` 回退） |
| | `sandbox_mouse` | 零干扰鼠标（`click`/`double_click`/`triple_click`/`right_click`/`middle_click`/`move`/`hover`/`down`/`up`/`drag`/`scroll`/`hscroll`） |
| | `sandbox_keyboard` | 零干扰键盘（`type`/`key`/`key_down`/`key_up`/`hotkey`，完整 VK 与扫描码） |
| | `sandbox_wait` | 智能等待（`window`/`ui`/`visual_change`/`idle`/`exit`） |
| | `sandbox_clipboard` | 沙箱隔离虚拟剪贴板（`get`/`set`/`clear`/`paste`/`copy_control`） |
| | `sandbox_batch` | 单轮执行多步 UI/窗口/剪贴板/等待序列并可选末尾截图 |

## CLI 快速上手

```powershell
# 查看版本与帮助
sandbox-mcp.exe --version
sandbox-mcp.exe --help

# 自检：隐藏桌面 + 窗口管理 + 虚拟剪贴板 + 桌面合成截图 + 双项目并行隔离测试
sandbox-mcp.exe selftest

# 多项目并行测试（自动创建与销毁临时沙箱）
sandbox-mcp.exe parallel-run --max-concurrency 4 `
  --task "proj-alpha::cmd /c echo alpha_ok" `
  --task "proj-beta::cmd /c echo beta_ok"

# 持久 Daemon + 多沙箱隔离 + 完整 Computer Use
sandbox-mcp.exe daemon start
sandbox-mcp.exe create --name ui --project my-app --mode desktop --software-render
sandbox-mcp.exe launch my-app/ui --wait-window-ms 5000 -- myapp.exe
sandbox-mcp.exe screenshot my-app/ui --scope desktop --grid-norm --show-cursor --out desk.png
sandbox-mcp.exe computer-use my-app/ui --json '{"action":"click","x":500,"y":320}' --out obs.png
sandbox-mcp.exe destroy --all
sandbox-mcp.exe daemon stop
```

更多细节请参阅：
- [skill/sandbox-mcp/SKILL.md](skill/sandbox-mcp/SKILL.md)
- [skill/sandbox-mcp/references/computer-use-guide.md](skill/sandbox-mcp/references/computer-use-guide.md)
- [skill/sandbox-mcp/references/cli-reference.md](skill/sandbox-mcp/references/cli-reference.md)

## 安装 Skill 与离线构建

```powershell
# 一键安装 Skill 并注册 MCP（可选 -ConnectDaemon 共享 CLI 沙箱）
.\install.ps1 -RegisterMcp

# 离线构建工作区（含 sandbox-mcp.exe 与 sandbox_gl_mirror.dll）
cargo build --workspace --release --offline
cargo test --workspace --offline
```

> 若在 Visual Studio 2026 环境下提示 `linker link.exe not found`，先调用 `vcvars64.bat`：
> ```powershell
> $bat = 'C:\Program Files\Microsoft Visual Studio\18\Community\VC\Auxiliary\Build\vcvars64.bat'
> cmd /c "call `"$bat`" >nul && cargo build --workspace --release --offline"
> ```

## 安全与已知边界

- 已彻底移除会在隐藏桌面下误读宿主机像素的 `BitBlt(GetDC(hwnd))` 回退；
- 默认开启 `mute_audio: true`（WASAPI 按 PID 实时静音 + WebView2/SDL 提示，退出时还原音量合成器状态）；如需有声测试请显式传 `mute_audio: false` 或 `--unmute-audio`；
- Job Object UI 限制阻止沙箱内进程访问宿主机剪贴板，请使用 `sandbox_clipboard` 或 `sandbox_keyboard(action="type")`；
- 硬件 OpenGL / `glow` / WebView2 窗口若在隐藏桌面出现纯白客户区，请创建沙箱时启用 `software_render: true`（或 `--software-render`），自动启用 Mesa/SwiftShader 与同目录 `sandbox_gl_mirror.dll`。
