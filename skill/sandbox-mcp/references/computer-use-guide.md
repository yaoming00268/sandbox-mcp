# `sandbox-mcp` Computer Use Guide (v0.2.0)

All Computer Use operations execute strictly inside a private Windows hidden desktop (`WinSta0\SandboxMcp_<id>`) using `PostMessageW`, `SendMessageW`, `PrintWindow`, and `SetWindowPos(..., SWP_NOACTIVATE)`. The host user's cursor, foreground window, focus, and clipboard are never touched.

## 1. Unified Observe-Act-Observe (`sandbox_computer_use`)

Prefer `sandbox_computer_use` when driving visual apps (Qt6, WebView2, Electron, custom canvas, OpenGL) with a VLM:

```json
{
  "sandbox_id": "my-app/gui",
  "coord_space": "normalized_1000",
  "actions": [
    { "action": "click", "x": 500, "y": 320 },
    { "action": "type", "text": "hello world", "clear_first": true },
    { "action": "key", "key": "enter" }
  ],
  "observe": "screenshot",
  "scope": "window",
  "grid": true,
  "grid_normalized": true,
  "show_cursor": true,
  "downscale": 1.0,
  "include_image": true
}
```

- `coord_space: "normalized_1000"` maps `[0..1000]` onto the target window's width and height, making prompts resolution-independent.
- `scope: "desktop"` composites all visible non-minimized top-level windows on the hidden desktop in z-order (bottom-to-top) with optional grid and virtual cursor reticle.
- `observe: "scan_ui"` returns Set-of-Marks numbered controls (`#1`, `#2`, ...) plus an annotated PNG.
- `observe: "none"` skips observation when chaining actions before a `sandbox_wait`.

## 2. Mouse & Keyboard Primitives

- **`sandbox_mouse`**:
  - Actions: `click`, `double_click`, `triple_click`, `right_click`, `middle_click`, `move`, `hover` (`dwell_ms`), `down`, `up`, `drag` (`button`: `left`|`right`|`middle`, `steps`), `scroll`, `hscroll` (`direction`: `up`|`down`|`left`|`right`, `clicks`).
  - Omitting `x`/`y`/`tag` reuses the sandbox's last recorded virtual cursor position.
  - Use `button_mode: "bm_click"` (or `"auto"`) for classic Win32 `Button` controls.
- **`sandbox_keyboard`**:
  - Actions: `type`, `key`, `key_down`, `key_up`, `hotkey`.
  - Uses `MapVirtualKeyW` scan-code `lParam` with extended-key bits (arrows, Insert/Delete/Home/End/PageUp/PageDown, Win/Meta, RCtrl, RAlt) and keyup transition flags.
  - Full VK names: OEM punctuation (`-`, `=`, `[`, `]`, `\`, `;`, `'`, `,`, `.`, `/`, `` ` ``), `numpad0`–`numpad9`, `add`/`subtract`/`multiply`/`divide`/`decimal`, `insert`, `capslock`, `numlock`, `scrolllock`, `pause`, `printscreen`, `win`/`meta`/`super`, `apps`, `f1`–`f12`.
  - Supports `repeat` (1–200), `clear_first`, and `char_delay_ms` (0–200).

## 3. Window Management, Smart Waits & Virtual Clipboard

- **`sandbox_window`**: `focus` (z-order raise via `SWP_NOACTIVATE` + `WM_ACTIVATE`, never `SetForegroundWindow`), `move`, `resize`, `set_bounds`, `minimize`, `maximize`, `restore`, `close`, `info`, `find`, `read_text`.
- **`sandbox_wait`**:
  - `window`: wait for window matching `title_contains`/`class_name`/`pid` to appear (or `gone: true` to close).
  - `ui`: wait for child control matching `text_contains`/`role` (or `gone: true`).
  - `visual_change`: frame-diff against baseline until `diff_ratio >= threshold` (optional `include_image: true`).
  - `idle`: wait until `stable_checks` consecutive frames stay within `threshold`.
  - `exit`: wait for a specific `pid` (or all Job Object PIDs) to terminate.
- **`sandbox_clipboard`**: per-sandbox isolated string buffer supporting `get`, `set`, `clear`, `paste` (types into focused control/`tag`/`hwnd`), and `copy_control` (reads control text into the virtual clipboard).

## 4. Rendering & Token-Efficiency Tips

- **White/uniform GL client area**: Check `client_is_uniform` in capture output. Recreate the sandbox with `software_render: true` to enable Mesa/SwiftShader hints plus `sandbox_gl_mirror.dll` framebuffer readback.
- **BitBlt safety**: `BitBlt(GetDC(hwnd))` is intentionally removed so inactive hidden desktops never leak pixels from the real host desktop.
- **Token savings**: Use `downscale: 1.5` or `2.0` for layout checks, `include_image: false` when only the PNG path is needed, and batch multiple actions inside `sandbox_batch` or `sandbox_computer_use`.
