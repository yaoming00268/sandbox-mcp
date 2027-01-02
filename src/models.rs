use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    Desktop,
    Offscreen,
    Console,
}

impl Default for SandboxMode {
    fn default() -> Self {
        Self::Desktop
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityLevel {
    Idle,
    BelowNormal,
    Normal,
}

impl Default for PriorityLevel {
    fn default() -> Self {
        Self::BelowNormal
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSandboxRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub reuse_if_exists: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub root_dir: Option<String>,
    #[serde(default)]
    pub mode: SandboxMode,
    #[serde(default = "default_true")]
    pub ui_limits: bool,
    #[serde(default)]
    pub memory_limit_mb: Option<u64>,
    #[serde(default)]
    pub process_limit: Option<u32>,
    #[serde(default)]
    pub priority: PriorityLevel,
    /// Explicit control over QT_QPA_FONTDIR injection (avoids PowerShell empty-env silent re-injection).
    #[serde(default = "default_true")]
    pub use_win_fonts: bool,
    /// Optional QT_SCALE_FACTOR / DPI testing factor (e.g. 1.0, 1.25, 1.5).
    #[serde(default)]
    pub dpi_scale: Option<f64>,
    /// Redirect APPDATA and LOCALAPPDATA inside the sandbox root.
    #[serde(default)]
    pub isolate_appdata: bool,
    /// Inject software-rasterizer env hints (Mesa/Qt/WebView2 SwiftShader) so
    /// OpenGL/glow/WebView2 apps can render non-white frames on a hidden desktop.
    #[serde(default)]
    pub software_render: bool,
    /// Mute audio output of sandboxed processes on the user's desktop (WASAPI per-PID
    /// mute + WebView2/SDL env hints). Restores Windows mixer state on exit/destroy.
    #[serde(default = "default_true")]
    pub mute_audio: bool,
    #[serde(default = "default_cargo_jobs")]
    pub cargo_jobs: u32,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

fn default_true() -> bool {
    true
}

fn default_cargo_jobs() -> u32 {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxDirs {
    pub root: String,
    pub bin: String,
    pub tmp: String,
    pub config: String,
    pub models: String,
    pub drop: String,
    pub shots: String,
    pub appdata: String,
    pub localappdata: String,
}

impl SandboxDirs {
    pub fn from_root(root: &PathBuf) -> Self {
        Self {
            root: root.to_string_lossy().into_owned(),
            bin: root.join("bin").to_string_lossy().into_owned(),
            tmp: root.join("tmp").to_string_lossy().into_owned(),
            config: root.join("config").to_string_lossy().into_owned(),
            models: root.join("models").to_string_lossy().into_owned(),
            drop: root.join("drop").to_string_lossy().into_owned(),
            shots: root.join("shots").to_string_lossy().into_owned(),
            appdata: root.join("appdata").to_string_lossy().into_owned(),
            localappdata: root.join("localappdata").to_string_lossy().into_owned(),
        }
    }

    pub fn ensure_all(&self) -> std::io::Result<()> {
        for p in [
            &self.root,
            &self.bin,
            &self.tmp,
            &self.config,
            &self.models,
            &self.drop,
            &self.shots,
            &self.appdata,
            &self.localappdata,
        ] {
            std::fs::create_dir_all(p)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSummary {
    pub sandbox_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub mode: SandboxMode,
    pub desktop_name: Option<String>,
    pub ui_limits: bool,
    pub priority: PriorityLevel,
    pub use_win_fonts: bool,
    pub dpi_scale: Option<f64>,
    pub isolate_appdata: bool,
    pub software_render: bool,
    pub mute_audio: bool,
    pub cwd: Option<String>,
    pub dirs: SandboxDirs,
    pub created_at: String,
    pub last_used_at: String,
    pub active_pids: usize,
    pub window_count: usize,
    pub peak_memory_mb: f64,
    pub cached_tags: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RectInfo {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub class_name: String,
    pub rect: RectInfo,
    pub visible: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiElement {
    pub tag: usize,
    pub hwnd: u64,
    pub parent_hwnd: u64,
    pub class_name: String,
    pub text: String,
    pub role: String,
    /// Bounding rectangle relative to the scanned top-level window's origin.
    pub rect: RectInfo,
    /// Center point relative to the scanned top-level window's origin.
    pub center_x: i32,
    pub center_y: i32,
    pub visible: bool,
    pub enabled: bool,
    pub interactive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureResult {
    pub hwnd: u64,
    pub title: String,
    pub path: String,
    pub orig_width: u32,
    pub orig_height: u32,
    pub width: u32,
    pub height: u32,
    pub method: String,
    pub non_blank_ratio: f32,
    pub content_variance_ratio: f32,
    pub is_uniform: bool,
    pub client_content_variance_ratio: f32,
    pub client_is_uniform: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coord_space: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_rect: Option<RectInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_pos: Option<[i32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<WindowInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_base64: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanUiResult {
    pub hwnd: u64,
    pub title: String,
    pub window_rect: RectInfo,
    pub elements: Vec<UiElement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<CaptureResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStats {
    pub active_processes: u32,
    pub total_processes: u32,
    pub total_terminated_processes: u32,
    pub peak_process_memory_bytes: usize,
    pub peak_job_memory_bytes: usize,
    pub pids: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedTag {
    pub tag: usize,
    pub top_hwnd: u64,
    pub hwnd: u64,
    pub class_name: String,
    pub center_x: i32,
    pub center_y: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Rectangle specification for built-in region capture.
/// Accepts either `{ x, y, w, h }` or `{ x1, y1, x2, y2 }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CaptureRegion {
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub w: Option<i32>,
    #[serde(default)]
    pub h: Option<i32>,
    #[serde(default)]
    pub x1: Option<i32>,
    #[serde(default)]
    pub y1: Option<i32>,
    #[serde(default)]
    pub x2: Option<i32>,
    #[serde(default)]
    pub y2: Option<i32>,
}

impl CaptureRegion {
    pub fn from_crop(c: &CropRect) -> Self {
        Self {
            x: Some(c.x as i32),
            y: Some(c.y as i32),
            w: Some(c.w as i32),
            h: Some(c.h as i32),
            ..Default::default()
        }
    }

    /// Resolve to pixel `(x, y, w, h)` using `extent_w`/`extent_h` when `coord_space == "normalized_1000"`.
    pub fn to_rect_xywh(
        &self,
        extent_w: i32,
        extent_h: i32,
        coord_space: &str,
    ) -> anyhow::Result<RectInfo> {
        let is_norm = coord_space.eq_ignore_ascii_case("normalized_1000")
            || coord_space.eq_ignore_ascii_case("norm1000");
        let ew = extent_w.max(1) as i64;
        let eh = extent_h.max(1) as i64;
        let scale_x = |v: i32| -> i32 {
            if is_norm {
                ((v.clamp(0, 1000) as i64 * ew) / 1000) as i32
            } else {
                v
            }
        };
        let scale_y = |v: i32| -> i32 {
            if is_norm {
                ((v.clamp(0, 1000) as i64 * eh) / 1000) as i32
            } else {
                v
            }
        };

        if let (Some(rx1), Some(ry1), Some(rx2), Some(ry2)) = (self.x1, self.y1, self.x2, self.y2) {
            let ax = scale_x(rx1);
            let ay = scale_y(ry1);
            let bx = scale_x(rx2);
            let by = scale_y(ry2);
            let x = ax.min(bx);
            let y = ay.min(by);
            let w = (ax - bx).abs().max(1);
            let h = (ay - by).abs().max(1);
            return Ok(RectInfo { x, y, w, h });
        }

        if let (Some(rx), Some(ry), Some(rw), Some(rh)) = (self.x, self.y, self.w, self.h) {
            let x = scale_x(rx);
            let y = scale_y(ry);
            let w = scale_x(rw).max(1);
            let h = scale_y(rh).max(1);
            return Ok(RectInfo { x, y, w, h });
        }

        anyhow::bail!("region requires either (x, y, w, h) or (x1, y1, x2, y2)")
    }
}

/// Unified built-in screenshot request (`window`, `fullscreen`/`desktop`, `region`/`rect`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureRequest {
    #[serde(default = "default_capture_mode")]
    pub mode: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub title_contains: Option<String>,
    #[serde(default)]
    pub class_name: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub client_only: bool,
    #[serde(default)]
    pub fit_windows: Option<bool>,
    #[serde(default)]
    pub region: Option<CaptureRegion>,
    #[serde(default)]
    pub relative_to: Option<String>,
    #[serde(default = "default_coord_space")]
    pub coord_space: String,
    #[serde(default)]
    pub crop: Option<CropRect>,
    #[serde(default = "default_downscale")]
    pub downscale: f32,
    #[serde(default)]
    pub annotate: bool,
    #[serde(default)]
    pub grid: bool,
    #[serde(default)]
    pub grid_normalized: bool,
    #[serde(default)]
    pub show_cursor: bool,
    #[serde(default)]
    pub include_image: bool,
    #[serde(default)]
    pub save_path: Option<String>,
}

fn default_capture_mode() -> String {
    "window".to_string()
}

impl Default for CaptureRequest {
    fn default() -> Self {
        Self {
            mode: default_capture_mode(),
            hwnd: None,
            title_contains: None,
            class_name: None,
            pid: None,
            client_only: false,
            fit_windows: None,
            region: None,
            relative_to: None,
            coord_space: default_coord_space(),
            crop: None,
            downscale: default_downscale(),
            annotate: false,
            grid: false,
            grid_normalized: false,
            show_cursor: false,
            include_image: false,
            save_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MouseRequest {
    pub sandbox_id: String,
    pub action: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub tag: Option<usize>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub to_tag: Option<usize>,
    #[serde(default)]
    pub to_x: Option<i32>,
    #[serde(default)]
    pub to_y: Option<i32>,
    #[serde(default = "default_coord_space")]
    pub coord_space: String,
    #[serde(default)]
    pub button: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub clicks: Option<i32>,
    #[serde(default)]
    pub dwell_ms: Option<u64>,
    #[serde(default = "default_drag_steps")]
    pub steps: u32,
    #[serde(default)]
    pub delta: Option<i32>,
    /// "post" (default async PostMessageW), "auto", or "bm_click" (direct BM_CLICK for Win32 buttons).
    #[serde(default = "default_button_mode")]
    pub button_mode: String,
    #[serde(default)]
    pub modifiers: Vec<String>,
    #[serde(default = "default_post_delay")]
    pub post_delay_ms: u64,
}

fn default_coord_space() -> String {
    "pixel".to_string()
}

fn default_one_u32() -> u32 {
    1
}

fn default_drag_steps() -> u32 {
    8
}

fn default_button_mode() -> String {
    "post".to_string()
}

fn default_post_delay() -> u64 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyboardRequest {
    pub sandbox_id: String,
    pub action: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub tag: Option<usize>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub hotkey: Option<String>,
    #[serde(default = "default_one_u32")]
    pub repeat: u32,
    #[serde(default)]
    pub clear_first: bool,
    #[serde(default)]
    pub char_delay_ms: u64,
    #[serde(default = "default_post_delay")]
    pub post_delay_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowOpRequest {
    pub sandbox_id: String,
    pub op: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub title_contains: Option<String>,
    #[serde(default)]
    pub class_name: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub w: Option<i32>,
    #[serde(default)]
    pub h: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitRequest {
    pub sandbox_id: String,
    pub condition: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub title_contains: Option<String>,
    #[serde(default)]
    pub class_name: Option<String>,
    #[serde(default)]
    pub text_contains: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub gone: bool,
    #[serde(default = "default_wait_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_visual_threshold")]
    pub threshold: f32,
    #[serde(default = "default_stable_checks")]
    pub stable_checks: u32,
    #[serde(default)]
    pub include_image: bool,
    #[serde(default = "default_downscale")]
    pub downscale: f32,
}

fn default_wait_timeout() -> u64 {
    10_000
}

fn default_poll_interval() -> u64 {
    150
}

fn default_visual_threshold() -> f32 {
    0.01
}

fn default_stable_checks() -> u32 {
    3
}

fn default_downscale() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardRequest {
    pub sandbox_id: String,
    pub op: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub tag: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelTaskSpec {
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub sandbox_id: Option<String>,
    #[serde(default)]
    pub create: Option<CreateSandboxRequest>,
    pub cmd: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default = "default_parallel_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub destroy_after: Option<bool>,
}

fn default_parallel_timeout() -> u64 {
    120_000
}

fn default_max_output_bytes() -> usize {
    65_536
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelTaskResult {
    pub task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelExecResult {
    pub ok: bool,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub duration_ms: u64,
    pub results: Vec<ParallelTaskResult>,
}
