# sandbox-mcp

轻量级 Rust MCP Server + CLI，基于 **Win32 私有隐藏桌面 (`CreateDesktopW` + `SetThreadDesktop`) + Job Object 全量 UI 限制**，让 AI Agent 在 Windows 11 家庭版（无需 Hyper-V `WindowsSandbox.exe`）中执行开发、编译、测试与真实 GUI 鼠标/键盘交互，**全程零弹窗、零抢焦点、零鼠标漂移、零剪贴板污染**。

## 为什么做它（来自真实踩坑沉淀）

1. **零桌面干扰的真实点击**：不调用 `SetCursorPos` / `SendInput` / `mouse_event` / `keybd_event` / `SetForegroundWindow` / `SwitchDesktop`。所有窗口枚举、控件扫描、截图与鼠标/键盘消息均在绑定到私有隐藏桌面 (`WinSta0\SandboxMcp_<id>`) 的独立 OS 线程上执行，通过 `PostMessageW` / `BM_CLICK` / `PrintWindow(PW_RENDERFULLCONTENT)` 驱动。
2. **修掉 PowerShell 空环境变量隐式回注**：显式提供 `use_win_fonts: bool` 与 `--no-win-fonts`，防止 `QT_QPA_FONTDIR` 被误回注为 `C:\Windows\Fonts`，确保回退宽字体测试真实生效。
3. **内置高 DPI 与目录隔离**：原生支持 `dpi_scale`（`QT_SCALE_FACTOR`）、`isolate_appdata` 以及独立 `tmp/`、`config/`、`models/`、`drop/`、`shots/` 目录隔离。
4. **零孤儿进程**：`CreateProcessW` 使用 `CREATE_SUSPENDED` 创建并在 `ResumeThread` 前立即加入 Job Object（`KILL_ON_JOB_CLOSE` + `DIE_ON_UNHANDLED_EXCEPTION`），销毁沙箱即刻回收整棵进程树。
5. **批量自治 + Set-of-Marks (SoM)**：`sandbox_scan_ui` 生成编号标签 `#1`/`#2` 与标注 PNG；`sandbox_batch` 单轮执行整串动作并在末尾统一截图，大幅节省上下文 Token。

## 14 个 MCP 工具

| 工具 | 作用 |
| --- | --- |
| `sandbox_status` | 查看引擎能力、活跃沙箱与零干扰保证 |
| `sandbox_create` | 创建隔离沙箱（`desktop` / `offscreen` / `console`，可选内存/进程上限、`use_win_fonts`、`dpi_scale`、`software_render`） |
| `sandbox_list` | 列出活跃沙箱、存活 PID 数与缓存 SoM 标签数 |
| `sandbox_destroy` | 终结 Job 内所有进程、关闭隐藏桌面，可选删除沙箱目录 |
| `sandbox_exec` | 在沙箱内同步执行构建/测试命令（带超时、双管道并发排空防死锁） |
| `sandbox_launch` | 将 GUI/后台进程直接启动到私有隐藏桌面，可选等待首窗出现 |
| `sandbox_windows` | 仅枚举沙箱隐藏桌面内的顶层窗口 |
| `sandbox_scan_ui` | 扫描子控件生成 SoM 编号标签并可选输出标注 PNG |
| `sandbox_screenshot` | `PrintWindow(PW_RENDERFULLCONTENT)` 截图（含**客户区**纯色/白屏检测 `client_is_uniform` / `client_content_variance_ratio`、`PrintWindow(0)`/`WM_PRINT`/`WM_PRINTCLIENT` 自动回退，以及硬件 OpenGL/WGL 共享内存镜像回退 `PrintWindow+GlMirror`；已移除会在隐藏桌面下泄漏宿主机真实桌面的 `BitBlt(GetDC)`），支持裁剪、降采样、SoM 标注与 inline `image` |
| `sandbox_mouse` | 窗口相对坐标或 `#tag` 的零干扰鼠标操作（`click`/`double_click`/`right_click`/`middle_click`/`drag`/`scroll`，支持 `post`/`auto`/`bm_click`） |
| `sandbox_keyboard` | 零干扰键盘输入（Unicode/中文 `type`、命名按键 `key`、组合键 `hotkey`） |
| `sandbox_batch` | 单次工具调用执行多步 UI 动作并在末尾统一截图（支持 `include_image: true` 直接回传 MCP `image` 块） |
| `sandbox_file_ops` | 严格限制在沙箱根目录内的 `list`/`read`/`read_image`/`write`/`delete`（防路径穿越与符号链接逃逸；`read` 自动识别 `png`/`jpg`/`webp`/`gif`/`bmp` 并以 MCP `image` 块返回，不再输出乱码） |
| `sandbox_process` | 查询 Job Object 进程列表与峰值内存，按成员校验终结指定 PID 或全杀 |

## CLI 用法

```powershell
# 启动 MCP stdio 服务（已注册到 mcp_config.json 后由宿主自动拉起）
sandbox-mcp.exe mcp

# 自检：创建隐藏桌面 + Win32 测试窗 + SoM 标注 + PostMessage/BM_CLICK + 中文输入 + 光标/焦点零漂移校验
sandbox-mcp.exe selftest

# 一次性沙箱执行命令
sandbox-mcp.exe run --mode offscreen --no-win-fonts --dpi 1.25 --software-render --cwd . -- pytest tests\test_ui_layout_audit.py -q
```

## 构建（离线）

```powershell
cargo build --release --offline
```

## 已知边界

- 经典 Win32 子控件支持完整的 `EnumChildWindows` SoM 编号标签；Qt6 / WebView2 等自绘（alien widget）窗口请结合 `sandbox_screenshot` + 窗口相对坐标 `(x, y)` 点击（已实测 Qt6 `QPushButton` 与 `QLineEdit` 中文输入均在隐藏桌面下正常生效）。
- 依赖 Windows Job Object UI 限制的沙箱内进程无法读写宿主机剪贴板；如需在隐藏桌面内使用 `Ctrl+V`，请改用 `sandbox_keyboard(action="type")` 直接输入文本。
- 硬件 OpenGL / `glow` / WebView2 窗口在非活动隐藏桌面下若截图出现纯白/纯色客户区（`client_is_uniform: true` / `is_uniform: true`），`sandbox_screenshot` 会自动回退尝试 `PrintWindow(0)` → `WM_PRINT` → `WM_PRINTCLIENT` → `GlMirror`。在 `sandbox_create` 中开启 `software_render: true`（或 CLI `--software-render`）后：
  1. 注入软件光栅化环境变量（`QT_OPENGL=software`、`QT_QUICK_BACKEND=software`、`QSG_RHI_BACKEND=software`、`QSG_RENDER_LOOP=basic`、`SDL_RENDER_DRIVER=software`、`LIBGL_ALWAYS_SOFTWARE=1`、`GALLIUM_DRIVER=llvmpipe` 及 WebView2 SwiftShader 参数）；
  2. 若同目录存在 `sandbox_gl_mirror.dll`（随 `cargo build --workspace --release --offline` 一并编译，仅 ~126 KB），在 `CreateProcessW` 挂起态自动注入，挂钩 `gdi32full.dll!SwapBuffers` 与 `opengl32.dll!wglSwapBuffers`，通过 `Local\SandboxMcpGl_<hwnd_hex>` seqlock 共享内存按需 `glReadPixels` 回读真实 OpenGL 帧并合成进 `PrintWindow` 客户区（支持 OpenGL 1.1–4.6 硬件 ICD，全程不干扰用户桌面/焦点/鼠标）。
  3. **安全修复**：移除了 `BitBlt(GetDC(hwnd))` 回退，彻底杜绝隐藏桌面下误读宿主机真实桌面像素的问题。
