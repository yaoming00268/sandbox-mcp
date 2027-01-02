---
name: sandbox-mcp
description: Lightweight Rust Windows hidden-desktop & Job Object UI-isolated multi-sandbox & Computer Use MCP server + CLI daemon (`sandbox-mcp` v0.2.0). Use whenever running parallel isolated builds/tests across projects, launching desktop GUIs, capturing composite hidden-desktop screenshots, or performing zero-interference mouse/keyboard/window/clipboard Computer Use without disturbing the user's cursor, focus, or clipboard.
---

# `sandbox-mcp` Skill (v0.2.2)

Rust workspace binaries (`zero console popup`, offline-built):
- `G:\xiaogongjv\sandbox-mcp\target\release\sandbox-mcp.exe`
- `G:\xiaogongjv\sandbox-mcp\target\release\sandbox_gl_mirror.dll` (optional OpenGL/WGL framebuffer mirror loaded in `software_render: true` mode)

Repo: https://github.com/yaoming00268/sandbox-mcp
Release asset: `sandbox-mcp-v0.2.2-win64.zip`
MCP server name: `sandbox-mcp` (19 tools, registered in `~/.gemini/config/mcp_config.json`).

**Zero-interference guarantee**: Uses Win32 Job Objects (`KILL_ON_JOB_CLOSE` + UI restrictions), private hidden desktops (`CreateDesktopW` + `SetThreadDesktop`), and a real-time **WASAPI per-PID audio mute guard** (mutes all sandbox audio on host speakers by default; skips System Sounds / PID 0; restores original mixer state cleanly on process exit/destroy). NEVER calls `SetCursorPos`, `SendInput`, `mouse_event`, `keybd_event`, `SetForegroundWindow`, `SwitchDesktop`, `BitBlt(GetDC)`, or `OpenClipboard`.

## 19 MCP Tools

| Category | Tool | Purpose |
| --- | --- | --- |
| Lifecycle & Parallelism | `sandbox_status` | Engine health, active sandboxes, v0.2.0 capability flags |
| | `sandbox_create` | Create sandbox (`mode`: `desktop`\|`offscreen`\|`console`, `project`, `tags`, `reuse_if_exists`, `use_win_fonts`, `dpi_scale`, `software_render`, `mute_audio` default `true`, `isolate_appdata`, `memory_limit_mb`, `process_limit`, `cargo_jobs`, `env`) |
| | `sandbox_list` | List active sandboxes (filter by `project`, `tag`, `mode`) |
| | `sandbox_destroy` | Destroy by `sandbox_id`, `sandbox_ids[]`, `project`, or `all` (`remove_files`) |
| | `sandbox_exec` | Synchronous command inside Job Object with timeout & concurrent pipe draining |
| | `sandbox_parallel_exec` | Run `tasks[]` concurrently across isolated sandboxes (`max_concurrency`, `fail_fast`, auto-cleanup ephemeral sandboxes) |
| | `sandbox_launch` | Launch persistent GUI/daemon directly onto hidden desktop (`wait_for_window_ms`) |
| | `sandbox_process` | Job Object PID list, peak memory `stats`, member-checked `kill` / `kill_all` |
| Files | `sandbox_file_ops` | Sandbox-confined `list`/`read`/`read_image`/`write`/`delete` (`read` auto-returns MCP `image` blocks) |
| Computer Use | `sandbox_computer_use` | **Unified observe-act-observe loop** (single or multi-action `actions[]`, `coord_space`: `normalized_1000`\|`pixel`, `observe`: `screenshot`\|`scan_ui`\|`none`, `scope`, `grid`, `show_cursor`, `include_image`) |
| | `sandbox_windows` | Enumerate top-level windows inside the sandbox hidden desktop |
| | `sandbox_window` | Zero-interference window ops: `focus`/`move`/`resize`/`set_bounds`/`minimize`/`maximize`/`restore`/`close`/`info`/`find`/`read_text` |
| | `sandbox_scan_ui` | Parse child controls into Set-of-Marks tags (`#1`, `#2`...) + optional annotated PNG |
| | `sandbox_screenshot` | Built-in leak-free screenshot: `mode`=`window` (`client_only`) \| `fullscreen`/`desktop` (`fit_windows`) \| `region` (`xywh`/`x1y1x2y2`, `relative_to`: `screen`\|`window`, `coord_space`), plus `grid`/`grid_normalized`/`show_cursor`/`save_path`/`include_image` |
| | `sandbox_mouse` | `click`/`double_click`/`triple_click`/`right_click`/`middle_click`/`move`/`hover`/`down`/`up`/`drag`/`scroll`/`hscroll` (`#tag`, `pixel`, or `normalized_1000`, `button`, `direction`, `clicks`, `dwell_ms`) |
| | `sandbox_keyboard` | Full VK table + scan-code `lParam`: `type`/`key`/`key_down`/`key_up`/`hotkey` (`repeat`, `clear_first`, `char_delay_ms`) |
| | `sandbox_wait` | Smart wait: `window`/`ui`/`visual_change`/`idle`/`exit` |
| | `sandbox_clipboard` | Per-sandbox virtual clipboard: `get`/`set`/`clear`/`paste`/`copy_control` (never touches host clipboard) |
| | `sandbox_batch` | Multi-step UI batch (mouse, keyboard, `window_*`, `clipboard_*`, `wait`, `wait_for`, `scan_ui`, `screenshot`) |

## Sandbox Lookup & Environment Variables

- Lookup accepts `sandbox_id` (`sb_xxxxxxxx`), `project/name`, or unique `name`.
- Neutral env vars injected automatically (legacy `CHIERI_*` preserved):
  - `SANDBOX_MCP_ID`, `SANDBOX_MCP_NAME`, `SANDBOX_MCP_PROJECT`, `SANDBOX_MCP_ROOT`, `SANDBOX_MCP_BIN`, `SANDBOX_MCP_EXE`, `SANDBOX_MCP_TMP`, `SANDBOX_MCP_SHOTS`.
  - `<root>/bin/sandbox-capture.cmd` is prepended to sandbox `PATH` so in-sandbox scripts can call `sandbox-capture window|fullscreen|region --out ...` directly (never leaks host desktop pixels via `BitBlt`).

## Standard Workflows

1. **Parallel Multi-Project Testing**:
   - Call `sandbox_parallel_exec(tasks=[{create:{project:"proj-a",mode:"offscreen"},cmd:[...]}, {create:{project:"proj-b",mode:"offscreen"},cmd:[...]}], max_concurrency=4)`.
   - Ephemeral sandboxes are destroyed automatically when each task completes.
2. **Persistent Project Sandboxes**:
   - `sandbox_create(name="dev", project="my-app", mode="desktop", reuse_if_exists=true)`.
   - Destroy a single project later via `sandbox_destroy(project="my-app")`.
3. **Computer Use (Unified Observe-Act-Observe)**:
   - Launch GUI via `sandbox_launch(sandbox_id, cmd=[...], wait_for_window_ms=5000)`.
   - For classic Win32 UIs: `sandbox_scan_ui` once, then drive by `#tag` via `sandbox_batch` or `sandbox_computer_use`.
   - For Qt6/WebView2/Electron/OpenGL apps: call `sandbox_computer_use(sandbox_id, observe="screenshot", grid=true, grid_normalized=true, show_cursor=true, include_image=true)` and click using `coord_space="normalized_1000"`.
   - Use `sandbox_clipboard(op="set")` + `sandbox_clipboard(op="paste")` instead of host clipboard `Ctrl+V`.
   - Always finish with `sandbox_destroy(..., remove_files=true)`.

## References & Helper Script

- Computer Use patterns & gotchas: [references/computer-use-guide.md](references/computer-use-guide.md)
- Complete CLI & localhost daemon reference: [references/cli-reference.md](references/cli-reference.md)
- PowerShell helper wrapper: `scripts/sandbox.ps1`
