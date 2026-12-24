use super::activate::{self, FocusError};
use super::catalog::{self, ScanError};
use super::launch::{fresh_focused_window, submitted_window, verified_background_window};
use super::process::Process;
use super::resolve::{self, Executable};
use super::{contains, rect, thread_and_pid, visible, Target, WindowKey, STALE};
use crate::input;
use aerodesk_protocol::{
    is_hard_forbidden_process_name, normalize_executable_name, ActionEffect, ActionPhase,
    ErrorCode, Evidence, LaunchAppResult, MouseButton, NextHint, ShellTrayItem,
    StepExecutionOutcome, TrayArea, WindowSummary,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use windows::core::{BOOL, BSTR, GUID, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTreeWalker, UIA_ButtonControlTypeId, UIA_InvokePatternId,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowW, GetAncestor, GetClassLongW, GetClassNameW,
    GetForegroundWindow, GetWindowLongW, GetWindowTextW, IsIconic, IsWindowVisible,
    WindowFromPoint, GA_ROOT, GCW_ATOM, GWL_STYLE, WS_CAPTION, WS_THICKFRAME,
};

const SHELL_UIA_TIMEOUT: Duration = Duration::from_millis(900);
const WAKE_POLL_TIMEOUT: Duration = Duration::from_millis(1_500);
const MENU_APPEAR_TIMEOUT: Duration = Duration::from_millis(900);
const OVERFLOW_OPEN_TIMEOUT: Duration = Duration::from_millis(400);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_ITEMS_PER_AREA: usize = 24;
const MAX_MENU_DEPTH: usize = 16;
const MAX_MENU_NODES: usize = 160;
const MAX_LABEL_CHARS: usize = 64;
const PROBE_NOTIFY_UID_MAX: u32 = 16;

#[repr(C)]
struct NotifyIconIdentifier {
    cb_size: u32,
    hwnd: HWND,
    uid: u32,
    guid_item: GUID,
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconGetRect(
        identifier: *const NotifyIconIdentifier,
        icon_location: *mut RECT,
    ) -> i32;
}

struct PhysicalDpiGuard(Option<DPI_AWARENESS_CONTEXT>);

impl PhysicalDpiGuard {
    fn enter() -> Self {
        let prev =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self((!prev.0.is_null()).then_some(prev))
    }
}

impl Drop for PhysicalDpiGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.0.take() {
            unsafe {
                let _ = SetThreadDpiAwarenessContext(prev);
            }
        }
    }
}

fn probe_notify_icon_rect(hwnd: HWND, uid: u32) -> Option<[i32; 4]> {
    let ident = NotifyIconIdentifier {
        cb_size: std::mem::size_of::<NotifyIconIdentifier>() as u32,
        hwnd,
        uid,
        guid_item: GUID::zeroed(),
    };
    let mut r = RECT::default();
    let hr = unsafe { Shell_NotifyIconGetRect(&ident, &mut r) };
    (hr == 0).then(|| rect_to_bounds(r)).flatten()
}

fn is_tray_host_class(cls: &str) -> bool {
    let lower = cls.to_ascii_lowercase();
    cls == "Electron_NotifyIconHostWindow"
        || lower.contains("notifyicon")
        || lower.contains("trayicon")
        || lower.contains("tray_icon")
}

const GATE_PENDING: u8 = 0;
const GATE_CANCELLED: u8 = 1;
const GATE_COMMITTED: u8 = 2;

/// Single-use revocable gate guaranteeing a timed-out or user-cancelled MTA worker thread
/// can NEVER emit a late `Invoke()` call, and accurately reporting when `Invoke()` had already started.
#[derive(Clone)]
pub(super) struct InvokeGate(Arc<AtomicU8>);

impl InvokeGate {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicU8::new(GATE_PENDING)))
    }

    /// Called by worker immediately before `inv.Invoke()`. Returns `true` iff execution is authorized.
    pub(super) fn try_commit(&self) -> bool {
        self.0
            .compare_exchange(
                GATE_PENDING,
                GATE_COMMITTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Called by caller on timeout or user takeover. Returns `true` iff cancelled BEFORE `Invoke()`,
    /// or `false` if worker had already committed to calling `Invoke()`.
    pub(super) fn cancel(&self) -> bool {
        self.0
            .compare_exchange(
                GATE_PENDING,
                GATE_CANCELLED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == GATE_CANCELLED
    }

    fn is_committed(&self) -> bool {
        self.0.load(Ordering::SeqCst) == GATE_COMMITTED
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InvokeResult {
    Succeeded,
    /// Stopped or rejected strictly BEFORE `inv.Invoke()` was ever called (guaranteed 0 side effects).
    NotSubmitted(String),
    /// Cancelled before `Invoke()` due to user takeover / disconnect.
    CancelledBeforeInvoke,
    /// `inv.Invoke()` was entered (or timed out after commit): outcome is UNKNOWN and MUST NOT be retried.
    SubmittedUnknown(String),
    /// User takeover occurred after `inv.Invoke()` had already been entered.
    CancelledAfterInvoke,
}

#[derive(Clone)]
struct VerifiedNotifyIcon {
    hwnd: usize,
    pid: u32,
    uid: u32,
    bounds: [i32; 4],
}

#[derive(Clone)]
struct RawShellButton {
    area: TrayArea,
    toolbar_hwnd: usize,
    index: usize,
    name: String,
    name_hash: String,
    bounds: [i32; 4],
    chevron_hwnd: Option<usize>,
    chevron_bounds: Option<[i32; 4]>,
    /// OS-verified `(group_idx, notify_hwnd, notify_pid, uid)` obtained via `Shell_NotifyIconGetRect`.
    verified_owner: Option<(usize, usize, u32, u32)>,
}

#[derive(Clone)]
struct HiddenWindowCandidate {
    hwnd: usize,
    key: WindowKey,
    score: i64,
}

struct RunningAppGroup {
    app: String,
    image_path: PathBuf,
    stem: String,
    primary_pid: u32,
    titles: Vec<String>,
    visible_brands: HashSet<String>,
    best_hidden: Option<HiddenWindowCandidate>,
    has_tray_host: bool,
    has_titled_window: bool,
    has_visible_window: bool,
    verified_notify_icons: Vec<VerifiedNotifyIcon>,
}

pub(super) struct ResolvedTrayTarget {
    pub(super) item: ShellTrayItem,
    pub(super) pid: u32,
    pub(super) app: String,
    pub(super) image_path: PathBuf,
    pub(super) hidden_hwnd: u64,
    toolbar_hwnd: usize,
    name_hash: String,
    chevron_hwnd: Option<usize>,
    overflow_hwnd: Option<usize>,
    verified_notify: Option<(usize, u32, u32)>,
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn find_window_by_class(class_name: &str) -> Option<HWND> {
    let wide = wide_null(class_name);
    let hwnd = unsafe { FindWindowW(PCWSTR::from_raw(wide.as_ptr()), PCWSTR::null()) }.ok()?;
    (!hwnd.is_invalid()).then_some(hwnd)
}

fn class_name_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..len])
}

fn window_text_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..len])
}

unsafe extern "system" fn collect_hwnds(handle: HWND, data: LPARAM) -> BOOL {
    unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(handle);
    true.into()
}

fn enum_child_windows(parent: HWND) -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(collect_hwnds),
            LPARAM(&mut out as *mut Vec<HWND> as isize),
        );
    }
    out
}

fn enum_top_windows() -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect_hwnds),
            LPARAM(&mut out as *mut Vec<HWND> as isize),
        );
    }
    out
}

fn rect_to_bounds(r: RECT) -> Option<[i32; 4]> {
    let w = r.right.checked_sub(r.left)?;
    let h = r.bottom.checked_sub(r.top)?;
    (w > 0 && h > 0).then_some([r.left, r.top, w, h])
}

fn first_line_label(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut out = String::new();
    for (idx, ch) in line.chars().enumerate() {
        if idx >= MAX_LABEL_CHARS {
            break;
        }
        out.push(ch);
    }
    out
}

fn short_name_hash(name: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for byte in name.to_lowercase().as_bytes() {
        h ^= u64::from(*byte);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h ^ (h >> 32)) as u32)
}

fn area_tag(area: TrayArea) -> &'static str {
    match area {
        TrayArea::Tray => "user",
        TrayArea::TrayOverflow => "overflow",
        TrayArea::Taskbar => "taskbar",
    }
}

fn make_tray_item_id(area: TrayArea, index: usize, name_hash: &str) -> String {
    format!("tray:{}:{index}:{name_hash}", area_tag(area))
}

fn parse_tray_item_id(id: &str) -> Option<(TrayArea, usize, &str)> {
    let rest = id.strip_prefix("tray:")?;
    let mut parts = rest.split(':');
    let area = match parts.next()? {
        "user" => TrayArea::Tray,
        "overflow" => TrayArea::TrayOverflow,
        "taskbar" => TrayArea::Taskbar,
        _ => return None,
    };
    let index = parts.next()?.parse::<usize>().ok()?;
    let hash = parts.next()?;
    if hash.len() != 8 || !hash.chars().all(|c| c.is_ascii_hexdigit()) || parts.next().is_some() {
        return None;
    }
    Some((area, index, hash))
}

pub(crate) fn is_tray_id(id: &str) -> bool {
    id.starts_with("tray:")
}

fn is_shell_class(cls: &str) -> bool {
    matches!(
        cls,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "Progman"
            | "WorkerW"
    )
}

fn split_brand_segments(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for chunk in text.split(['·', '•', '|', '—', '–']) {
        for sub in chunk.split(" - ") {
            let norm = sub.trim().to_lowercase();
            if norm.chars().count() >= 2 && !parts.contains(&norm) {
                parts.push(norm);
            }
        }
    }
    parts
}

/// Strict leading-name or bilingual brand-segment match only:
/// - Exact match of `stem` (e.g. `"QQ"`, `"OneDrive"`, `"ChatGPT"`) or exact live window title;
/// - Standard Windows tray delimiter prefix `"<stem>:"`, `"<stem>："`, `"<stem> -"`, `"<stem> ·"`, `"<stem> |"`
///   (never loose space-suffix like `"App Helper"`);
/// - Exact unordered bilingual segment set match against a live window title (e.g. `"DemoApp · 示例应用"` ↔ `"示例应用 · DemoApp"`),
///   or an exact full segment of a multi-segment live window title (protected by strict outer bidirectional uniqueness).
fn label_strictly_matches_group(label: &str, group: &RunningAppGroup) -> bool {
    let lower = label.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if group.stem.len() >= 2 {
        if lower == group.stem {
            return true;
        }
        if let Some(rest) = lower.strip_prefix(&group.stem) {
            if rest.starts_with(':')
                || rest.starts_with('：')
                || rest.starts_with(" -")
                || rest.starts_with('-')
                || rest.starts_with(" —")
                || rest.starts_with(" ·")
                || rest.starts_with('·')
                || rest.starts_with(" •")
                || rest.starts_with(" |")
                || rest.starts_with('|')
                || rest.starts_with('(')
                || rest.starts_with('（')
            {
                return true;
            }
        }
    }
    let label_segs = split_brand_segments(&lower);
    group.titles.iter().any(|t| {
        let tl = t.trim().to_lowercase();
        if tl.len() < 2 {
            return false;
        }
        if lower == tl {
            return true;
        }
        let title_segs = split_brand_segments(&tl);
        if title_segs.len() >= 2 {
            // Exact unordered bilingual segment match (e.g. "App · 应用" <-> "应用 · App")
            if label_segs.len() == title_segs.len()
                && label_segs.iter().all(|s| title_segs.contains(s))
            {
                return true;
            }
            // Single-segment tray tooltip matching one complete brand segment of the titled window
            if label_segs.len() == 1 && title_segs.iter().any(|s| s == &lower) {
                return true;
            }
        }
        false
    })
}

fn window_brand(title: &str) -> Option<String> {
    let tail = title.rsplit(['–', '—']).next()?.rsplit(" - ").next()?.trim();
    (tail.chars().count() >= 2 && !tail.ends_with('…') && !tail.ends_with("..."))
        .then(|| tail.to_lowercase())
}

fn taskbar_brand(label: &str) -> Option<String> {
    let (brand, suffix) = label.trim().rsplit_once(" - ")?;
    let suffix = suffix.trim().to_ascii_lowercase();
    let (count, unit) = suffix.split_at(suffix.find(|ch: char| !ch.is_ascii_digit())?);
    if count != "1" || !matches!(unit.trim(), "个运行窗口" | "个正在运行的窗口" | "running window" | "running windows") {
        return None;
    }
    let name = brand.trim().to_lowercase();
    (name.chars().count() >= 2).then_some(name)
}

fn binding_bucket(area: TrayArea) -> u8 {
    match area {
        // Tray and TrayOverflow are the same notification-icon namespace (duplicates across them must never guess).
        TrayArea::Tray | TrayArea::TrayOverflow => 0,
        // Taskbar buttons live in a distinct shell area and must not cancel out a unique tray icon when include_tray=true.
        TrayArea::Taskbar => 1,
    }
}

fn preferred_group_label(group: &RunningAppGroup) -> String {
    if let Some(exact) = group
        .titles
        .iter()
        .find(|t| t.trim().eq_ignore_ascii_case(&group.stem))
    {
        return first_line_label(exact);
    }
    let stem_display = group
        .app
        .strip_suffix(".exe")
        .or_else(|| group.app.strip_suffix(".EXE"))
        .unwrap_or(&group.app);
    first_line_label(stem_display)
}

fn notify_owner_hash(group: &RunningAppGroup, uid: u32) -> String {
    short_name_hash(&format!(
        "notify:{}:{uid}",
        group.image_path.to_string_lossy().to_lowercase()
    ))
}

/// Attaches OS-verified ownership from `Shell_NotifyIconGetRect` onto raw tray buttons by exact physical
/// pixel rect, enabling reliable identification even when modern apps (e.g. QQ NT) clear `szTip` to `""`
/// or coexist with headless background instances of the same executable basename.
/// Skips rects equal to `chevron_bounds` (collapsed overflow icons report the chevron rect) and drops
/// any remaining unnamed unverified buttons.
fn enrich_buttons_with_verified_notify_icons(
    buttons: &mut Vec<RawShellButton>,
    groups: &[RunningAppGroup],
    chevron_bounds: Option<[i32; 4]>,
) {
    let mut rect_owners: HashMap<[i32; 4], Vec<(usize, usize, u32, u32)>> = HashMap::new();
    for (group_idx, group) in groups.iter().enumerate() {
        for icon in &group.verified_notify_icons {
            if chevron_bounds == Some(icon.bounds) {
                continue;
            }
            rect_owners
                .entry(icon.bounds)
                .or_default()
                .push((group_idx, icon.hwnd, icon.pid, icon.uid));
        }
    }

    for btn in buttons.iter_mut() {
        if !matches!(btn.area, TrayArea::Tray | TrayArea::TrayOverflow) {
            continue;
        }
        if let Some(owners) = rect_owners.get(&btn.bounds) {
            if let [(group_idx, hwnd, pid, uid)] = owners.as_slice() {
                let group = &groups[*group_idx];
                btn.verified_owner = Some((*group_idx, *hwnd, *pid, *uid));
                if btn.name.is_empty() {
                    btn.name = preferred_group_label(group);
                }
                // Deterministic tooltip-invariant hash bound to the OS-verified image + uID.
                btn.name_hash = notify_owner_hash(group, *uid);
            }
        }
    }

    buttons.retain(|btn| !btn.name.is_empty() || b_has_owner(btn));
}

fn b_has_owner(btn: &RawShellButton) -> bool {
    btn.verified_owner.is_some()
}

/// Disambiguates multiple same-basename running app groups (e.g. desktop QQNT alongside headless QQWork)
/// without ever guessing between two real desktop instances.
fn disambiguate_matched_groups(
    area: TrayArea,
    matched: &[usize],
    groups: &[RunningAppGroup],
) -> Option<usize> {
    match area {
        TrayArea::Tray | TrayArea::TrayOverflow => {
            let tray_hosts: Vec<usize> = matched
                .iter()
                .copied()
                .filter(|&i| groups[i].has_tray_host)
                .collect();
            if let [only] = tray_hosts.as_slice() {
                return Some(*only);
            }
            if tray_hosts.len() > 1 {
                return None;
            }
            // Non-Electron apps without a dedicated NotifyIcon host class: bind only if exactly one
            // candidate has a titled main window while all other colliding groups are headless.
            let titled: Vec<usize> = matched
                .iter()
                .copied()
                .filter(|&i| groups[i].has_titled_window)
                .collect();
            let all_others_headless = matched
                .iter()
                .copied()
                .filter(|i| !titled.contains(i))
                .all(|i| !groups[i].has_titled_window && !groups[i].has_visible_window);
            if titled.len() == 1 && all_others_headless {
                return Some(titled[0]);
            }
            None
        }
        TrayArea::Taskbar => {
            let visible_apps: Vec<usize> = matched
                .iter()
                .copied()
                .filter(|&i| groups[i].has_visible_window)
                .collect();
            match visible_apps.as_slice() {
                [only] => Some(*only),
                _ => None,
            }
        }
    }
}

/// Computes strictly bidirectional unique bindings between raw shell buttons and live non-Explorer apps:
/// 1) OS-verified exact rect ownership from `Shell_NotifyIconGetRect` binds directly;
/// 2) Otherwise a button binds only if it strictly matches a single running app image (or uniquely
///    disambiguates a real tray/visible desktop app from headless same-name background services);
/// 3) Within the same shell bucket (`Tray | TrayOverflow` vs `Taskbar`), a running app binds only if
///    EXACTLY ONE button matches it (duplicate tray icons remain unbound, while a pinned taskbar button
///    and a tray icon for the same app do not cancel each other out);
/// 4) Duplicate same-hash buttons in the same area NEVER auto-bind.
fn compute_unique_app_bindings(
    buttons: &[RawShellButton],
    groups: &[RunningAppGroup],
) -> Vec<Option<usize>> {
    let mut area_hash_counts: HashMap<(u8, &str), usize> = HashMap::new();
    for btn in buttons {
        let tag = match btn.area {
            TrayArea::Tray => 0u8,
            TrayArea::TrayOverflow => 1u8,
            TrayArea::Taskbar => 2u8,
        };
        *area_hash_counts
            .entry((tag, btn.name_hash.as_str()))
            .or_insert(0) += 1;
    }

    let mut per_button: Vec<Option<usize>> = Vec::with_capacity(buttons.len());
    let mut app_bucket_hit_counts: HashMap<(u8, usize), usize> = HashMap::new();

    for btn in buttons {
        let tag = match btn.area {
            TrayArea::Tray => 0u8,
            TrayArea::TrayOverflow => 1u8,
            TrayArea::Taskbar => 2u8,
        };
        // OS-verified NotifyIcon rect ownership (`Shell_NotifyIconGetRect`) takes precedence over
        // raw same-hash tooltip counts so a stale/ghost duplicate icon never disqualifies a live app's
        // OS-verified icon. If the same app genuinely owns >=2 verified icons in the same bucket,
        // the bucket uniqueness pass below still drops both conservatively.
        if let Some((group_idx, _, _, _)) = btn.verified_owner {
            if group_idx < groups.len() {
                *app_bucket_hit_counts
                    .entry((binding_bucket(btn.area), group_idx))
                    .or_insert(0) += 1;
                per_button.push(Some(group_idx));
                continue;
            }
        }
        if area_hash_counts
            .get(&(tag, btn.name_hash.as_str()))
            .copied()
            .unwrap_or(0)
            != 1
        {
            per_button.push(None);
            continue;
        }
        let brand = (btn.area == TrayArea::Taskbar)
            .then(|| taskbar_brand(&btn.name))
            .flatten();
        let matched_indices: Vec<usize> = groups
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                let live_brand = brand.as_ref().is_some_and(|name| {
                    group.has_visible_window && group.visible_brands.contains(name)
                });
                (live_brand || label_strictly_matches_group(&btn.name, group)).then_some(index)
            })
            .collect();
        let chosen = match matched_indices.as_slice() {
            [only] => Some(*only),
            many if many.len() > 1 => disambiguate_matched_groups(btn.area, many, groups),
            _ => None,
        };
        if let Some(only) = chosen {
            *app_bucket_hit_counts
                .entry((binding_bucket(btn.area), only))
                .or_insert(0) += 1;
            per_button.push(Some(only));
        } else {
            per_button.push(None);
        }
    }

    // Drop any app matched by >= 2 buttons within the same shell bucket so we never guess between duplicate icons.
    for (btn, slot) in buttons.iter().zip(per_button.iter_mut()) {
        if let Some(group_idx) = *slot {
            if app_bucket_hit_counts
                .get(&(binding_bucket(btn.area), group_idx))
                .copied()
                .unwrap_or(0)
                != 1
            {
                *slot = None;
            }
        }
    }
    per_button
}

/// Safely finds a unique button by `(area, name_hash)` without EVER falling back to index ordering on duplicates
/// and without panicking on zero matches.
fn find_unique_button_by_hash<'a>(
    buttons: &'a [RawShellButton],
    want_area: TrayArea,
    want_hash: &str,
) -> Option<&'a RawShellButton> {
    let matches: Vec<&RawShellButton> = buttons
        .iter()
        .filter(|b| b.area == want_area && b.name_hash == want_hash)
        .collect();
    match matches.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

fn enumerate_running_apps(allowed: &impl Fn() -> bool) -> Result<Vec<RunningAppGroup>, ScanError> {
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let _dpi = PhysicalDpiGuard::enter();
    let hwnds = enum_top_windows();
    if !allowed() {
        return Err(ScanError::Stopped);
    }

    let mut pid_cache: BTreeMap<u32, Option<Process>> = BTreeMap::new();
    let mut groups: BTreeMap<String, RunningAppGroup> = BTreeMap::new();

    for hwnd in hwnds {
        if !allowed() {
            return Err(ScanError::Stopped);
        }
        if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
            continue;
        }
        let cls = class_name_of(hwnd);
        if is_shell_class(&cls) {
            continue;
        }
        let (thread_id, pid) = thread_and_pid(hwnd);
        if pid == 0 || thread_id == 0 {
            continue;
        }

        let proc_entry = pid_cache.entry(pid).or_insert_with(|| Process::open(pid).ok());
        let Some(process) = proc_entry.as_ref() else {
            continue;
        };
        if process.app.eq_ignore_ascii_case("explorer.exe")
            || is_hard_forbidden_process_name(&process.app)
        {
            continue;
        }

        let norm_app = normalize_executable_name(&process.app);
        let stem = norm_app
            .strip_suffix(".exe")
            .unwrap_or(&norm_app)
            .to_string();
        let group_key = process.path.to_string_lossy().to_lowercase();
        let title = window_text_of(hwnd).trim().to_string();
        let is_vis = visible(hwnd);
        let bounds_opt = rect(hwnd);
        let class_atom = unsafe { GetClassLongW(hwnd, GCW_ATOM) };
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;

        let group = groups.entry(group_key).or_insert_with(|| RunningAppGroup {
            app: process.app.clone(),
            image_path: process.path.clone(),
            stem: stem.clone(),
            primary_pid: pid,
            titles: Vec::new(),
            visible_brands: HashSet::new(),
            best_hidden: None,
            has_tray_host: false,
            has_titled_window: false,
            has_visible_window: false,
            verified_notify_icons: Vec::new(),
        });

        let has_frame = style & (WS_CAPTION.0 | WS_THICKFRAME.0) != 0;
        let meaningful_visible = is_vis
            && (has_frame
                || !title.is_empty()
                || bounds_opt.is_some_and(|b| b[2] >= 32 && b[3] >= 32));
        if meaningful_visible {
            group.has_visible_window = true;
            if let Some(brand) = window_brand(&title) {
                group.visible_brands.insert(brand);
            }
        }
        if !title.is_empty() && (is_vis || has_frame) {
            group.has_titled_window = true;
        }

        if !title.is_empty() && !group.titles.iter().any(|t| t == &title) && group.titles.len() < 8
        {
            group.titles.push(title.clone());
        }

        if is_tray_host_class(&cls) {
            group.has_tray_host = true;
            group.primary_pid = pid;
            for uid in 0..PROBE_NOTIFY_UID_MAX {
                if !allowed() {
                    return Err(ScanError::Stopped);
                }
                if let Some(bounds) = probe_notify_icon_rect(hwnd, uid) {
                    if !group
                        .verified_notify_icons
                        .iter()
                        .any(|i| i.hwnd == hwnd.0 as usize && i.uid == uid)
                    {
                        group.verified_notify_icons.push(VerifiedNotifyIcon {
                            hwnd: hwnd.0 as usize,
                            pid,
                            uid,
                            bounds,
                        });
                    }
                }
            }
        }

        if !is_vis && class_atom != 0 {
            if let Some(bounds) = bounds_opt {
                let area_px = i64::from(bounds[2]) * i64::from(bounds[3]);
                if area_px >= 10_000 && (has_frame || !title.is_empty()) {
                    let score = area_px
                        + if !title.is_empty() { 1_000_000 } else { 0 }
                        + if has_frame { 500_000 } else { 0 };
                    let replace = group
                        .best_hidden
                        .as_ref()
                        .map_or(true, |prev| score > prev.score);
                    if replace {
                        group.primary_pid = pid;
                        group.best_hidden = Some(HiddenWindowCandidate {
                            hwnd: hwnd.0 as usize,
                            key: WindowKey {
                                hwnd: hwnd.0 as u64,
                                pid,
                                thread_id,
                                started: process.started,
                                class_atom,
                            },
                            score,
                        });
                    }
                }
            }
        }
    }

    Ok(groups.into_values().collect())
}

struct ShellContainers {
    user_tray_bars: Vec<usize>,
    chevron_hwnd: Option<usize>,
    chevron_bounds: Option<[i32; 4]>,
    overflow_hwnd: Option<usize>,
    overflow_bar: Option<usize>,
    taskbar_lists: Vec<usize>,
}

fn discover_shell_containers() -> ShellContainers {
    let mut containers = ShellContainers {
        user_tray_bars: Vec::new(),
        chevron_hwnd: None,
        chevron_bounds: None,
        overflow_hwnd: None,
        overflow_bar: None,
        taskbar_lists: Vec::new(),
    };

    if let Some(tray) = find_window_by_class("Shell_TrayWnd") {
        let mut notify_hwnd: Option<HWND> = None;
        for child in enum_child_windows(tray) {
            let cls = class_name_of(child);
            match cls.as_str() {
                "TrayNotifyWnd" => {
                    notify_hwnd = Some(child);
                }
                "MSTaskListWClass" => {
                    if rect(child).is_some() {
                        containers.taskbar_lists.push(child.0 as usize);
                    }
                }
                _ => {}
            }
        }
        if let Some(notify) = notify_hwnd {
            for child in enum_child_windows(notify) {
                let cls = class_name_of(child);
                if cls == "ToolbarWindow32" {
                    if unsafe { IsWindowVisible(child) }.as_bool() && rect(child).is_some() {
                        containers.user_tray_bars.push(child.0 as usize);
                    }
                } else if cls == "Button" && containers.chevron_hwnd.is_none() {
                    if unsafe { IsWindowVisible(child) }.as_bool() {
                        if let Some(bounds) = rect(child) {
                            containers.chevron_hwnd = Some(child.0 as usize);
                            containers.chevron_bounds = Some(bounds);
                        }
                    }
                }
            }
        }
    }

    if let Some(overflow) = find_window_by_class("NotifyIconOverflowWindow") {
        containers.overflow_hwnd = Some(overflow.0 as usize);
        for child in enum_child_windows(overflow) {
            if class_name_of(child) == "ToolbarWindow32" {
                containers.overflow_bar = Some(child.0 as usize);
                break;
            }
        }
    }

    containers
}

pub(super) struct ComMtaGuard;
impl ComMtaGuard {
    pub(super) fn enter() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| format!("初始化系统应用查询线程失败：0x{:08x}", e.code().0 as u32))?;
        Ok(Self)
    }
}
impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn read_toolbar_buttons_in_mta(
    automation: &IUIAutomation2,
    walker: &IUIAutomationTreeWalker,
    hwnd_raw: usize,
    area: TrayArea,
    chevron_hwnd: Option<usize>,
    chevron_bounds: Option<[i32; 4]>,
    gate: &InvokeGate,
) -> Vec<RawShellButton> {
    if gate.is_cancelled() {
        return Vec::new();
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    let Ok(root) = (unsafe { automation.ElementFromHandle(hwnd) }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut next = unsafe { walker.GetFirstChildElement(&root) };
    let mut idx = 0usize;
    while let Ok(child) = next {
        if gate.is_cancelled() || out.len() >= MAX_ITEMS_PER_AREA {
            break;
        }
        let is_button = unsafe { child.CurrentControlType() }
            .is_ok_and(|ct| ct == UIA_ButtonControlTypeId);
        if is_button {
            let raw_name = unsafe { child.CurrentName() }
                .ok()
                .map(|b: BSTR| String::from_utf16_lossy(&b))
                .unwrap_or_default();
            let name = first_line_label(&raw_name);
            let bounds = unsafe { child.CurrentBoundingRectangle() }
                .ok()
                .and_then(rect_to_bounds);
            let allow_unnamed = matches!(area, TrayArea::Tray | TrayArea::TrayOverflow);
            if !name.is_empty() || allow_unnamed {
                if let Some(bounds) = bounds {
                    let name_hash = if name.is_empty() {
                        String::new()
                    } else {
                        short_name_hash(&name)
                    };
                    out.push(RawShellButton {
                        area,
                        toolbar_hwnd: hwnd_raw,
                        index: idx,
                        name,
                        name_hash,
                        bounds,
                        chevron_hwnd,
                        chevron_bounds,
                        verified_owner: None,
                    });
                }
            }
        }
        idx += 1;
        next = unsafe { walker.GetNextSiblingElement(&child) };
    }
    out
}

fn run_readonly_in_mta<T: Send + 'static>(
    timeout: Duration,
    allowed: &impl Fn() -> bool,
    task: impl FnOnce(&IUIAutomation2, &IUIAutomationTreeWalker, &InvokeGate) -> Result<T, String>
        + Send
        + 'static,
) -> Result<T, String> {
    if !allowed() {
        return Err("stopped".into());
    }
    let gate = InvokeGate::new();
    let worker_gate = gate.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = (|| -> Result<T, String> {
            if worker_gate.is_cancelled() {
                return Err("stopped".into());
            }
            let _dpi = PhysicalDpiGuard::enter();
            let _com = ComMtaGuard::enter()?;
            let automation: IUIAutomation2 =
                unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| format!("创建 CUIAutomation8 失败：0x{:08x}", e.code().0 as u32))?;
            let _ = unsafe { automation.SetAutoSetFocus(false) };
            let walker = unsafe { automation.ControlViewWalker() }
                .map_err(|e| format!("获取 ControlViewWalker 失败：0x{:08x}", e.code().0 as u32))?;
            task(&automation, &walker, &worker_gate)
        })();
        let _ = tx.send(res);
    });

    let deadline = Instant::now() + timeout;
    loop {
        if !allowed() {
            gate.cancel();
            return Err("stopped".into());
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            gate.cancel();
            return Err("托盘 UIA 查询超时".into());
        }
        match rx.recv_timeout(remain.min(POLL_INTERVAL)) {
            Ok(res) => return res,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                gate.cancel();
                return Err("托盘 UIA 工作线程异常退出".into());
            }
        }
    }
}

fn run_gated_invoke_in_mta(
    timeout: Duration,
    allowed: &impl Fn() -> bool,
    prepare_and_invoke: impl FnOnce(&IUIAutomation2, &IUIAutomationTreeWalker, &InvokeGate) -> InvokeResult
        + Send
        + 'static,
) -> InvokeResult {
    if !allowed() {
        return InvokeResult::CancelledBeforeInvoke;
    }
    let gate = InvokeGate::new();
    let worker_gate = gate.clone();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let outcome = if worker_gate.is_cancelled() {
            InvokeResult::CancelledBeforeInvoke
        } else {
            let _dpi = PhysicalDpiGuard::enter();
            match ComMtaGuard::enter() {
                Err(msg) => InvokeResult::NotSubmitted(msg),
                Ok(_com) => {
                    let init = (|| -> Result<(IUIAutomation2, IUIAutomationTreeWalker), String> {
                        let automation: IUIAutomation2 = unsafe {
                            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                        }
                        .map_err(|e| {
                            format!("创建 CUIAutomation8 失败：0x{:08x}", e.code().0 as u32)
                        })?;
                        let _ = unsafe { automation.SetAutoSetFocus(false) };
                        let walker = unsafe { automation.ControlViewWalker() }.map_err(|e| {
                            format!("获取 ControlViewWalker 失败：0x{:08x}", e.code().0 as u32)
                        })?;
                        Ok((automation, walker))
                    })();
                    match init {
                        Err(msg) => InvokeResult::NotSubmitted(msg),
                        Ok((automation, walker)) => {
                            prepare_and_invoke(&automation, &walker, &worker_gate)
                        }
                    }
                }
            }
        };
        let _ = tx.send(outcome);
    });

    let deadline = Instant::now() + timeout;
    loop {
        if !allowed() {
            return if gate.cancel() {
                InvokeResult::CancelledBeforeInvoke
            } else {
                InvokeResult::CancelledAfterInvoke
            };
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return if gate.cancel() {
                InvokeResult::NotSubmitted("托盘调用超时，已及时撤销未触发".into())
            } else {
                InvokeResult::SubmittedUnknown(
                    "托盘调用在超时瞬间已进入执行，结果未知，禁止重试".into(),
                )
            };
        }
        match rx.recv_timeout(remain.min(POLL_INTERVAL)) {
            Ok(outcome) => return outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return if gate.is_committed() {
                    InvokeResult::SubmittedUnknown("托盘调用线程提交后异常退出，结果未知".into())
                } else {
                    InvokeResult::NotSubmitted("托盘调用线程未提交即退出".into())
                };
            }
        }
    }
}

fn scan_raw_shell_buttons(
    include_taskbar: bool,
    allowed: &impl Fn() -> bool,
) -> Result<(Vec<RawShellButton>, Option<usize>, Option<[i32; 4]>), ScanError> {
    let _dpi = PhysicalDpiGuard::enter();
    let containers = discover_shell_containers();
    let overflow_hwnd = containers.overflow_hwnd;
    let chevron_hwnd = containers.chevron_hwnd;
    let chevron_bounds = containers.chevron_bounds;
    let user_bars = containers.user_tray_bars;
    let overflow_bar = containers.overflow_bar;
    let taskbar_lists = if include_taskbar {
        containers.taskbar_lists
    } else {
        Vec::new()
    };

    if user_bars.is_empty() && overflow_bar.is_none() && taskbar_lists.is_empty() {
        return Ok((Vec::new(), overflow_hwnd, chevron_bounds));
    }

    let buttons =
        run_readonly_in_mta(SHELL_UIA_TIMEOUT, allowed, move |automation, walker, gate| {
            let mut all = Vec::new();
            for bar in user_bars {
                all.extend(read_toolbar_buttons_in_mta(
                    automation,
                    walker,
                    bar,
                    TrayArea::Tray,
                    None,
                    None,
                    gate,
                ));
            }
            if let Some(bar) = overflow_bar {
                all.extend(read_toolbar_buttons_in_mta(
                    automation,
                    walker,
                    bar,
                    TrayArea::TrayOverflow,
                    chevron_hwnd,
                    chevron_bounds,
                    gate,
                ));
            }
            for list in taskbar_lists {
                all.extend(read_toolbar_buttons_in_mta(
                    automation,
                    walker,
                    list,
                    TrayArea::Taskbar,
                    None,
                    None,
                    gate,
                ));
            }
            Ok(all)
        })
        .map_err(|err| {
            if err == "stopped" {
                ScanError::Stopped
            } else {
                ScanError::Windows(err)
            }
        })?;

    Ok((buttons, overflow_hwnd, chevron_bounds))
}

fn matches_shell_query(item: &ShellTrayItem, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    item.name.to_lowercase().contains(query)
        || item.item_id == query
        || item
            .app
            .as_deref()
            .is_some_and(|a| a.to_lowercase().contains(query))
}

/// Concise verified metadata for a live non-Explorer desktop application, shared as a single
/// source of truth between tray discovery (`shell.rs`) and display-name resolution (`resolve/display.rs`).
pub(super) struct RunningAppSummary {
    pub(super) app: String,
    pub(super) image_path: PathBuf,
    pub(super) stem: String,
    pub(super) titles: Vec<String>,
}

pub(super) fn list_running_app_summaries(
    allowed: &impl Fn() -> bool,
) -> Result<Vec<RunningAppSummary>, ScanError> {
    let groups = enumerate_running_apps(allowed)?;
    Ok(groups
        .into_iter()
        .map(|g| RunningAppSummary {
            app: g.app,
            image_path: g.image_path,
            stem: g.stem,
            titles: g.titles,
        })
        .collect())
}

/// Finds a unique live local executable path matching `exe_name` across currently running
/// non-Explorer desktop apps (including tray-hosted portable apps not present in PATH/System32).
/// Returns `Ok(None)` if zero or multiple distinct paths match (never guesses).
pub(super) fn find_unique_running_image_path(
    exe_name: &str,
    allowed: &impl Fn() -> bool,
) -> Result<Option<PathBuf>, ScanError> {
    let groups = enumerate_running_apps(allowed)?;
    let matches: Vec<PathBuf> = groups
        .into_iter()
        .filter(|g| g.app.eq_ignore_ascii_case(exe_name))
        .map(|g| g.image_path)
        .collect();
    match matches.as_slice() {
        [only] => Ok(Some(only.clone())),
        _ => Ok(None),
    }
}

/// Lists shell tray / overflow tray (and optionally taskbar) items with exact physical bounds.
/// Binds `app`/`hidden_window_id` ONLY under strict bidirectional uniqueness to a live non-Explorer app.
pub(super) fn list_tray_items(
    query: &str,
    include_tray: bool,
    allowed: &impl Fn() -> bool,
) -> Result<Vec<ShellTrayItem>, ScanError> {
    if !include_tray && query.is_empty() {
        return Ok(Vec::new());
    }
    let groups = enumerate_running_apps(allowed)?;
    let (mut raw_buttons, _, chevron_bounds) = scan_raw_shell_buttons(include_tray, allowed)?;
    enrich_buttons_with_verified_notify_icons(&mut raw_buttons, &groups, chevron_bounds);
    let bindings = compute_unique_app_bindings(&raw_buttons, &groups);

    let mut items = Vec::new();
    let mut seen_ids = HashSet::new();
    for (btn, bound_idx) in raw_buttons.into_iter().zip(bindings) {
        if !allowed() {
            return Err(ScanError::Stopped);
        }
        let item_id = make_tray_item_id(btn.area, btn.index, &btn.name_hash);
        if !seen_ids.insert(item_id.clone()) {
            continue;
        }
        let matched = bound_idx.map(|idx| &groups[idx]);
        let item = ShellTrayItem {
            item_id,
            area: btn.area,
            name: btn.name,
            bounds: btn.bounds,
            chevron_bounds: btn.chevron_bounds,
            app: matched.map(|g| g.app.clone()),
            hidden_window_id: matched.and_then(|g| g.best_hidden.as_ref().map(|h| h.key.id())),
            wakeable: matched.is_some(),
        };
        if matches_shell_query(&item, query) {
            items.push(item);
        }
    }
    Ok(items)
}

/// Resolves a `tray:...` item id to a uniquely verified live non-Explorer target process/window.
/// Rejects unbound icons, duplicate same-name icons, Explorer itself, and hard-forbidden apps.
pub(super) fn resolve_tray_target(
    id: &str,
    allowed: &impl Fn() -> bool,
) -> Result<ResolvedTrayTarget, String> {
    let (want_area, _want_index, want_hash) =
        parse_tray_item_id(id).ok_or_else(|| format!("stale_ref:无效的托盘编号 {id}"))?;
    let groups = enumerate_running_apps(allowed).map_err(|e| match e {
        ScanError::Stopped => "user_control:桌面控制已中断".into(),
        ScanError::Windows(m) => m,
    })?;
    let (mut raw_buttons, overflow_hwnd, chevron_bounds) =
        scan_raw_shell_buttons(want_area == TrayArea::Taskbar, allowed).map_err(|e| match e {
            ScanError::Stopped => "user_control:桌面控制已中断".into(),
            ScanError::Windows(m) => m,
        })?;
    enrich_buttons_with_verified_notify_icons(&mut raw_buttons, &groups, chevron_bounds);
    let bindings = compute_unique_app_bindings(&raw_buttons, &groups);

    // NEVER disambiguate unverified duplicate same-name icons by index.
    // If multiple buttons share `(want_area, want_hash)`, allow resolution ONLY when exactly ONE
    // of them has an OS-verified unique binding (`verified_owner.is_some() && bindings[pos].is_some()`).
    let btn_pos = if let Some(btn) = find_unique_button_by_hash(&raw_buttons, want_area, want_hash)
    {
        raw_buttons
            .iter()
            .position(|b| {
                b.area == btn.area && b.toolbar_hwnd == btn.toolbar_hwnd && b.index == btn.index
            })
            .ok_or_else(|| format!("stale_ref:{STALE}"))?
    } else {
        let verified_bound: Vec<usize> = raw_buttons
            .iter()
            .enumerate()
            .filter_map(|(pos, b)| {
                (b.area == want_area
                    && b.name_hash == want_hash
                    && b.verified_owner.is_some()
                    && bindings[pos].is_some())
                .then_some(pos)
            })
            .collect();
        match verified_bound.as_slice() {
            [only_pos] => *only_pos,
            _ => {
                return Err(format!(
                    "stale_ref:{STALE}（托盘图标不存在或存在同名图标冲突）"
                ))
            }
        }
    };
    let btn = &raw_buttons[btn_pos];

    let group_idx = bindings[btn_pos].ok_or_else(|| {
        "stale_ref:无法将该托盘图标唯一核实到具体运行中应用，拒绝盲目激活（绝不将资源管理器作为目标）"
            .to_string()
    })?;
    let group = &groups[group_idx];

    let verified_proc = Process::open(group.primary_pid)?;
    if verified_proc.app.eq_ignore_ascii_case("explorer.exe")
        || is_hard_forbidden_process_name(&verified_proc.app)
    {
        return Err("hard_forbidden:托盘目标属于系统外壳或受保护安全应用".into());
    }

    let hidden_hwnd = group
        .best_hidden
        .as_ref()
        .map(|h| h.hwnd as u64)
        .unwrap_or(0);
    let hidden_window_id = group.best_hidden.as_ref().map(|h| h.key.id());

    Ok(ResolvedTrayTarget {
        item: ShellTrayItem {
            item_id: make_tray_item_id(btn.area, btn.index, &btn.name_hash),
            area: btn.area,
            name: btn.name.clone(),
            bounds: btn.bounds,
            chevron_bounds: btn.chevron_bounds,
            app: Some(verified_proc.app.clone()),
            hidden_window_id,
            wakeable: true,
        },
        pid: verified_proc.pid,
        app: verified_proc.app,
        image_path: verified_proc.path,
        hidden_hwnd,
        toolbar_hwnd: btn.toolbar_hwnd,
        name_hash: btn.name_hash.clone(),
        chevron_hwnd: btn.chevron_hwnd,
        overflow_hwnd,
        verified_notify: btn.verified_owner.map(|(_, hwnd, pid, uid)| (hwnd, pid, uid)),
    })
}

/// Provides verified target window/process metadata for `desktop/intent.rs` policy checking before `focus`.
/// Never reports `explorer.exe` as the target app and rejects unbound or ambiguous tray icons.
pub(super) fn tray_focus_context(id: &str) -> Result<WindowSummary, String> {
    let resolved = resolve_tray_target(id, &|| true)?;
    Ok(WindowSummary {
        window_id: resolved.item.item_id,
        hwnd: resolved.hidden_hwnd,
        pid: resolved.pid,
        app: resolved.app,
        title: resolved.item.name,
        focused: false,
        non_activating: false,
        bounds: resolved.item.bounds,
    })
}

/// Finds a unique tray icon bound to the exact executable image (used by `launch_app(reuse_existing=true)`).
pub(super) fn find_unique_tray_for_image(
    executable: &Executable,
    allowed: &impl Fn() -> bool,
) -> Result<Option<ResolvedTrayTarget>, ScanError> {
    let groups = enumerate_running_apps(allowed)?;
    let matched_groups: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter_map(|(i, g)| resolve::same_image(&g.image_path, executable).then_some(i))
        .collect();
    let [target_idx] = matched_groups.as_slice() else {
        return Ok(None);
    };
    let target_group = &groups[*target_idx];
    let (mut raw_buttons, overflow_hwnd, chevron_bounds) = scan_raw_shell_buttons(false, allowed)?;
    enrich_buttons_with_verified_notify_icons(&mut raw_buttons, &groups, chevron_bounds);
    let bindings = compute_unique_app_bindings(&raw_buttons, &groups);

    let matched_buttons: Vec<&RawShellButton> = raw_buttons
        .iter()
        .zip(bindings.iter())
        .filter_map(|(btn, bound)| (*bound == Some(*target_idx)).then_some(btn))
        .collect();
    let [btn] = matched_buttons.as_slice() else {
        return Ok(None);
    };

    let Ok(verified_proc) = Process::open(target_group.primary_pid) else {
        return Ok(None);
    };
    if verified_proc.app.eq_ignore_ascii_case("explorer.exe")
        || is_hard_forbidden_process_name(&verified_proc.app)
    {
        return Ok(None);
    }
    let hidden_hwnd = target_group
        .best_hidden
        .as_ref()
        .map(|h| h.hwnd as u64)
        .unwrap_or(0);
    let hidden_window_id = target_group.best_hidden.as_ref().map(|h| h.key.id());

    Ok(Some(ResolvedTrayTarget {
        item: ShellTrayItem {
            item_id: make_tray_item_id(btn.area, btn.index, &btn.name_hash),
            area: btn.area,
            name: btn.name.clone(),
            bounds: btn.bounds,
            chevron_bounds: btn.chevron_bounds,
            app: Some(verified_proc.app.clone()),
            hidden_window_id,
            wakeable: true,
        },
        pid: verified_proc.pid,
        app: verified_proc.app,
        image_path: verified_proc.path,
        hidden_hwnd,
        toolbar_hwnd: btn.toolbar_hwnd,
        name_hash: btn.name_hash.clone(),
        chevron_hwnd: btn.chevron_hwnd,
        overflow_hwnd,
        verified_notify: btn.verified_owner.map(|(_, hwnd, pid, uid)| (hwnd, pid, uid)),
    }))
}

fn invoke_single_hwnd_button(hwnd_raw: usize, allowed: &impl Fn() -> bool) -> InvokeResult {
    run_gated_invoke_in_mta(SHELL_UIA_TIMEOUT, allowed, move |automation, _, gate| {
        if gate.is_cancelled() {
            return InvokeResult::CancelledBeforeInvoke;
        }
        let hwnd = HWND(hwnd_raw as *mut _);
        let el = match unsafe { automation.ElementFromHandle(hwnd) } {
            Ok(el) => el,
            Err(e) => {
                return InvokeResult::NotSubmitted(format!(
                    "获取按钮控件失败：0x{:08x}",
                    e.code().0 as u32
                ))
            }
        };
        let enabled = match unsafe { el.CurrentIsEnabled() } {
            Ok(flag) => flag.as_bool(),
            Err(e) => {
                return InvokeResult::NotSubmitted(format!(
                    "核对按钮启用态失败：0x{:08x}",
                    e.code().0 as u32
                ))
            }
        };
        if !enabled {
            return InvokeResult::NotSubmitted("按钮当前未启用".into());
        }
        let inv: IUIAutomationInvokePattern =
            match unsafe { el.GetCurrentPatternAs(UIA_InvokePatternId) } {
                Ok(p) => p,
                Err(e) => {
                    return InvokeResult::NotSubmitted(format!(
                        "按钮不支持 InvokePattern：0x{:08x}",
                        e.code().0 as u32
                    ))
                }
            };
        if !gate.try_commit() {
            return InvokeResult::CancelledBeforeInvoke;
        }
        match unsafe { inv.Invoke() } {
            Ok(()) => InvokeResult::Succeeded,
            Err(e) => InvokeResult::SubmittedUnknown(format!(
                "按钮 Invoke 返回错误（0x{:08x}），结果未核实，不重试",
                e.code().0 as u32
            )),
        }
    })
}

fn same_image_path(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

fn scan_visible_for_image(
    image_path: &Path,
    allowed: &impl Fn() -> bool,
) -> Result<Vec<Target>, ScanError> {
    let targets = catalog::scan(allowed, |_| true)?;
    Ok(targets
        .into_iter()
        .filter(|t| same_image_path(&t.process.path, image_path))
        .collect())
}

fn overflow_is_visible(overflow_hwnd: Option<usize>) -> bool {
    overflow_hwnd
        .map(|raw| HWND(raw as *mut _))
        .is_some_and(visible)
}

enum WakeOutcome {
    Restored(WindowSummary),
    Background(WindowSummary, &'static str),
    Stopped { submitted: bool },
    Ambiguous,
    Busy(String),
    NoEffect(String),
    Unknown(String),
    Forbidden(String),
    Stale(String),
}

fn bounds_center([left, top, width, height]: [i32; 4]) -> Option<[i32; 2]> {
    if width <= 0 || height <= 0 {
        return None;
    }
    Some([left.checked_add(width / 2)?, top.checked_add(height / 2)?])
}

fn focus_probe_points(bounds: [i32; 4]) -> Option<[[i32; 2]; 5]> {
    let [left, top, width, height] = bounds;
    let center = bounds_center(bounds)?;
    let near_x = left.checked_add(width / 4)?;
    let near_y = top.checked_add(height / 4)?;
    let far_x = left.checked_add(width - 1 - width / 4)?;
    let far_y = top.checked_add(height - 1 - height / 4)?;
    Some([
        center,
        [near_x, near_y],
        [far_x, near_y],
        [near_x, far_y],
        [far_x, far_y],
    ])
}

pub(super) fn clear_focus_probe_points(target: &Target) -> bool {
    let _dpi = PhysicalDpiGuard::enter();
    let handle = target.handle();
    let bounds = target.window.bounds;
    rect(handle) == Some(bounds)
        && focus_probe_points(bounds).is_some_and(|points| {
            points
                .into_iter()
                .all(|point| super::root_at(point) == Some(handle))
        })
        && rect(handle) == Some(bounds)
}

fn point_hits_window_tree(point: [i32; 2], root_hwnd: HWND, expected_pid: u32) -> bool {
    let _dpi = PhysicalDpiGuard::enter();
    let under = unsafe {
        WindowFromPoint(POINT {
            x: point[0],
            y: point[1],
        })
    };
    if under.is_invalid() {
        return false;
    }
    let (_, pid) = thread_and_pid(under);
    if pid != expected_pid {
        return false;
    }
    under == root_hwnd || unsafe { GetAncestor(under, GA_ROOT) } == root_hwnd
}

fn verify_notify_live_rect(
    notify_hwnd: usize,
    uid: u32,
    expected_pid: u32,
    expected_image: &Path,
) -> Result<[i32; 4], String> {
    let _dpi = PhysicalDpiGuard::enter();
    let live_hwnd = HWND(notify_hwnd as *mut _);
    let (_, live_pid) = thread_and_pid(live_hwnd);
    if live_pid != expected_pid {
        return Err("stale_ref:托盘宿主进程已变化，未触发点击".into());
    }
    let Ok(live_proc) = Process::open(live_pid) else {
        return Err("stale_ref:无法核实托盘宿主进程身份，未触发点击".into());
    };
    if !same_image_path(&live_proc.path, expected_image) {
        return Err("stale_ref:托盘宿主映像已改变，未触发点击".into());
    }
    probe_notify_icon_rect(live_hwnd, uid)
        .ok_or_else(|| "stale_ref:托盘图标位置已失效或已消失，未触发点击".into())
}

fn verify_unique_toolbar_button_bounds(
    toolbar_hwnd: usize,
    expected_hash: &str,
    verified_notify: Option<(usize, u32, u32, &Path)>,
    allowed: &impl Fn() -> bool,
) -> Result<[i32; 4], String> {
    let live_os_bounds = match verified_notify {
        Some((notify_hwnd, uid, expected_pid, expected_image)) => {
            Some(verify_notify_live_rect(notify_hwnd, uid, expected_pid, expected_image)?)
        }
        None => None,
    };
    let expected_hash_owned = expected_hash.to_string();
    let btn_bounds =
        run_readonly_in_mta(SHELL_UIA_TIMEOUT, allowed, move |automation, walker, gate| {
            let hwnd = HWND(toolbar_hwnd as *mut _);
            let root = unsafe { automation.ElementFromHandle(hwnd) }.map_err(|e| {
                format!("获取外壳工具栏失败：0x{:08x}", e.code().0 as u32)
            })?;
            let mut next = unsafe { walker.GetFirstChildElement(&root) };
            let mut idx = 0usize;
            let mut matched_bounds: Vec<[i32; 4]> = Vec::new();
            while let Ok(child) = next {
                if gate.is_cancelled() {
                    return Err("stopped".into());
                }
                if idx >= MAX_ITEMS_PER_AREA * 2 {
                    break;
                }
                if unsafe { child.CurrentControlType() }
                    .is_ok_and(|ct| ct == UIA_ButtonControlTypeId)
                {
                    let bounds = unsafe { child.CurrentBoundingRectangle() }
                        .ok()
                        .and_then(rect_to_bounds);
                    let matched = if let Some(want_bounds) = live_os_bounds {
                        bounds == Some(want_bounds)
                    } else {
                        let raw_name = unsafe { child.CurrentName() }
                            .ok()
                            .map(|b: BSTR| String::from_utf16_lossy(&b))
                            .unwrap_or_default();
                        let name = first_line_label(&raw_name);
                        !name.is_empty() && short_name_hash(&name) == expected_hash_owned
                    };
                    if matched {
                        if let Some(b) = bounds {
                            matched_bounds.push(b);
                        }
                    }
                }
                idx += 1;
                next = unsafe { walker.GetNextSiblingElement(&child) };
            }
            match matched_bounds.as_slice() {
                [only] => Ok(*only),
                _ => Err("stale_ref:目标外壳按钮不存在或存在同名冲突，未触发点击".into()),
            }
        })?;

    if let (Some((notify_hwnd, uid, expected_pid, expected_image)), Some(want_bounds)) =
        (verified_notify, live_os_bounds)
    {
        let fresh_os_bounds =
            verify_notify_live_rect(notify_hwnd, uid, expected_pid, expected_image)?;
        if fresh_os_bounds != want_bounds || btn_bounds != want_bounds {
            return Err("stale_ref:触发前托盘图标位置已重排或变化，未触发点击".into());
        }
    }
    Ok(btn_bounds)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MenuItemCandidate {
    label: String,
    bounds: [i32; 4],
    enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuSelection {
    UnreadPreviewCard,
    UniqueOpenMain([i32; 4]),
    NoClearMatch,
}

fn is_unread_preview_card_label(label: &str) -> bool {
    let trimmed = label.trim();
    trimmed == "忽略全部"
        || trimmed == "查看全部"
        || trimmed.contains("忽略全部")
        || trimmed.contains("查看全部")
}

fn is_forbidden_menu_label(lower: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "忽略",
        "查看全部",
        "退出",
        "关闭",
        "设置",
        "注销",
        "切换",
        "隐藏",
        "最小化",
        "锁定",
        "声音",
        "闪动",
        "消息",
        "exit",
        "quit",
        "close",
        "settings",
        "logout",
        "sign out",
        "mute",
    ];
    FORBIDDEN.iter().any(|word| lower.contains(word))
}

fn strip_menu_accelerator(raw: &str) -> String {
    let head = raw.split('\t').next().unwrap_or(raw).trim();
    // Strip trailing Win32 mnemonic suffix like "(&O)" or "(O)".
    if let Some(open) = head.rfind('(') {
        if head.ends_with(')') {
            let inner = &head[open + 1..head.len() - 1];
            let is_mnemonic = (inner.len() == 1 && inner.as_bytes()[0].is_ascii_alphanumeric())
                || (inner.len() == 2
                    && inner.starts_with('&')
                    && inner.as_bytes()[1].is_ascii_alphanumeric());
            if is_mnemonic {
                return head[..open].trim().to_string();
            }
        }
    }
    head.to_string()
}

fn matches_open_main_panel_label(label: &str, app_stem: &str) -> bool {
    let normalized = strip_menu_accelerator(label);
    if normalized.is_empty() {
        return false;
    }
    let lower = normalized.to_lowercase();
    if is_forbidden_menu_label(&lower) {
        return false;
    }
    const EXACT_TARGETS: &[&str] = &[
        "打开主面板",
        "显示主面板",
        "打开主窗口",
        "显示主窗口",
        "显示窗口",
        "打开主界面",
        "显示主界面",
        "open main window",
        "show main window",
        "show window",
        "open main panel",
        "show main panel",
        "restore",
    ];
    if EXACT_TARGETS.contains(&lower.as_str()) {
        return true;
    }
    let stem = app_stem.trim().to_lowercase();
    if !stem.is_empty() {
        let stem_targets = [
            format!("打开{stem}"),
            format!("打开 {stem}"),
            format!("显示{stem}"),
            format!("显示 {stem}"),
            format!("open {stem}"),
            format!("show {stem}"),
        ];
        if stem_targets.iter().any(|t| t == &lower) {
            return true;
        }
    }
    false
}

fn rects_overlap_or_same_row(a: [i32; 4], b: [i32; 4]) -> bool {
    let ax2 = i64::from(a[0]) + i64::from(a[2]);
    let ay2 = i64::from(a[1]) + i64::from(a[3]);
    let bx2 = i64::from(b[0]) + i64::from(b[2]);
    let by2 = i64::from(b[1]) + i64::from(b[3]);
    i64::from(a[0]) < bx2 && i64::from(b[0]) < ax2 && i64::from(a[1]) < by2 && i64::from(b[1]) < ay2
}

/// Evaluates UIA items scraped from a newly appeared tray popup window.
/// Rejects unread message hover preview cards (`忽略全部` / `查看全部`) outright and only accepts
/// a single unambiguous "open main panel" menu row strictly inside the popup bounds.
fn select_open_main_menu_item(
    items: &[MenuItemCandidate],
    menu_bounds: [i32; 4],
    app_stem: &str,
) -> MenuSelection {
    if items
        .iter()
        .any(|item| is_unread_preview_card_label(&item.label))
    {
        return MenuSelection::UnreadPreviewCard;
    }
    let mut matched_rows: Vec<[i32; 4]> = Vec::new();
    for item in items {
        if !item.enabled || !matches_open_main_panel_label(&item.label, app_stem) {
            continue;
        }
        let Some(c) = bounds_center(item.bounds) else {
            continue;
        };
        if !contains(menu_bounds, c) {
            continue;
        }
        // Electron/Win32 menus can expose both a MenuItem container and its inner Text node with
        // identical label & overlapping bounds; merge overlapping nodes for the same row while
        // preserving distinct non-overlapping rows as ambiguous.
        if let Some(existing) = matched_rows
            .iter_mut()
            .find(|prev| rects_overlap_or_same_row(**prev, item.bounds))
        {
            let prev_area = i64::from(existing[2]) * i64::from(existing[3]);
            let cur_area = i64::from(item.bounds[2]) * i64::from(item.bounds[3]);
            if cur_area > 0 && cur_area < prev_area {
                *existing = item.bounds;
            }
        } else {
            matched_rows.push(item.bounds);
        }
    }
    match matched_rows.as_slice() {
        [only] => MenuSelection::UniqueOpenMain(*only),
        _ => MenuSelection::NoClearMatch,
    }
}

fn scan_popup_menu_items(
    menu_hwnd: usize,
    allowed: &impl Fn() -> bool,
) -> Result<Vec<MenuItemCandidate>, String> {
    run_readonly_in_mta(SHELL_UIA_TIMEOUT, allowed, move |automation, walker, gate| {
        let hwnd = HWND(menu_hwnd as *mut _);
        let root = unsafe { automation.ElementFromHandle(hwnd) }
            .map_err(|e| format!("获取托盘菜单 UIA 失败：0x{:08x}", e.code().0 as u32))?;
        let mut out = Vec::new();
        let mut stack: Vec<(IUIAutomationElement, usize)> = vec![(root, 0)];
        let mut visited = 0usize;
        while let Some((node, depth)) = stack.pop() {
            if gate.is_cancelled() {
                return Err("stopped".into());
            }
            if visited >= MAX_MENU_NODES {
                break;
            }
            visited += 1;
            let raw_name = unsafe { node.CurrentName() }
                .ok()
                .map(|b: BSTR| String::from_utf16_lossy(&b))
                .unwrap_or_default();
            let label = first_line_label(&raw_name);
            if !label.is_empty() {
                if let Some(bounds) = unsafe { node.CurrentBoundingRectangle() }
                    .ok()
                    .and_then(rect_to_bounds)
                {
                    let enabled = unsafe { node.CurrentIsEnabled() }
                        .map(|f| f.as_bool())
                        .unwrap_or(true);
                    out.push(MenuItemCandidate {
                        label,
                        bounds,
                        enabled,
                    });
                }
            }
            if depth < MAX_MENU_DEPTH {
                let mut children = Vec::new();
                let mut child = unsafe { walker.GetFirstChildElement(&node) };
                while let Ok(el) = child {
                    if gate.is_cancelled() || children.len() >= MAX_MENU_NODES {
                        break;
                    }
                    children.push(el.clone());
                    child = unsafe { walker.GetNextSiblingElement(&el) };
                }
                for el in children.into_iter().rev() {
                    stack.push((el, depth + 1));
                }
            }
        }
        Ok(out)
    })
}

fn snapshot_visible_top_hwnds() -> HashSet<usize> {
    enum_top_windows()
        .into_iter()
        .filter(|&hwnd| visible(hwnd))
        .map(|hwnd| hwnd.0 as usize)
        .collect()
}

fn collect_new_target_popups(
    before: &HashSet<usize>,
    expected_pid: u32,
    expected_image: &Path,
) -> Vec<(usize, u32, [i32; 4])> {
    let _dpi = PhysicalDpiGuard::enter();
    let mut popups = Vec::new();
    for hwnd in enum_top_windows() {
        let raw = hwnd.0 as usize;
        if before.contains(&raw) || !visible(hwnd) {
            continue;
        }
        let Some(bounds) = rect(hwnd) else {
            continue;
        };
        let (_, pid) = thread_and_pid(hwnd);
        if pid == 0 {
            continue;
        }
        let cls = class_name_of(hwnd);
        let matches_owner = if pid == expected_pid {
            true
        } else {
            Process::open(pid)
                .map(|p| same_image_path(&p.path, expected_image))
                .unwrap_or(false)
        };
        if matches_owner || (cls == "#32768" && pid == expected_pid) {
            popups.push((raw, pid, bounds));
        }
    }
    popups
}

fn finish_tray_activation(
    target: &Target,
    resolved: &ResolvedTrayTarget,
    wake_submitted: bool,
    deadline: Instant,
    allowed: &impl Fn() -> bool,
) -> WakeOutcome {
    let within_budget = || allowed() && Instant::now() < deadline;
    let (submitted, reason) = match activate::activate_until(target, &within_budget, Some(deadline))
    {
        Ok(progress) => {
            if let Some(fresh) = fresh_focused_window(target, &within_budget) {
                return WakeOutcome::Restored(fresh.window);
            }
            let submitted = wake_submitted || progress.submitted();
            if !submitted && within_budget() {
                return WakeOutcome::Stale("原窗口在最后核实时已变化".into());
            }
            (submitted, "最后核实时窗口已不在前台")
        }
        Err(FocusError::ForegroundUnverified { reason, progress }) => {
            (wake_submitted || progress.submitted(), reason)
        }
        Err(FocusError::Stopped) if !allowed() => {
            return WakeOutcome::Stopped {
                submitted: wake_submitted,
            };
        }
        Err(FocusError::Forbidden(reason)) if !wake_submitted => {
            return WakeOutcome::Forbidden(reason);
        }
        Err(FocusError::Stale(reason)) if !wake_submitted => return WakeOutcome::Stale(reason),
        Err(FocusError::None(reason)) if !wake_submitted => {
            return WakeOutcome::Busy(reason.into());
        }
        Err(FocusError::Stopped) if !wake_submitted => {
            return WakeOutcome::Busy("等待切换超时，未提交切换".into());
        }
        Err(error) => {
            return WakeOutcome::Unknown(format!(
                "托盘唤醒、还原或切换已提交，{}；请查原操作，不重复唤醒",
                error.reason()
            ));
        }
    };
    if !allowed() {
        return WakeOutcome::Stopped { submitted };
    }
    if !submitted {
        return WakeOutcome::Busy(reason.into());
    }
    if let Some(fresh) = verified_background_window(target, &within_budget, |candidate| {
        same_image_path(&candidate.process.path, &resolved.image_path)
    }) {
        return WakeOutcome::Background(fresh, reason);
    }
    WakeOutcome::Unknown(format!(
        "{reason}，未核实唯一可用窗口；请查原操作，不重复唤醒"
    ))
}

fn tray_preflight_failure(submitted: bool, reason: String) -> WakeOutcome {
    if submitted {
        WakeOutcome::Unknown(format!(
            "已触发折叠托盘，未完成应用唤醒；请查现状，不重复操作：{reason}"
        ))
    } else if reason.starts_with("stale_ref:") {
        WakeOutcome::Stale(reason)
    } else {
        WakeOutcome::NoEffect(reason)
    }
}

fn wake_resolved_tray(
    resolved: &ResolvedTrayTarget,
    timeout: Duration,
    allowed: &impl Fn() -> bool,
) -> WakeOutcome {
    if !allowed() {
        return WakeOutcome::Stopped { submitted: false };
    }

    // 1. If the app already has a visible/minimized window, restore/activate it directly
    //    (avoiding toggling an already-visible app like QQ back into the tray).
    let before_targets = match scan_visible_for_image(&resolved.image_path, allowed) {
        Ok(list) => list,
        Err(ScanError::Stopped) => return WakeOutcome::Stopped { submitted: false },
        Err(ScanError::Windows(m)) => return WakeOutcome::NoEffect(m),
    };
    if before_targets.len() == 1 {
        return finish_tray_activation(
            &before_targets[0],
            resolved,
            false,
            Instant::now() + timeout,
            allowed,
        );
    }
    if before_targets.len() > 1 {
        return WakeOutcome::Ambiguous;
    }
    drop(before_targets);

    // 2. App truly has 0 visible windows (hidden in tray, possibly blinking with unread avatar):
    //    NEVER blindly left-click a blinking tray icon (which can jump into an unread chat or hover card).
    //    Instead, use real tagged physical Right-Click on the OS-verified tray slot to open its context
    //    menu, reject any unread preview card (`忽略全部`/`查看全部`), and left-click only an unambiguous
    //    "open main panel" entry. Never retry after any `unknown:` error.
    let mut opened_overflow_by_us = false;
    if resolved.item.area == TrayArea::TrayOverflow && !overflow_is_visible(resolved.overflow_hwnd) {
        let (Some(chevron_hwnd_raw), Some(chevron_bounds)) =
            (resolved.chevron_hwnd, resolved.item.chevron_bounds)
        else {
            return WakeOutcome::NoEffect("折叠托盘入口位置不可用，未触发点击".into());
        };
        let Some(chevron_center) = bounds_center(chevron_bounds) else {
            return WakeOutcome::NoEffect("折叠托盘按钮坐标无效，未触发点击".into());
        };
        let chevron_hwnd = HWND(chevron_hwnd_raw as *mut _);
        let chevron_root = unsafe { GetAncestor(chevron_hwnd, GA_ROOT) };
        let (_, chevron_pid) = thread_and_pid(chevron_root);
        let click_chevron = input::shell_click(
            chevron_center,
            MouseButton::Left,
            allowed,
            |pt| contains(chevron_bounds, pt) && point_hits_window_tree(pt, chevron_root, chevron_pid),
            || {
                if !allowed() {
                    return Err("控制已中断，未展开折叠托盘".into());
                }
                if overflow_is_visible(resolved.overflow_hwnd) {
                    return Err("stale_ref:折叠托盘已展开".into());
                }
                if rect(chevron_hwnd) != Some(chevron_bounds) {
                    return Err("stale_ref:折叠托盘按钮位置已变化，未点击".into());
                }
                Ok(())
            },
        );
        match click_chevron {
            Ok(()) => {
                opened_overflow_by_us = true;
            }
            Err(err) if err.starts_with("unknown:") => {
                return if !allowed() {
                    WakeOutcome::Stopped { submitted: true }
                } else {
                    WakeOutcome::Unknown(format!("展开折叠托盘状态未知，不重试：{err}"))
                };
            }
            Err(err) => {
                return if !allowed() {
                    WakeOutcome::Stopped { submitted: false }
                } else if err.starts_with("stale_ref:") {
                    WakeOutcome::Stale(err)
                } else {
                    WakeOutcome::NoEffect(err)
                };
            }
        }
        let open_deadline = Instant::now() + OVERFLOW_OPEN_TIMEOUT;
        while !overflow_is_visible(resolved.overflow_hwnd) {
            if !allowed() {
                return WakeOutcome::Stopped { submitted: true };
            }
            let rem = open_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            sleep(rem.min(POLL_INTERVAL));
        }
    }

    let close_own_overflow_if_allowed = || {
        if opened_overflow_by_us && allowed() && overflow_is_visible(resolved.overflow_hwnd) {
            if let Some(chevron_hwnd) = resolved.chevron_hwnd {
                let _ = invoke_single_hwnd_button(chevron_hwnd, allowed);
            }
        }
    };

    let notify_spec = resolved
        .verified_notify
        .map(|(hwnd, pid, uid)| (hwnd, uid, pid, resolved.image_path.as_path()));
    let tray_bounds = match verify_unique_toolbar_button_bounds(
        resolved.toolbar_hwnd,
        &resolved.name_hash,
        notify_spec,
        allowed,
    ) {
        Ok(b) => b,
        Err(msg) if msg == "stopped" => {
            return WakeOutcome::Stopped {
                submitted: opened_overflow_by_us,
            };
        }
        Err(msg) => {
            close_own_overflow_if_allowed();
            return tray_preflight_failure(opened_overflow_by_us, msg);
        }
    };
    let Some(tray_center) = bounds_center(tray_bounds) else {
        close_own_overflow_if_allowed();
        return tray_preflight_failure(
            opened_overflow_by_us,
            "托盘图标坐标无效，未触发点击".into(),
        );
    };

    let toolbar_hwnd = HWND(resolved.toolbar_hwnd as *mut _);
    let toolbar_root = unsafe { GetAncestor(toolbar_hwnd, GA_ROOT) };
    let (_, toolbar_pid) = thread_and_pid(toolbar_root);
    let before_top_hwnds = snapshot_visible_top_hwnds();

    let right_click = input::shell_click(
        tray_center,
        MouseButton::Right,
        allowed,
        |pt| contains(tray_bounds, pt) && point_hits_window_tree(pt, toolbar_root, toolbar_pid),
        || {
            if !allowed() {
                return Err("控制已中断，未右键托盘图标".into());
            }
            let fresh_visible = scan_visible_for_image(&resolved.image_path, allowed)
                .map_err(|_| "stale_ref:核查可见窗口失败，未点击托盘".to_string())?;
            if !fresh_visible.is_empty() {
                return Err("stale_ref:应用已出现可见窗口，改走主窗激活".into());
            }
            let fresh_bounds = verify_unique_toolbar_button_bounds(
                resolved.toolbar_hwnd,
                &resolved.name_hash,
                notify_spec,
                allowed,
            )?;
            if fresh_bounds != tray_bounds {
                return Err("stale_ref:右键前托盘图标位置已重排，未点击".into());
            }
            Ok(())
        },
    );

    match right_click {
        Ok(()) => {}
        Err(err) if err.starts_with("unknown:") => {
            return if !allowed() {
                WakeOutcome::Stopped { submitted: true }
            } else {
                close_own_overflow_if_allowed();
                WakeOutcome::Unknown(format!("右键托盘图标结果未知，禁止补点：{err}"))
            };
        }
        Err(err) => {
            if !allowed() {
                return WakeOutcome::Stopped {
                    submitted: opened_overflow_by_us,
                };
            }
            close_own_overflow_if_allowed();
            return tray_preflight_failure(opened_overflow_by_us, err);
        }
    }

    // 2b. Wait for the tray context menu belonging to this exact target app and click ONLY
    //     an unambiguous "open main panel" entry (strictly ignoring any unread hover preview card).
    let app_stem = normalize_executable_name(&resolved.app);
    let app_stem = app_stem.strip_suffix(".exe").unwrap_or(&app_stem);
    let menu_deadline = Instant::now() + MENU_APPEAR_TIMEOUT;
    let mut clicked_menu_hwnd: Option<usize> = None;
    let mut saw_non_preview_popup = false;

    loop {
        if !allowed() {
            return WakeOutcome::Stopped { submitted: true };
        }
        // If a real non-iconic main window already appeared on its own, move straight to step 3.
        if let Ok(now_targets) = scan_visible_for_image(&resolved.image_path, allowed) {
            let main_candidates: Vec<Target> = now_targets
                .into_iter()
                .filter(|t| !unsafe { IsIconic(t.handle()) }.as_bool())
                .collect();
            if main_candidates.len() == 1 {
                // Verify it isn't a small tray menu or unread preview card by checking bounds & UIA
                let c = &main_candidates[0];
                if c.window.bounds[2] >= 480 && c.window.bounds[3] >= 360 {
                    break;
                }
            }
        }

        let popups = collect_new_target_popups(
            &before_top_hwnds,
            resolved.pid,
            &resolved.image_path,
        );
        let mut selected: Option<(usize, u32, [i32; 4], [i32; 4])> = None;
        for (popup_hwnd, popup_pid, popup_bounds) in popups {
            let Ok(items) = scan_popup_menu_items(popup_hwnd, allowed) else {
                continue;
            };
            match select_open_main_menu_item(&items, popup_bounds, app_stem) {
                MenuSelection::UnreadPreviewCard => continue,
                MenuSelection::UniqueOpenMain(item_bounds) => {
                    selected = Some((popup_hwnd, popup_pid, popup_bounds, item_bounds));
                    break;
                }
                MenuSelection::NoClearMatch => {
                    if !items.is_empty() {
                        saw_non_preview_popup = true;
                    }
                }
            }
        }

        if let Some((menu_hwnd_raw, menu_pid, menu_bounds, item_bounds)) = selected {
            let Some(item_center) = bounds_center(item_bounds) else {
                close_own_overflow_if_allowed();
                return WakeOutcome::Unknown("托盘菜单「打开主面板」项坐标无效，未点击".into());
            };
            let menu_hwnd = HWND(menu_hwnd_raw as *mut _);
            let menu_click = input::shell_click(
                item_center,
                MouseButton::Left,
                allowed,
                |pt| {
                    contains(item_bounds, pt)
                        && contains(menu_bounds, pt)
                        && point_hits_window_tree(pt, menu_hwnd, menu_pid)
                },
                || {
                    if !allowed() {
                        return Err("控制已中断，未点击托盘菜单".into());
                    }
                    if !visible(menu_hwnd)
                        || thread_and_pid(menu_hwnd).1 != menu_pid
                        || rect(menu_hwnd) != Some(menu_bounds)
                    {
                        return Err("stale_ref:托盘菜单已关闭或位置变化，未点击".into());
                    }
                    let fresh_items = scan_popup_menu_items(menu_hwnd_raw, allowed)
                        .map_err(|e| format!("stale_ref:点击前复核托盘菜单失败：{e}"))?;
                    match select_open_main_menu_item(&fresh_items, menu_bounds, app_stem) {
                        MenuSelection::UniqueOpenMain(fresh_item_bounds)
                            if fresh_item_bounds == item_bounds
                                && contains(fresh_item_bounds, item_center) =>
                        {
                            Ok(())
                        }
                        _ => Err("stale_ref:点击前托盘菜单项已重排或不再唯一，未点击".into()),
                    }
                },
            );
            match menu_click {
                Ok(()) => {
                    clicked_menu_hwnd = Some(menu_hwnd_raw);
                    break;
                }
                Err(err) if err.starts_with("unknown:") => {
                    return if !allowed() {
                        WakeOutcome::Stopped { submitted: true }
                    } else {
                        close_own_overflow_if_allowed();
                        WakeOutcome::Unknown(format!("点击托盘菜单项结果未知，禁止补点：{err}"))
                    };
                }
                Err(err) => {
                    if !allowed() {
                        return WakeOutcome::Stopped { submitted: true };
                    }
                    close_own_overflow_if_allowed();
                    return WakeOutcome::Unknown(format!("托盘菜单已打开但未点击菜单项：{err}"));
                }
            }
        }

        let rem = menu_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            close_own_overflow_if_allowed();
            return WakeOutcome::Unknown(if saw_non_preview_popup {
                "已右键打开托盘菜单，但未识别到唯一明确的「打开主面板」入口，未盲点；请观察画面后操作"
                    .into()
            } else {
                "已右键点击托盘图标，但未核实到目标托盘菜单或主窗口出现，禁止盲目补点".into()
            });
        }
        sleep(rem.min(POLL_INTERVAL));
    }

    // 3. Objectively verify a real visible foreground window for this exact image appears.
    let deadline = Instant::now() + timeout;
    loop {
        if !allowed() {
            return WakeOutcome::Stopped { submitted: true };
        }
        let now_targets = match scan_visible_for_image(&resolved.image_path, allowed) {
            Ok(list) => list,
            Err(ScanError::Stopped) => return WakeOutcome::Stopped { submitted: true },
            Err(_) => Vec::new(),
        };
        let newly_visible: Vec<Target> = now_targets
            .into_iter()
            .filter(|t| {
                !unsafe { IsIconic(t.handle()) }.as_bool()
                    && clicked_menu_hwnd != Some(t.handle().0 as usize)
            })
            .collect();

        if newly_visible.len() == 1 {
            close_own_overflow_if_allowed();
            return finish_tray_activation(&newly_visible[0], resolved, true, deadline, allowed);
        }
        if newly_visible.len() > 1 {
            close_own_overflow_if_allowed();
            return WakeOutcome::Unknown(
                "已触发托盘唤醒，但出现多个窗口，未切换；请查原操作，不重复唤醒".into(),
            );
        }

        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            close_own_overflow_if_allowed();
            return WakeOutcome::Unknown(
                "已触发托盘菜单唤醒，但在等待窗口内未核实到目标主窗口恢复至前台".into(),
            );
        }
        sleep(rem.min(POLL_INTERVAL));
    }
}

/// Outcome of clicking a uniquely bound `MSTaskListWClass` taskbar button via tagged physical
/// `SendInput` when Windows' `ForegroundLockTimeout` refuses direct `SetForegroundWindow`.
pub(super) enum TaskbarFallback {
    Submitted,
    StoppedBeforeSubmit,
    StoppedAfterSubmit,
    SubmittedUnknown,
    NotSubmitted,
}

fn scan_taskbar_buttons_only(allowed: &impl Fn() -> bool) -> Result<Vec<RawShellButton>, ScanError> {
    let _dpi = PhysicalDpiGuard::enter();
    let containers = discover_shell_containers();
    let taskbar_lists = containers.taskbar_lists;
    if taskbar_lists.is_empty() {
        return Ok(Vec::new());
    }
    run_readonly_in_mta(SHELL_UIA_TIMEOUT, allowed, move |automation, walker, gate| {
        let mut all = Vec::new();
        for list in taskbar_lists {
            all.extend(read_toolbar_buttons_in_mta(
                automation,
                walker,
                list,
                TrayArea::Taskbar,
                None,
                None,
                gate,
            ));
        }
        Ok(all)
    })
    .map_err(|err| {
        if err == "stopped" {
            ScanError::Stopped
        } else {
            ScanError::Windows(err)
        }
    })
}

/// Safely clicks a single uniquely-bound `TrayArea::Taskbar` button using real tagged `SendInput`
/// for an already-visible, non-foreground, single-window target when `SetForegroundWindow` returned
/// `false`. Replaces UIA `Invoke()` directly (never retries after an unknown submit), never touches
/// tray icons, never injects keyboard input, and never clicks if the target is already foreground.
pub(super) fn invoke_unique_taskbar_for_target(
    target: &Target,
    allowed: &impl Fn() -> bool,
) -> TaskbarFallback {
    if !allowed() {
        return TaskbarFallback::StoppedBeforeSubmit;
    }
    let handle = target.handle();
    if !target.same_instance()
        || unsafe { GetForegroundWindow() } == handle
        || unsafe { IsIconic(handle) }.as_bool()
    {
        return TaskbarFallback::NotSubmitted;
    }

    let visible_same_app = match scan_visible_for_image(&target.process.path, allowed) {
        Ok(list) => list,
        Err(ScanError::Stopped) => return TaskbarFallback::StoppedBeforeSubmit,
        Err(ScanError::Windows(_)) => return TaskbarFallback::NotSubmitted,
    };
    if visible_same_app.len() != 1 || visible_same_app[0].key != target.key {
        return TaskbarFallback::NotSubmitted;
    }

    let groups = match enumerate_running_apps(allowed) {
        Ok(g) => g,
        Err(ScanError::Stopped) => return TaskbarFallback::StoppedBeforeSubmit,
        Err(ScanError::Windows(_)) => return TaskbarFallback::NotSubmitted,
    };
    let matched_groups: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter_map(|(i, g)| same_image_path(&g.image_path, &target.process.path).then_some(i))
        .collect();
    let [target_group_idx] = matched_groups.as_slice() else {
        return TaskbarFallback::NotSubmitted;
    };

    let taskbar_buttons = match scan_taskbar_buttons_only(allowed) {
        Ok(btns) => btns,
        Err(ScanError::Stopped) => return TaskbarFallback::StoppedBeforeSubmit,
        Err(ScanError::Windows(_)) => return TaskbarFallback::NotSubmitted,
    };
    let bindings = compute_unique_app_bindings(&taskbar_buttons, &groups);
    let matched_buttons: Vec<&RawShellButton> = taskbar_buttons
        .iter()
        .zip(bindings.iter())
        .filter_map(|(btn, bound)| {
            (btn.area == TrayArea::Taskbar && *bound == Some(*target_group_idx)).then_some(btn)
        })
        .collect();
    let [btn] = matched_buttons.as_slice() else {
        return TaskbarFallback::NotSubmitted;
    };
    let Some(center) = bounds_center(btn.bounds) else {
        return TaskbarFallback::NotSubmitted;
    };

    let toolbar_hwnd = HWND(btn.toolbar_hwnd as *mut _);
    let toolbar_root = unsafe { GetAncestor(toolbar_hwnd, GA_ROOT) };
    let (_, toolbar_pid) = thread_and_pid(toolbar_root);
    let btn_bounds = btn.bounds;
    let btn_toolbar = btn.toolbar_hwnd;
    let btn_hash = btn.name_hash.clone();
    let initial_fg = unsafe { GetForegroundWindow() };

    let click_res = input::shell_click(
        center,
        MouseButton::Left,
        allowed,
        |pt| contains(btn_bounds, pt) && point_hits_window_tree(pt, toolbar_root, toolbar_pid),
        || {
            if !allowed() {
                return Err("控制已中断，未点击任务栏".into());
            }
            let live_fg = unsafe { GetForegroundWindow() };
            if !target.same_instance()
                || live_fg == handle
                || live_fg != initial_fg
                || unsafe { IsIconic(handle) }.as_bool()
            {
                return Err("stale_ref:点击任务栏前目标或前台窗口已变化".into());
            }
            let fresh_bounds =
                verify_unique_toolbar_button_bounds(btn_toolbar, &btn_hash, None, allowed)?;
            if !contains(fresh_bounds, center) {
                return Err("stale_ref:任务栏按钮已重排，未点击".into());
            }
            Ok(())
        },
    );

    match click_res {
        Ok(()) => TaskbarFallback::Submitted,
        Err(err) if err.starts_with("unknown:") => {
            if !allowed() {
                TaskbarFallback::StoppedAfterSubmit
            } else {
                TaskbarFallback::SubmittedUnknown
            }
        }
        Err(_) => {
            if !allowed() {
                TaskbarFallback::StoppedBeforeSubmit
            } else {
                TaskbarFallback::NotSubmitted
            }
        }
    }
}

/// Wakes a verified tray item for `ActStep::Focus { window_id: "tray:..." }`.
pub(super) fn wake_tray_for_focus(id: &str, allowed: &impl Fn() -> bool) -> StepExecutionOutcome {
    let resolved = match resolve_tray_target(id, allowed) {
        Ok(r) => r,
        Err(reason) if reason.starts_with("user_control:") => {
            return StepExecutionOutcome::Busy { reason };
        }
        Err(reason) if reason.starts_with("hard_forbidden:") => {
            return StepExecutionOutcome::HardForbidden { reason }
        }
        Err(reason) => return StepExecutionOutcome::StaleRef { reason },
    };

    tray_focus_outcome(wake_resolved_tray(&resolved, WAKE_POLL_TIMEOUT, allowed))
}

fn tray_focus_outcome(outcome: WakeOutcome) -> StepExecutionOutcome {
    match outcome {
        WakeOutcome::Restored(win) => StepExecutionOutcome::Confirmed {
            evidence: Evidence {
                check: Some("foreground_window".into()),
                matched: Some(true),
                verified_prefix_chars: None,
                note: Some(win.window_id),
            },
        },
        WakeOutcome::Stopped { submitted: false } => StepExecutionOutcome::Busy {
            reason: "托盘唤醒前控制已中断，未提交".into(),
        },
        WakeOutcome::Stopped { submitted: true } => StepExecutionOutcome::UnknownInFlight {
            reason: "托盘唤醒、还原或切换已提交，随后控制中断；请核实原操作".into(),
        },
        WakeOutcome::Forbidden(reason) => StepExecutionOutcome::HardForbidden { reason },
        WakeOutcome::Stale(reason) => StepExecutionOutcome::StaleRef { reason },
        WakeOutcome::Ambiguous => StepExecutionOutcome::AmbiguousTarget {
            reason: "该应用已有多个可见窗口，请按具体窗口编号切换".into(),
        },
        WakeOutcome::Busy(reason) => StepExecutionOutcome::Busy { reason },
        WakeOutcome::NoEffect(reason) => StepExecutionOutcome::FailedNoEffect { reason },
        WakeOutcome::Background(_, reason) => StepExecutionOutcome::UnknownInFlight {
            reason: format!("窗口已出现但未核实前台：{reason}。请查原操作，不重复唤醒"),
        },
        WakeOutcome::Unknown(reason) => StepExecutionOutcome::UnknownInFlight { reason },
    }
}

/// Wakes a uniquely matched tray item for `desktop_launch_app(reuse_existing=true)`.
pub(super) fn wake_tray_for_launch(
    resolved: &ResolvedTrayTarget,
    timeout: Duration,
    epoch: u64,
    allowed: &impl Fn() -> bool,
) -> LaunchAppResult {
    match wake_resolved_tray(resolved, timeout.min(Duration::from_secs(3)), allowed) {
        WakeOutcome::Restored(window) => LaunchAppResult {
            ok: true,
            phase: ActionPhase::Succeeded,
            effect: ActionEffect::Confirmed,
            window: Some(window),
            reused: true,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: None,
            message: None,
            next: None,
            owner: None,
            post_observe: None,
        },
        WakeOutcome::Background(window, reason) => submitted_window(epoch, window, true, reason),
        WakeOutcome::Stopped { submitted: false } => LaunchAppResult {
            ok: false,
            phase: ActionPhase::Cancelled,
            effect: ActionEffect::None,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: Some(ErrorCode::UserControl),
            message: Some("桌面控制已撤销，未唤醒托盘应用".into()),
            next: Some(NextHint::ObserveAfterResume),
            owner: None,
            post_observe: None,
        },
        WakeOutcome::Stopped { submitted: true } => LaunchAppResult {
            ok: false,
            phase: ActionPhase::Unknown,
            effect: ActionEffect::Partial,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: Some(ErrorCode::OutcomeUnknown),
            message: Some("已触发托盘唤醒随后控制中断，请核实原窗口".into()),
            next: Some(NextHint::InspectTarget),
            owner: None,
            post_observe: None,
        },
        WakeOutcome::Forbidden(reason) => LaunchAppResult {
            ok: false,
            phase: ActionPhase::Failed,
            effect: ActionEffect::None,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: Some(ErrorCode::HardForbidden),
            message: Some(reason),
            next: Some(NextHint::HandoffToUser),
            owner: None,
            post_observe: None,
        },
        WakeOutcome::Ambiguous => LaunchAppResult {
            ok: false,
            phase: ActionPhase::Failed,
            effect: ActionEffect::None,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: Some(ErrorCode::AmbiguousTarget),
            message: Some("同一程序有多个窗口，请先列窗按编号选择".into()),
            next: Some(NextHint::Disambiguate),
            owner: None,
            post_observe: None,
        },
        WakeOutcome::Stale(reason) | WakeOutcome::NoEffect(reason) => LaunchAppResult {
            ok: false,
            phase: ActionPhase::Failed,
            effect: ActionEffect::None,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: Some(ErrorCode::StaleRef),
            message: Some(reason),
            next: Some(NextHint::Reobserve),
            owner: None,
            post_observe: None,
        },
        WakeOutcome::Busy(reason) => {
            super::launch::failed(epoch, ErrorCode::Busy, NextHint::Reobserve, reason)
        }
        WakeOutcome::Unknown(reason) => LaunchAppResult {
            ok: false,
            phase: ActionPhase::Unknown,
            effect: ActionEffect::Unverified,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(epoch),
            code: Some(ErrorCode::OutcomeUnknown),
            message: Some(reason),
            next: Some(NextHint::InspectTarget),
            owner: None,
            post_observe: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_probe_points_stay_inside_bounds_on_secondary_monitors() {
        let bounds = [-2400, -900, 400, 200];
        let points = focus_probe_points(bounds).unwrap();
        assert!(points.into_iter().all(|point| contains(bounds, point)));
        assert_eq!(focus_probe_points([10, 10, 1, 1]), Some([[10, 10]; 5]));
        assert!(focus_probe_points([i32::MAX, 0, 400, 200]).is_none());
    }

    #[test]
    fn tray_focus_distinguishes_ambiguity_and_stops_before_or_after_submit() {
        assert!(matches!(
            tray_focus_outcome(WakeOutcome::Ambiguous),
            StepExecutionOutcome::AmbiguousTarget { .. }
        ));
        assert!(matches!(
            tray_focus_outcome(WakeOutcome::Stopped { submitted: false }),
            StepExecutionOutcome::Busy { .. }
        ));
        assert!(matches!(
            tray_focus_outcome(WakeOutcome::Stopped { submitted: true }),
            StepExecutionOutcome::UnknownInFlight { .. }
        ));
        assert!(matches!(
            tray_focus_outcome(tray_preflight_failure(true, "stale_ref:测试".into())),
            StepExecutionOutcome::UnknownInFlight { .. }
        ));
    }

    fn mock_group(app: &str, titles: &[&str]) -> RunningAppGroup {
        let norm = normalize_executable_name(app);
        let stem = norm.strip_suffix(".exe").unwrap_or(&norm).to_string();
        RunningAppGroup {
            app: app.into(),
            image_path: PathBuf::from(format!(r"C:\Apps\{app}")),
            stem,
            primary_pid: 1000,
            titles: titles.iter().map(|s| (*s).to_string()).collect(),
            visible_brands: titles.iter().filter_map(|title| window_brand(title)).collect(),
            best_hidden: None,
            has_tray_host: false,
            has_titled_window: !titles.is_empty(),
            has_visible_window: false,
            verified_notify_icons: Vec::new(),
        }
    }

    fn mock_btn(area: TrayArea, index: usize, name: &str) -> RawShellButton {
        RawShellButton {
            area,
            toolbar_hwnd: 0x100,
            index,
            name: name.into(),
            name_hash: if name.is_empty() {
                String::new()
            } else {
                short_name_hash(name)
            },
            bounds: [100, 1500, 36, 60],
            chevron_hwnd: None,
            chevron_bounds: None,
            verified_owner: None,
        }
    }

    #[test]
    fn taskbar_brands_match_only_visible_unique_apps_with_one_running_window() {
        let mut app = mock_group("nova.exe", &["Workspace - Example Nova"]);
        app.has_visible_window = true;
        let bar = mock_btn(TrayArea::Taskbar, 3, "Example Nova - 1 个运行窗口");
        let bind = |button: &RawShellButton, group: &RunningAppGroup| {
            compute_unique_app_bindings(std::slice::from_ref(button), std::slice::from_ref(group))[0]
        };
        assert_eq!(bind(&bar, &app), Some(0));
        let english = mock_btn(TrayArea::Taskbar, 1, "Example Nova - 1 running window");
        assert_eq!(bind(&english, &app), Some(0));
        for label in ["Example Nova - 2 个运行窗口", "Example Nova Helper - 1 running window", "Example Nova - 1 tab"] {
            assert_eq!(bind(&mock_btn(TrayArea::Taskbar, 0, label), &app), None);
        }
        assert_eq!(bind(&mock_btn(TrayArea::Tray, 1, &bar.name), &app), None);
        let mut twin = mock_group("other.exe", &["Other - Example Nova"]);
        twin.has_visible_window = true;
        assert_eq!(compute_unique_app_bindings(&[bar.clone()], &[app, twin])[0], None);
        let hidden = mock_group("nova.exe", &["Title - Example Nova"]);
        assert_eq!(bind(&bar, &hidden), None);
    }

    #[test]
    fn first_line_label_keeps_compact_single_line_without_breaking_utf8() {
        assert_eq!(first_line_label("DemoApp: 10001\n状态: 在线"), "DemoApp: 10001");
        let long = "汉".repeat(80);
        let clipped = first_line_label(&long);
        assert_eq!(clipped.chars().count(), MAX_LABEL_CHARS);
    }

    #[test]
    fn tray_item_id_roundtrips_and_rejects_malformed() {
        let hash = short_name_hash("DemoApp");
        let id = make_tray_item_id(TrayArea::Tray, 0, &hash);
        assert!(is_tray_id(&id));
        assert_eq!(
            parse_tray_item_id(&id),
            Some((TrayArea::Tray, 0, hash.as_str()))
        );
        assert_eq!(parse_tray_item_id("w1-2-3-4-5"), None);
        assert_eq!(parse_tray_item_id("tray:unknown:0:12345678"), None);
        assert_eq!(parse_tray_item_id("tray:user:0:bad"), None);
    }

    #[test]
    fn find_unique_button_by_hash_never_panics_on_zero_and_refuses_duplicates() {
        let empty: Vec<RawShellButton> = Vec::new();
        assert!(find_unique_button_by_hash(&empty, TrayArea::Tray, "12345678").is_none());

        let h = short_name_hash("DemoApp");
        let single = vec![mock_btn(TrayArea::Tray, 0, "DemoApp")];
        assert!(find_unique_button_by_hash(&single, TrayArea::Tray, &h).is_some());

        let dup = vec![
            mock_btn(TrayArea::Tray, 0, "DemoApp"),
            mock_btn(TrayArea::Tray, 1, "DemoApp"),
        ];
        assert!(
            find_unique_button_by_hash(&dup, TrayArea::Tray, &h).is_none(),
            "duplicate same-name icons must never be selected by index"
        );
    }

    #[test]
    fn bidirectional_unique_binding_rejects_helper_suffixes_unbound_and_duplicate_icons() {
        let groups = vec![
            mock_group("DemoChat.exe", &["DemoChat"]),
            mock_group("OneDrive.exe", &["OneDrive"]),
        ];
        let buttons = vec![
            mock_btn(TrayArea::Tray, 0, "DemoChat: 在线"),
            mock_btn(TrayArea::Tray, 1, "DemoChat 监视器"),
            mock_btn(TrayArea::Tray, 2, "OneDrive - 个人"),
            mock_btn(TrayArea::Tray, 3, "扬声器: 46%"),
        ];
        let bindings = compute_unique_app_bindings(&buttons, &groups);
        assert_eq!(bindings[0], Some(0), "exact delimiter prefix binds uniquely");
        assert_eq!(
            bindings[1], None,
            "space-suffixed helper tool must NEVER falsely bind to DemoChat.exe"
        );
        assert_eq!(bindings[2], Some(1));
        assert_eq!(bindings[3], None, "unbound system icon stays None");

        // Two buttons matching the same app -> BOTH stay unbound (never guess between duplicates)
        let dup_app_buttons = vec![
            mock_btn(TrayArea::Tray, 0, "DemoChat"),
            mock_btn(TrayArea::TrayOverflow, 0, "DemoChat: 状态"),
        ];
        let dup_bindings = compute_unique_app_bindings(&dup_app_buttons, &groups);
        assert_eq!(dup_bindings, vec![None, None]);

        // Taskbar pinned/running button and Tray icon for the same app belong to distinct shell buckets
        // and must NOT cancel each other out when include_tray=true.
        let taskbar_and_tray = vec![
            mock_btn(TrayArea::Tray, 0, "DemoChat: 在线"),
            mock_btn(TrayArea::Taskbar, 0, "DemoChat"),
        ];
        let cross_bucket = compute_unique_app_bindings(&taskbar_and_tray, &groups);
        assert_eq!(cross_bucket, vec![Some(0), Some(0)]);
    }

    #[test]
    fn invoke_gate_revokes_before_commit_and_reports_committed_honestly() {
        let gate_cancel_first = InvokeGate::new();
        assert!(gate_cancel_first.cancel());
        assert!(gate_cancel_first.is_cancelled());
        assert!(
            !gate_cancel_first.try_commit(),
            "worker MUST NOT enter Invoke after caller cancelled/timed out"
        );

        let gate_commit_first = InvokeGate::new();
        assert!(gate_commit_first.try_commit());
        assert!(gate_commit_first.is_committed());
        assert!(
            !gate_commit_first.cancel(),
            "caller cancelling after worker committed MUST observe submitted/unknown, never retry"
        );
    }

    #[test]
    fn notify_icon_identifier_layout_matches_win32_abi() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<NotifyIconIdentifier>(), 40);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(std::mem::size_of::<NotifyIconIdentifier>(), 32);
    }

    #[test]
    fn dual_install_headless_service_does_not_block_real_tray_host_binding() {
        let mut desktop_chat = mock_group("DemoChat.exe", &["DemoChat"]);
        desktop_chat.image_path = PathBuf::from(r"C:\Apps\Desktop\DemoChat.exe");
        desktop_chat.has_tray_host = true;
        desktop_chat.has_titled_window = true;
        desktop_chat.has_visible_window = true;

        let mut headless_chat = mock_group("DemoChat.exe", &[]);
        headless_chat.image_path = PathBuf::from(r"C:\Services\Headless\DemoChat.exe");
        headless_chat.has_tray_host = false;
        headless_chat.has_titled_window = false;
        headless_chat.has_visible_window = false;

        let groups = vec![desktop_chat, headless_chat];
        let buttons = vec![
            mock_btn(TrayArea::Tray, 0, "DemoChat"),
            mock_btn(TrayArea::Taskbar, 0, "DemoChat - 1 个运行窗口"),
        ];
        let bindings = compute_unique_app_bindings(&buttons, &groups);
        assert_eq!(
            bindings,
            vec![Some(0), Some(0)],
            "real tray-host/visible desktop app must disambiguate cleanly from headless same-name service"
        );

        // If BOTH installs truly host tray icons, never guess between them.
        let mut two_tray_hosts = groups;
        two_tray_hosts[1].has_tray_host = true;
        let ambiguous = compute_unique_app_bindings(&[mock_btn(TrayArea::Tray, 0, "DemoChat")], &two_tray_hosts);
        assert_eq!(ambiguous, vec![None]);
    }

    #[test]
    fn empty_tooltip_button_enriched_via_os_verified_notify_rect_binds_uniquely_and_skips_chevron() {
        let mut desktop_chat = mock_group("DemoChat.exe", &["DemoChat"]);
        desktop_chat.image_path = PathBuf::from(r"C:\Apps\Desktop\DemoChat.exe");
        desktop_chat.has_tray_host = true;
        desktop_chat.verified_notify_icons.push(VerifiedNotifyIcon {
            hwnd: 0x5000,
            pid: 1000,
            uid: 3,
            bounds: [2188, 1540, 36, 60],
        });

        // Collapsed overflow app whose Shell_NotifyIconGetRect reports the chevron rect
        let mut overflow_app = mock_group("OtherTool.exe", &["OtherTool"]);
        overflow_app.has_tray_host = true;
        overflow_app.verified_notify_icons.push(VerifiedNotifyIcon {
            hwnd: 0x6000,
            pid: 1000,
            uid: 1,
            bounds: [2152, 1540, 36, 60],
        });

        let mut headless_chat = mock_group("DemoChat.exe", &[]);
        headless_chat.image_path = PathBuf::from(r"C:\Services\Headless\DemoChat.exe");

        let groups = vec![desktop_chat, overflow_app, headless_chat];
        let mut blank_chat_btn = mock_btn(TrayArea::Tray, 0, "");
        blank_chat_btn.bounds = [2188, 1540, 36, 60];
        let mut blank_separator = mock_btn(TrayArea::Tray, 1, "");
        blank_separator.bounds = [2152, 1540, 36, 60]; // same as chevron_bounds -> MUST NOT falsely bind
        let mut buttons = vec![blank_chat_btn, blank_separator];

        enrich_buttons_with_verified_notify_icons(&mut buttons, &groups, Some([2152, 1540, 36, 60]));
        assert_eq!(buttons.len(), 1, "unverified unnamed separator must be dropped");
        assert_eq!(buttons[0].name, "DemoChat");
        assert_eq!(buttons[0].verified_owner, Some((0, 0x5000, 1000, 3)));
        assert_eq!(buttons[0].name_hash.len(), 8);

        let bindings = compute_unique_app_bindings(&buttons, &groups);
        assert_eq!(bindings, vec![Some(0)]);
    }

    #[test]
    fn tray_menu_selector_rejects_unread_preview_card_outright() {
        let menu_bounds = [1900, 1200, 320, 260];
        let preview_items = vec![
            MenuItemCandidate {
                label: "DemoUser".into(),
                bounds: [1920, 1220, 160, 24],
                enabled: true,
            },
            MenuItemCandidate {
                label: "未读联系人".into(),
                bounds: [1920, 1270, 260, 48],
                enabled: true,
            },
            MenuItemCandidate {
                label: "忽略全部".into(),
                bounds: [1920, 1410, 90, 28],
                enabled: true,
            },
            MenuItemCandidate {
                label: "查看全部".into(),
                bounds: [2100, 1410, 90, 28],
                enabled: true,
            },
        ];
        assert_eq!(
            select_open_main_menu_item(&preview_items, menu_bounds, "demochat"),
            MenuSelection::UnreadPreviewCard
        );
    }

    #[test]
    fn tray_menu_selector_picks_unique_open_main_merges_nested_text_and_rejects_ambiguous() {
        let menu_bounds = [2000, 1300, 220, 220];
        let items = vec![
            MenuItemCandidate {
                label: "关闭所有声音".into(),
                bounds: [2010, 1310, 200, 32],
                enabled: true,
            },
            MenuItemCandidate {
                label: "关闭头像闪动".into(),
                bounds: [2010, 1346, 200, 32],
                enabled: true,
            },
            MenuItemCandidate {
                label: "打开主面板(&O)".into(),
                bounds: [2010, 1384, 200, 32],
                enabled: true,
            },
            // Inner Text node overlapping the same MenuItem row
            MenuItemCandidate {
                label: "打开主面板".into(),
                bounds: [2024, 1390, 120, 20],
                enabled: true,
            },
            MenuItemCandidate {
                label: "退出".into(),
                bounds: [2010, 1422, 200, 32],
                enabled: true,
            },
        ];
        assert_eq!(
            select_open_main_menu_item(&items, menu_bounds, "demochat"),
            MenuSelection::UniqueOpenMain([2024, 1390, 120, 20])
        );

        // App-name variant ("打开DemoChat\tCtrl+Alt+Z") also matches cleanly
        let stem_items = vec![MenuItemCandidate {
            label: "打开DemoChat\tCtrl+Alt+Z".into(),
            bounds: [2010, 1384, 200, 32],
            enabled: true,
        }];
        assert_eq!(
            select_open_main_menu_item(&stem_items, menu_bounds, "demochat"),
            MenuSelection::UniqueOpenMain([2010, 1384, 200, 32])
        );

        // Two distinct non-overlapping matches must be rejected as ambiguous
        let dup_items = vec![
            MenuItemCandidate {
                label: "打开主面板".into(),
                bounds: [2010, 1340, 200, 30],
                enabled: true,
            },
            MenuItemCandidate {
                label: "打开DemoChat".into(),
                bounds: [2010, 1390, 200, 30],
                enabled: true,
            },
        ];
        assert_eq!(
            select_open_main_menu_item(&dup_items, menu_bounds, "demochat"),
            MenuSelection::NoClearMatch
        );
    }

    #[test]
    fn bilingual_tray_labels_and_tauri_tray_host_class_match_without_space_false_positives() {
        assert!(is_tray_host_class("tray_icon_app"));
        assert!(is_tray_host_class("Electron_NotifyIconHostWindow"));
        assert!(!is_tray_host_class("Tauri Window"));

        let group = RunningAppGroup {
            app: "DemoLink.exe".into(),
            image_path: PathBuf::from(r"C:\Apps\DemoLink.exe"),
            stem: "demolink".into(),
            primary_pid: 100,
            titles: vec!["示例连线 · DemoLink".into()],
            visible_brands: HashSet::new(),
            best_hidden: None,
            has_tray_host: true,
            has_titled_window: true,
            has_visible_window: false,
            verified_notify_icons: Vec::new(),
        };

        assert!(label_strictly_matches_group("DemoLink · 示例连线", &group));
        assert!(label_strictly_matches_group("示例连线 · DemoLink", &group));
        assert!(label_strictly_matches_group("示例连线", &group));
        assert!(label_strictly_matches_group("DemoLink", &group));
        assert!(!label_strictly_matches_group("DemoLink Helper", &group));
        assert!(!label_strictly_matches_group("示例", &group));
    }

    #[test]
    fn os_verified_notify_owner_binds_live_icon_even_when_ghost_duplicate_shares_tooltip() {
        let groups = vec![mock_group("DemoLink.exe", &["示例连线 · DemoLink"])];
        let mut live = mock_btn(TrayArea::TrayOverflow, 0, "示例连线");
        live.verified_owner = Some((0, 0x1001, 100, 1));
        let ghost = mock_btn(TrayArea::TrayOverflow, 1, "示例连线");

        let bindings = compute_unique_app_bindings(&[live.clone(), ghost], &groups);
        assert_eq!(bindings, vec![Some(0), None]);

        // If the same app genuinely owns TWO OS-verified icons in the same bucket, still refuse to guess.
        let mut second_live = mock_btn(TrayArea::TrayOverflow, 2, "示例连线");
        second_live.verified_owner = Some((0, 0x1001, 100, 2));
        let dup_verified = compute_unique_app_bindings(&[live, second_live], &groups);
        assert_eq!(dup_verified, vec![None, None]);
    }
}
