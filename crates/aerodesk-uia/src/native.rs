use aerodesk_protocol::{
    is_hard_forbidden_process_name, ElementRef, UiElementSummary, WindowSummary,
};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::mem::size_of;
use std::rc::Rc;
use windows::core::{Error, BSTR, HRESULT, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_TIMEOUT, E_ACCESSDENIED, E_NOINTERFACE, E_NOTIMPL, FILETIME, HANDLE, HWND,
    RECT, RPC_E_TIMEOUT,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_BOOL, VT_I4};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowDisplayAffinity, GetWindowLongW,
    GetWindowTextW, GetWindowThreadProcessId, ES_MULTILINE, ES_PASSWORD, ES_READONLY, GA_ROOT,
    GWL_STYLE, WS_CHILD, WS_DISABLED,
};

mod control;
mod header;
mod probe;
mod scan;
mod text;
mod web;
pub(crate) use control::WriteStage;
use text::{full as read_full_text, preview as read_text_preview};

const MAX_ELEMENTS: usize = 96;
const MAX_ANCESTORS: usize = 96;
const MAX_TEXT_UNITS: usize = 32 * 1024;
const MAX_LABEL_UNITS: usize = 256;
const MAX_PREVIEW_UNITS: usize = 80;

pub struct NativeUia {
    snapshot: Option<Snapshot>,
    next_element: u64,
    walker: IUIAutomationTreeWalker,
    control_walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
    automation: IUIAutomation2,
    _apartment: Apartment,
}

struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    fn enter() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("初始化 UIA MTA 失败：0x{:08x}", error.code().0 as u32))?;
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Process(HANDLE);

impl Process {
    fn open(pid: u32) -> Result<Self, String> {
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map(Self)
            .map_err(|error| ui_error("核对窗口进程", error))
    }

    fn started(&self) -> Result<u64, String> {
        let (mut started, mut exited, mut kernel, mut user): (
            FILETIME,
            FILETIME,
            FILETIME,
            FILETIME,
        ) = Default::default();
        unsafe { GetProcessTimes(self.0, &mut started, &mut exited, &mut kernel, &mut user) }
            .map_err(|error| ui_error("查询窗口进程创建时间", error))?;
        Ok((u64::from(started.dwHighDateTime) << 32) | u64::from(started.dwLowDateTime))
    }

    fn app(&self) -> Result<String, String> {
        let mut path = vec![0u16; 32_768];
        let mut count = path.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                self.0,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut count,
            )
        }
        .map_err(|error| ui_error("核对窗口应用身份", error))?;
        let path = String::from_utf16_lossy(&path[..count as usize]);
        let app = path.rsplit(['\\', '/']).next().unwrap_or_default();
        if is_hard_forbidden_process_name(app) {
            return Err(forbidden("系统安全或凭据应用不能由 UIA 访问"));
        }
        Ok(app.to_owned())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct WindowKey {
    hwnd: HWND,
    pid: u32,
    thread: u32,
    started: u64,
    class: String,
}

impl WindowKey {
    fn current() -> Result<(Self, String), String> {
        let hwnd = unsafe { GetForegroundWindow() };
        let (pid, thread) = window_owner(hwnd)?;
        let process = Process::open(pid)?;
        let app = process.app()?;
        let key = Self {
            hwnd,
            pid,
            thread,
            started: process.started()?,
            class: window_class(hwnd)?,
        };
        key.verify()?;
        Ok((key, app))
    }

    fn foreground(&self) -> Result<(), String> {
        if unsafe { GetForegroundWindow() } != self.hwnd {
            return Err(stale("前台窗口已切换"));
        }
        Ok(())
    }

    fn verify(&self) -> Result<(), String> {
        self.foreground()?;
        if window_owner(self.hwnd)? != (self.pid, self.thread)
            || window_class(self.hwnd)? != self.class
            || Process::open(self.pid)?.started()? != self.started
        {
            return Err(stale("前台窗口实例已改变"));
        }
        let mut affinity = 0;
        match unsafe { GetWindowDisplayAffinity(self.hwnd, &mut affinity) } {
            Ok(()) if affinity != 0 => return Err(forbidden("窗口启用了显示保护")),
            Err(error) if error.code() == E_ACCESSDENIED => {
                return Err(forbidden("窗口显示保护状态不可访问"));
            }
            _ => {}
        }
        self.foreground()
    }

    fn summary(&self, app: String, root: &IUIAutomationElement) -> Result<WindowSummary, String> {
        let bounds = match unsafe { root.CachedBoundingRectangle() } {
            Ok(rect) if usable(rect_bounds(rect)) => rect_bounds(rect),
            _ => {
                let mut rect = RECT::default();
                unsafe {
                    DwmGetWindowAttribute(
                        self.hwnd,
                        DWMWA_EXTENDED_FRAME_BOUNDS,
                        (&mut rect as *mut RECT).cast(),
                        size_of::<RECT>() as u32,
                    )
                }
                .map_err(|error| ui_error("核对窗口物理边界", error))?;
                rect_bounds(rect)
            }
        };
        if !usable(bounds) {
            return Err(stale("前台窗口没有可用边界"));
        }
        self.foreground()?;
        let mut title = [0u16; MAX_LABEL_UNITS + 1];
        let count = unsafe { GetWindowTextW(self.hwnd, &mut title) }.max(0) as usize;
        let hwnd = self.hwnd.0 as usize as u64;
        Ok(WindowSummary {
            window_id: format!("w{hwnd:x}-{:x}-{:x}", self.pid, self.started),
            hwnd,
            pid: self.pid,
            app,
            title: label(&title[..count]),
            focused: true,
            non_activating: false,
            bounds,
        })
    }
}

struct RuntimeId(*mut SAFEARRAY);

impl RuntimeId {
    fn get(element: &IUIAutomationElement) -> Result<Self, String> {
        unsafe {
            let id = Self(
                element
                    .GetRuntimeId()
                    .map_err(|error| ui_error("获取 UIA 元素身份", error))?,
            );
            if id.0.is_null() || SafeArrayGetDim(id.0) != 1 {
                return Err(stale("UIA 未提供有效的元素身份"));
            }
            let lower =
                SafeArrayGetLBound(id.0, 1).map_err(|error| ui_error("核对 UIA 身份", error))?;
            let upper =
                SafeArrayGetUBound(id.0, 1).map_err(|error| ui_error("核对 UIA 身份", error))?;
            if !(1..=64).contains(&(i64::from(upper) - i64::from(lower) + 1)) {
                return Err(stale("UIA 元素身份超出可核对范围"));
            }
            Ok(id)
        }
    }
}

impl Drop for RuntimeId {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { SafeArrayDestroy(self.0) };
        }
    }
}

#[derive(PartialEq, Eq)]
struct NodeKey {
    pid: u32,
    hwnd: HWND,
    role: UIA_CONTROLTYPE_ID,
    automation_id: Option<String>,
}

impl NodeKey {
    fn cached(element: &IUIAutomationElement) -> Result<Self, String> {
        let read = |error| ui_error("取得控件标识", error);
        unsafe {
            let pid = element.CachedProcessId().map_err(read)? as u32;
            let hwnd = element.CachedNativeWindowHandle().map_err(read)?;
            let role = element.CachedControlType().map_err(read)?;
            let automation_id = match element.CachedAutomationId() {
                Ok(value) if !value.is_empty() && value.len() <= MAX_LABEL_UNITS => {
                    String::from_utf16(&value).ok()
                }
                Err(error) if error.code() == E_ACCESSDENIED => return Err(read(error)),
                _ => None,
            };
            Ok(Self {
                pid,
                hwnd,
                role,
                automation_id,
            })
        }
    }
}

fn ordinary_edit_style(style: i32) -> bool {
    style & WS_CHILD.0 as i32 != 0 && style & ES_MULTILINE != 0 && style & ES_PASSWORD == 0
}

struct Entry {
    element: IUIAutomationElement,
    runtime: RuntimeId,
    key: NodeKey,
    bounds: [i32; 4],
    anchor_name: Option<BSTR>,
    address_bar: bool,
    revoked: Cell<bool>,
}

struct Snapshot {
    id: String,
    window: WindowKey,
    root_id: RuntimeId,
    entries: HashMap<String, Entry>,
    header: Option<header::Header>,
}

enum WalkEdge {
    Child,
    Sibling,
}

impl NativeUia {
    pub fn new() -> Result<Self, String> {
        let apartment = Apartment::enter()?;
        unsafe {
            let setup = |error: Error| {
                format!(
                    "初始化 CUIAutomation8 失败：0x{:08x}",
                    error.code().0 as u32
                )
            };
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(setup)?;
            automation.SetAutoSetFocus(false).map_err(setup)?;
            let walker = automation.RawViewWalker().map_err(setup)?;
            let control_walker = automation.ControlViewWalker().map_err(setup)?;
            let cache = automation.CreateCacheRequest().map_err(setup)?;
            cache.SetTreeScope(TreeScope_Element).map_err(setup)?;
            cache
                .SetAutomationElementMode(AutomationElementMode_Full)
                .map_err(setup)?;
            let raw_view = automation.RawViewCondition().map_err(setup)?;
            cache.SetTreeFilter(&raw_view).map_err(setup)?;
            for property in [
                UIA_ProcessIdPropertyId,
                UIA_NativeWindowHandlePropertyId,
                UIA_ControlTypePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsTextPatternAvailablePropertyId,
                UIA_IsTextEditPatternAvailablePropertyId,
                UIA_IsKeyboardFocusablePropertyId,
                UIA_IsInvokePatternAvailablePropertyId,
                UIA_IsSelectionItemPatternAvailablePropertyId,
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_IsExpandCollapsePatternAvailablePropertyId,
                UIA_IsValuePatternAvailablePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
                UIA_AriaRolePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_ToggleToggleStatePropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
            ] {
                cache.AddProperty(property).map_err(setup)?;
            }
            Ok(Self {
                snapshot: None,
                next_element: 1,
                walker,
                control_walker,
                cache,
                automation,
                _apartment: apartment,
            })
        }
    }

    pub fn inspect(
        &mut self,
        snapshot: &str,
        limit: usize,
    ) -> Result<(WindowSummary, Vec<UiElementSummary>, bool), String> {
        self.snapshot = None;
        if snapshot.is_empty() || snapshot.len() > 128 || snapshot.contains(':') {
            return Err(stale("快照号格式无效"));
        }
        let (window, app) = WindowKey::current()?;
        let root = self.root(&window)?;
        self.check_protection(&root, &window, true)?;
        let root_id = RuntimeId::get(&root)?;
        let summary = window.summary(app, &root)?;
        let limit = limit.min(MAX_ELEMENTS);
        let mut new_snapshot = Snapshot {
            id: snapshot.to_owned(),
            window,
            root_id,
            entries: HashMap::with_capacity(limit),
            header: None,
        };
        let (summaries, truncated) = self.scan(&root, &summary, &mut new_snapshot, limit)?;
        new_snapshot.window.verify()?;
        let current_root = self.root(&new_snapshot.window)?;
        self.check_protection(&current_root, &new_snapshot.window, true)?;
        if !self.matches_saved(&current_root, &new_snapshot.root_id)? {
            return Err(stale("观察期间窗口 UIA 根节点已换代"));
        }
        new_snapshot.window.foreground()?;
        self.snapshot = Some(new_snapshot);
        Ok((summary, summaries, truncated))
    }

    pub fn read(&mut self, target: &ElementRef, require_focus: bool) -> Result<String, String> {
        let (snapshot, entry) = self.resolve(target)?;
        let current = self.verify_target(snapshot, entry, require_focus, false)?;
        let text = read_full_text(&current)?;
        self.verify_target(snapshot, entry, require_focus, false)?;
        Ok(text)
    }

    fn resolve(&self, target: &ElementRef) -> Result<(&Snapshot, &Entry), String> {
        let snapshot = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.id == target.snapshot_id)
            .ok_or_else(|| stale("未持有该快照，需重新观察"))?;
        let entry = snapshot
            .entries
            .get(&target.element_id)
            .ok_or_else(|| stale("该快照内没有此控件"))?;
        if entry.revoked.get() {
            return Err(stale("原控件名称或位置发生过变化，需重新观察"));
        }
        Ok((snapshot, entry))
    }

    fn root(&self, window: &WindowKey) -> Result<IUIAutomationElement, String> {
        window.foreground()?;
        unsafe {
            self.automation
                .ElementFromHandleBuildCache(window.hwnd, &self.cache)
        }
        .map_err(|error| ui_error("获取前台 UIA 根节点", error))
    }

    fn focused(&self) -> Result<IUIAutomationElement, String> {
        unsafe { self.automation.GetFocusedElementBuildCache(&self.cache) }
            .map_err(|error| ui_error("获取当前聚焦控件", error))
    }

    fn same_element(
        &self,
        left: &IUIAutomationElement,
        right: &IUIAutomationElement,
    ) -> Result<bool, String> {
        unsafe { self.automation.CompareElements(left, right) }
            .map(|equal| equal.as_bool())
            .map_err(|error| ui_error("比对 UIA 控件", error))
    }

    fn matches_saved(
        &self,
        current: &IUIAutomationElement,
        expected: &RuntimeId,
    ) -> Result<bool, String> {
        let id = RuntimeId::get(current)?;
        unsafe { self.automation.CompareRuntimeIds(id.0, expected.0) }
            .map(|equal| equal.as_bool())
            .map_err(|error| ui_error("比对 UIA 控件身份", error))
    }

    fn verify_ancestry(
        &self,
        element: &IUIAutomationElement,
        root: &IUIAutomationElement,
        window: &WindowKey,
    ) -> Result<Option<i32>, String> {
        let mut ancestor = element.clone();
        let mut target_style = None;
        for _ in 0..MAX_ANCESTORS {
            let is_root = self.same_element(&ancestor, root)?;
            let edit_style = self.check_protection(&ancestor, window, is_root)?;
            let target = *target_style.get_or_insert(edit_style);
            if is_root {
                return Ok(target);
            }
            ancestor = unsafe {
                self.walker
                    .GetParentElementBuildCache(&ancestor, &self.cache)
            }
            .map_err(|error| ui_error("核对控件所属前台窗口", error))?;
        }
        Err(stale("控件祖先超过可核对深度"))
    }

    fn verify_target(
        &self,
        snapshot: &Snapshot,
        entry: &Entry,
        require_focus: bool,
        require_same_bounds: bool,
    ) -> Result<IUIAutomationElement, String> {
        let window = &snapshot.window;
        window.verify()?;
        let root = self.root(window)?;
        if !self.matches_saved(&root, &snapshot.root_id)? {
            return Err(stale("窗口 UIA 根节点已换代"));
        }
        let current = if require_focus {
            self.focused()?
        } else {
            unsafe { entry.element.BuildUpdatedCache(&self.cache) }
                .map_err(|error| ui_error("重新取得原控件", error))?
        };
        if !self.matches_saved(&current, &entry.runtime)? {
            return Err(stale(if require_focus {
                "原控件不再聚焦"
            } else {
                "原控件已改变"
            }));
        }
        self.verify_ancestry(&current, &root, window)?;
        if NodeKey::cached(&current)? != entry.key
            || unsafe { current.CachedIsOffscreen() }
                .map_err(|error| ui_error("核对控件可见性", error))?
                .as_bool()
        {
            return Err(stale("原控件的标识、归属或可见性已改变"));
        }
        if require_same_bounds && element_bounds(&current)? != entry.bounds {
            entry.revoked.set(true);
            return Err(stale("原控件的物理位置已改变"));
        }
        if let Some(saved_name) = &entry.anchor_name {
            window.foreground()?;
            if &current_name(&current)? != saved_name {
                entry.revoked.set(true);
                return Err(stale("原控件的名称已改变"));
            }
        }
        if require_focus
            && read_cached_bool(&current, UIA_HasKeyboardFocusPropertyId)? == Some(false)
        {
            return Err(stale("原控件未确认聚焦"));
        }
        window.foreground()?;
        Ok(current)
    }

    fn neighbor_with(
        &self,
        walker: &IUIAutomationTreeWalker,
        element: &IUIAutomationElement,
        edge: WalkEdge,
    ) -> Result<Option<IUIAutomationElement>, Error> {
        let result = unsafe {
            match edge {
                WalkEdge::Child => walker.GetFirstChildElementBuildCache(element, &self.cache),
                WalkEdge::Sibling => walker.GetNextSiblingElementBuildCache(element, &self.cache),
            }
        };
        match result {
            Ok(element) => Ok(Some(element)),
            Err(error) if error.code().0 == 0 => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn neighbor(
        &self,
        element: &IUIAutomationElement,
        edge: WalkEdge,
    ) -> Result<Option<IUIAutomationElement>, Error> {
        self.neighbor_with(&self.walker, element, edge)
    }

    fn control_neighbor(
        &self,
        element: &IUIAutomationElement,
        edge: WalkEdge,
    ) -> Result<Option<IUIAutomationElement>, Error> {
        self.neighbor_with(&self.control_walker, element, edge)
    }

    fn enqueue_with(
        &self,
        walker: &IUIAutomationTreeWalker,
        queue: &mut VecDeque<(IUIAutomationElement, usize)>,
        element: &IUIAutomationElement,
        depth: usize,
        edge: WalkEdge,
        truncated: &mut bool,
    ) {
        match self.neighbor_with(walker, element, edge) {
            Ok(Some(next)) => queue.push_back((next, depth)),
            Ok(None) => {}
            Err(_) => *truncated = true,
        }
    }

    fn enqueue(
        &self,
        queue: &mut VecDeque<(IUIAutomationElement, usize)>,
        element: &IUIAutomationElement,
        depth: usize,
        edge: WalkEdge,
        truncated: &mut bool,
    ) {
        self.enqueue_with(&self.walker, queue, element, depth, edge, truncated);
    }

    fn summarize(
        &mut self,
        element: IUIAutomationElement,
        snapshot: &mut Snapshot,
        edit_style: Option<i32>,
        from_focused_element: bool,
    ) -> Result<Option<UiElementSummary>, String> {
        let read = |error| ui_error("获取控件可见性", error);
        if unsafe { element.CachedIsOffscreen() }
            .map_err(read)?
            .as_bool()
        {
            return Ok(None);
        }
        let key = NodeKey::cached(&element)?;
        let bounds = element_bounds(&element)?;
        if !usable(bounds) {
            return Ok(None);
        }
        let role = role_name(key.role);
        let (editable, focused) = editability(&element, role, edit_style, from_focused_element)?;
        let states = read_element_states(&element, role, edit_style)?;
        if scan::skip_container(&element, role, editable, focused)
            && !states
                .aria_role
                .as_deref()
                .is_some_and(web::is_interactive_aria_role)
        {
            return Ok(None);
        }
        snapshot.window.foreground()?;
        let tracks_name = name_anchored(key.role)
            || (editable && role == "Group")
            || states.aria_role.as_deref() == Some("heading");
        let (name, anchor_name) = match current_name(&element) {
            Ok(name) => {
                let display = label(&name);
                let is_transfer_edit = editable
                    && role == "Edit"
                    && matches!(
                        display.trim(),
                        "输入备忘文字，或粘贴图片/拖拽文件实现手机↔电脑双向互传"
                            | "发文字或文件..."
                    );
                (display, (tracks_name || is_transfer_edit).then_some(name))
            }
            Err(error) if tracks_name || !error.starts_with("stale_ref:") => return Err(error),
            Err(_) => (String::new(), None),
        };
        if name.is_empty()
            && !focused
            && !editable
            && states.invokable != Some(true)
            && matches!(role, "Text" | "Image" | "TitleBar")
        {
            return Ok(None);
        }
        let runtime = RuntimeId::get(&element)?;
        let value_preview =
            if editable && focused && (matches!(role, "Edit" | "Group") || edit_style.is_some()) {
                snapshot.window.foreground()?;
                read_text_preview(&element)?
            } else {
                None
            };
        let element_id = format!("e{}", self.next_element);
        self.next_element = self
            .next_element
            .checked_add(1)
            .ok_or_else(|| stale("元素编号用尽"))?;
        snapshot.entries.insert(
            element_id.clone(),
            Entry {
                element,
                runtime,
                key,
                bounds,
                anchor_name,
                address_bar: false,
                revoked: Cell::default(),
            },
        );
        Ok(Some(UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: snapshot.id.clone(),
                element_id,
            },
            role: role.to_owned(),
            name,
            value_preview,
            editable,
            focused,
            enabled: states.enabled,
            selected: states.selected,
            checked: states.checked,
            expanded: states.expanded,
            aria_role: states.aria_role,
            invokable: states.invokable,
            bounds,
        }))
    }

    fn check_protection(
        &self,
        element: &IUIAutomationElement,
        window: &WindowKey,
        is_root: bool,
    ) -> Result<Option<i32>, String> {
        window.foreground()?;
        let failed = |error| ui_error("核对控件保护状态", error);
        verify_password_property(
            unsafe { element.GetCachedPropertyValueEx(UIA_IsPasswordPropertyId, false) }
                .map(|value| Property(value).boolean())
                .map_err(failed),
        )?;
        let hwnd = match unsafe { element.CachedNativeWindowHandle() } {
            Ok(hwnd) => hwnd,
            Err(error) if is_root && missing_pattern(&error) => window.hwnd,
            Err(error) => return Err(failed(error)),
        };
        let pid = match unsafe { element.CachedProcessId() } {
            Ok(0) if is_root => window.pid,
            Ok(pid) => pid as u32,
            Err(error) if is_root && missing_pattern(&error) => window.pid,
            Err(error) => return Err(failed(error)),
        };
        if pid == 0 {
            return Err(stale("控件没有可核对的进程归属"));
        }
        let mut native_edit_style = None;
        if !hwnd.0.is_null() {
            let ga_root = unsafe { GetAncestor(hwnd, GA_ROOT) };
            let style = if hwnd == window.hwnd {
                0
            } else {
                (unsafe { GetWindowLongW(hwnd, GWL_STYLE) }) as u32
            };
            verify_native_child_hwnd(hwnd, window.hwnd, ga_root, style)?;
            let (native_pid, _) = window_owner(hwnd)?;
            if native_pid != window.pid && native_pid != pid {
                Process::open(native_pid)?.app()?;
            }
            let class = window_class(hwnd)?.to_ascii_lowercase();
            if class == "edit" || class.starts_with("richedit") {
                let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
                verify_native_edit_style(style)?;
                if class == "edit"
                    && native_pid == pid
                    && pid == window.pid
                    && ordinary_edit_style(style)
                {
                    match unsafe { self.automation.ElementFromHandle(hwnd) } {
                        Ok(native) if self.same_element(element, &native)? => {
                            native_edit_style = Some(style);
                        }
                        Err(error) if error.code() == E_ACCESSDENIED => return Err(failed(error)),
                        _ => {}
                    }
                }
            }
        }
        if pid != window.pid {
            Process::open(pid)?.app()?;
        }
        Ok(native_edit_style)
    }
}

fn verify_native_child_hwnd(
    hwnd: HWND,
    root_hwnd: HWND,
    ga_root: HWND,
    style: u32,
) -> Result<(), String> {
    if ga_root != root_hwnd {
        return Err(stale("控件不在原前台窗口内"));
    }
    if hwnd != root_hwnd && (style & WS_CHILD.0) == 0 {
        return Err(stale("控件关联的原生子窗口不是前台窗口的直接子窗"));
    }
    Ok(())
}

fn verify_password_property(flag: Result<Option<bool>, String>) -> Result<(), String> {
    match flag? {
        Some(false) => Ok(()),
        Some(true) => Err(forbidden("密码控件不可访问")),
        None => Err(stale("UIA 未返回有效的密码属性")),
    }
}

fn verify_native_edit_style(style: i32) -> Result<(), String> {
    if style & ES_PASSWORD != 0 {
        return Err(forbidden("原生密码编辑框不可访问"));
    }
    if style == 0 {
        return Err(stale("未能核对原生编辑框样式"));
    }
    Ok(())
}

fn name_anchored(role: UIA_CONTROLTYPE_ID) -> bool {
    [
        UIA_ButtonControlTypeId,
        UIA_SplitButtonControlTypeId,
        UIA_MenuItemControlTypeId,
        UIA_HyperlinkControlTypeId,
        UIA_ListItemControlTypeId,
        UIA_TreeItemControlTypeId,
    ]
    .contains(&role)
}

fn current_name(element: &IUIAutomationElement) -> Result<BSTR, String> {
    unsafe { element.CurrentName() }.map_err(|error| ui_error("读取控件名称", error))
}

fn element_bounds(element: &IUIAutomationElement) -> Result<[i32; 4], String> {
    unsafe { element.CachedBoundingRectangle() }
        .map(rect_bounds)
        .map_err(|error| ui_error("获取控件边界", error))
}

fn editability(
    element: &IUIAutomationElement,
    role: &str,
    edit_style: Option<i32>,
    from_focused_element: bool,
) -> Result<(bool, bool), String> {
    let text_role = matches!(role, "Edit" | "Document");
    let enabled = read_cached_bool(element, UIA_IsEnabledPropertyId)?
        .unwrap_or_else(|| edit_style.is_some_and(|style| style & WS_DISABLED.0 as i32 == 0));
    let focused =
        read_cached_bool(element, UIA_HasKeyboardFocusPropertyId)?.unwrap_or(from_focused_element);
    let has_text = property_flag(element, UIA_IsTextPatternAvailablePropertyId);
    let editable = enabled
        && match edit_style {
            Some(style) => style & ES_READONLY == 0,
            None if role == "Group" => {
                has_text
                    && (focused || property_flag(element, UIA_IsTextEditPatternAvailablePropertyId))
                    && text_range_writable(element)
            }
            None if matches!(role, "Text" | "Image" | "Button" | "Pane" | "Window") => false,
            None => {
                (property_flag(element, UIA_IsValuePatternAvailablePropertyId)
                    && read_cached_bool(element, UIA_ValueIsReadOnlyPropertyId) == Ok(Some(false))
                    && (focused || text_role || has_text))
                    || property_flag(element, UIA_IsTextEditPatternAvailablePropertyId)
                    || (has_text && (focused || text_role) && text_range_writable(element))
            }
        };
    Ok((editable, focused))
}

struct Property(VARIANT);

impl Property {
    fn boolean(&self) -> Option<bool> {
        unsafe {
            let inner = &self.0.Anonymous.Anonymous;
            if inner.vt == VT_BOOL {
                Some(inner.Anonymous.boolVal.0 != 0)
            } else {
                None
            }
        }
    }

    fn i32_value(&self) -> Option<i32> {
        unsafe {
            let inner = &self.0.Anonymous.Anonymous;
            if inner.vt == VT_I4 {
                Some(inner.Anonymous.lVal)
            } else {
                None
            }
        }
    }
}

impl Drop for Property {
    fn drop(&mut self) {
        let _ = unsafe { VariantClear(&mut self.0) };
    }
}

fn read_cached_bool(
    element: &IUIAutomationElement,
    property: UIA_PROPERTY_ID,
) -> Result<Option<bool>, String> {
    match unsafe { element.GetCachedPropertyValueEx(property, true) } {
        Ok(value) => Ok(Property(value).boolean()),
        Err(error) if missing_pattern(&error) => Ok(None),
        Err(error) => Err(ui_error("查询 UIA 控件属性", error)),
    }
}

fn read_cached_i32(
    element: &IUIAutomationElement,
    property: UIA_PROPERTY_ID,
) -> Result<Option<i32>, String> {
    match unsafe { element.GetCachedPropertyValueEx(property, true) } {
        Ok(value) => Ok(Property(value).i32_value()),
        Err(error) if missing_pattern(&error) => Ok(None),
        Err(error) => Err(ui_error("查询 UIA 控件属性", error)),
    }
}

struct ElementStates {
    enabled: Option<bool>,
    selected: Option<bool>,
    checked: Option<String>,
    expanded: Option<bool>,
    aria_role: Option<String>,
    invokable: Option<bool>,
}

fn map_toggle_state(raw: i32) -> Option<&'static str> {
    if raw == ToggleState_On.0 {
        Some("on")
    } else if raw == ToggleState_Off.0 {
        Some("off")
    } else if raw == ToggleState_Indeterminate.0 {
        Some("mixed")
    } else {
        None
    }
}

fn map_expand_collapse_state(raw: i32) -> Option<bool> {
    if raw == ExpandCollapseState_Expanded.0 || raw == ExpandCollapseState_PartiallyExpanded.0 {
        Some(true)
    } else if raw == ExpandCollapseState_Collapsed.0 {
        Some(false)
    } else {
        None
    }
}

fn normalize_aria_role(raw: &str, role: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let token = trimmed.split_whitespace().next().unwrap_or("");
    if token.is_empty() {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    if lower == role.to_ascii_lowercase() {
        return None;
    }
    if matches!(
        lower.as_str(),
        "generic"
            | "none"
            | "presentation"
            | "statictext"
            | "text"
            | "paragraph"
            | "section"
            | "group"
            | "pane"
            | "window"
            | "custom"
            | "document"
            | "rootwebarea"
            | "webarea"
            | "inline"
            | "unknown"
    ) {
        return None;
    }
    if matches!(
        (role, lower.as_str()),
        ("Hyperlink", "link")
            | ("Image", "img")
            | ("Edit", "textbox")
            | ("CheckBox", "checkbox")
            | ("RadioButton", "radio")
            | ("List", "list")
            | ("ListItem", "listitem")
    ) {
        return None;
    }
    let bounded: String = lower.chars().take(24).collect();
    (!bounded.is_empty()).then_some(bounded)
}

fn cached_aria_role_lower(element: &IUIAutomationElement) -> Option<String> {
    match unsafe { element.CachedAriaRole() } {
        Ok(value) if !value.is_empty() => {
            let text = String::from_utf16_lossy(&value);
            let token = text.trim().split_whitespace().next().unwrap_or("");
            (!token.is_empty()).then(|| token.to_ascii_lowercase())
        }
        _ => None,
    }
}

fn read_element_states(
    element: &IUIAutomationElement,
    role: &str,
    edit_style: Option<i32>,
) -> Result<ElementStates, String> {
    let enabled_flag = read_cached_bool(element, UIA_IsEnabledPropertyId)?;
    let invokable = cached_invokable(element, enabled_flag)?;
    let enabled = match enabled_flag {
        Some(false) => Some(false),
        Some(true) => None,
        None => {
            edit_style.and_then(|style| (style & WS_DISABLED.0 as i32 != 0).then_some(false))
        }
    };
    let selected = if property_flag(element, UIA_IsSelectionItemPatternAvailablePropertyId) {
        match read_cached_bool(element, UIA_SelectionItemIsSelectedPropertyId) {
            Ok(value) => value,
            Err(error) if error.starts_with("hard_forbidden:") => return Err(error),
            Err(_) => None,
        }
    } else {
        None
    };
    let checked = if property_flag(element, UIA_IsTogglePatternAvailablePropertyId) {
        match read_cached_i32(element, UIA_ToggleToggleStatePropertyId) {
            Ok(Some(raw)) => map_toggle_state(raw).map(str::to_owned),
            Ok(None) => None,
            Err(error) if error.starts_with("hard_forbidden:") => return Err(error),
            Err(_) => None,
        }
    } else {
        None
    };
    let expanded = if property_flag(element, UIA_IsExpandCollapsePatternAvailablePropertyId) {
        match read_cached_i32(element, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
            Ok(Some(raw)) => map_expand_collapse_state(raw),
            Ok(None) => None,
            Err(error) if error.starts_with("hard_forbidden:") => return Err(error),
            Err(_) => None,
        }
    } else {
        None
    };
    let aria_role = match unsafe { element.CachedAriaRole() } {
        Ok(value) if !value.is_empty() => {
            let raw = String::from_utf16_lossy(&value);
            normalize_aria_role(&raw, role)
        }
        Ok(_) => None,
        Err(error) if error.code() == E_ACCESSDENIED => {
            return Err(ui_error("获取控件 ARIA 角色", error));
        }
        Err(_) => None,
    };
    Ok(ElementStates {
        enabled,
        selected,
        checked,
        expanded,
        aria_role,
        invokable,
    })
}

fn cached_invokable(
    element: &IUIAutomationElement,
    enabled: Option<bool>,
) -> Result<Option<bool>, String> {
    invokable_if_enabled(enabled, || {
        read_cached_bool(element, UIA_IsInvokePatternAvailablePropertyId)
    })
}

fn invokable_if_enabled(
    enabled: Option<bool>,
    read_pattern: impl FnOnce() -> Result<Option<bool>, String>,
) -> Result<Option<bool>, String> {
    if enabled != Some(true) {
        return Ok(None);
    }
    match read_pattern() {
        Ok(available) => Ok(available.filter(|&flag| flag)),
        Err(error) if error.starts_with("hard_forbidden:") => Err(error),
        Err(_) => Ok(None),
    }
}

fn property_flag(element: &IUIAutomationElement, property: UIA_PROPERTY_ID) -> bool {
    read_cached_bool(element, property) == Ok(Some(true))
}

fn text_range_writable(element: &IUIAutomationElement) -> bool {
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .and_then(|pattern| pattern.DocumentRange())
            .and_then(|range| range.GetAttributeValue(UIA_IsReadOnlyAttributeId))
            .is_ok_and(|value| Property(value).boolean() == Some(false))
    }
}

fn missing_pattern(error: &Error) -> bool {
    let code = error.code();
    code.0 == 0 || code == E_NOINTERFACE || code == E_NOTIMPL || code.0 as u32 == UIA_E_NOTSUPPORTED
}

fn decode_full_text(value: &[u16]) -> Result<String, String> {
    if value.len() > MAX_TEXT_UNITS {
        return Err("text_limit:控件全文超过读取上限，未返回部分内容".into());
    }
    String::from_utf16(value).map_err(|_| "unsupported:控件提供的全文编码无效，无法核对".into())
}

fn window_owner(hwnd: HWND) -> Result<(u32, u32), String> {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || thread == 0 {
        return Err(stale("没有可核对的前台窗口"));
    }
    Ok((pid, thread))
}

fn window_class(hwnd: HWND) -> Result<String, String> {
    let mut name = [0u16; 256];
    let count = unsafe { GetClassNameW(hwnd, &mut name) };
    if count <= 0 {
        return Err(stale("窗口类已不可用"));
    }
    Ok(String::from_utf16_lossy(&name[..count as usize]))
}

fn rect_bounds(rect: RECT) -> [i32; 4] {
    [
        rect.left,
        rect.top,
        rect.right.saturating_sub(rect.left).max(0),
        rect.bottom.saturating_sub(rect.top).max(0),
    ]
}

fn usable(bounds: [i32; 4]) -> bool {
    bounds[2] > 0 && bounds[3] > 0
}

fn label(value: &[u16]) -> String {
    bounded_text(value, MAX_LABEL_UNITS)
}

fn bounded_text(value: &[u16], max_units: usize) -> String {
    let mut limit = value.len().min(max_units);
    if limit > 0 && (0xd800..=0xdbff).contains(&value[limit - 1]) {
        limit -= 1;
    }
    String::from_utf16_lossy(&value[..limit])
}

#[allow(non_upper_case_globals)]
fn role_name(role: UIA_CONTROLTYPE_ID) -> &'static str {
    match role {
        UIA_ButtonControlTypeId => "Button",
        UIA_SplitButtonControlTypeId => "SplitButton",
        UIA_CheckBoxControlTypeId => "CheckBox",
        UIA_ComboBoxControlTypeId => "ComboBox",
        UIA_EditControlTypeId => "Edit",
        UIA_DocumentControlTypeId => "Document",
        UIA_HyperlinkControlTypeId => "Hyperlink",
        UIA_ImageControlTypeId => "Image",
        UIA_ListControlTypeId => "List",
        UIA_ListItemControlTypeId => "ListItem",
        UIA_MenuControlTypeId => "Menu",
        UIA_MenuItemControlTypeId => "MenuItem",
        UIA_RadioButtonControlTypeId => "RadioButton",
        UIA_ScrollBarControlTypeId => "ScrollBar",
        UIA_TabControlTypeId => "Tab",
        UIA_TabItemControlTypeId => "TabItem",
        UIA_TextControlTypeId => "Text",
        UIA_TitleBarControlTypeId => "TitleBar",
        UIA_ToolBarControlTypeId => "ToolBar",
        UIA_TreeControlTypeId => "Tree",
        UIA_TreeItemControlTypeId => "TreeItem",
        UIA_WindowControlTypeId => "Window",
        UIA_GroupControlTypeId => "Group",
        UIA_PaneControlTypeId => "Pane",
        _ => "Custom",
    }
}

fn ui_error(operation: &str, error: Error) -> String {
    let code = error.code();
    if code == E_ACCESSDENIED {
        forbidden(operation)
    } else if code.0 as u32 == UIA_E_TIMEOUT
        || code == RPC_E_TIMEOUT
        || code == HRESULT::from_win32(ERROR_TIMEOUT.0)
    {
        format!("busy:{operation}超时")
    } else {
        stale(&format!("{operation}失败（0x{:08x}）", code.0 as u32))
    }
}

pub(crate) fn unknown(reason: impl AsRef<str>) -> String {
    format!("unknown:{}", reason.as_ref())
}

fn stale(reason: &str) -> String {
    format!("stale_ref:{reason}")
}

fn forbidden(reason: &str) -> String {
    format!("hard_forbidden:{reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_preserves_empty_unicode_whitespace_and_newlines() {
        for text in ["", "春天来了 🐈", "  \r\n最后一行\r\n", "\0"] {
            let utf16: Vec<_> = text.encode_utf16().collect();
            assert_eq!(decode_full_text(&utf16).unwrap(), text);
        }
    }

    #[test]
    fn text_over_limit_or_invalid_never_compares_as_empty_or_partial() {
        let mut units = vec![u16::from(b'a'); MAX_TEXT_UNITS];
        assert_eq!(decode_full_text(&units).unwrap().len(), MAX_TEXT_UNITS);
        units.push(u16::from(b'b'));
        assert!(decode_full_text(&units)
            .unwrap_err()
            .starts_with("text_limit:"));
        assert!(decode_full_text(&[0xd800])
            .unwrap_err()
            .starts_with("unsupported:"));
    }

    #[test]
    fn labels_do_not_cut_a_surrogate_pair_in_half() {
        let mut units = vec![u16::from(b'a'); MAX_LABEL_UNITS - 1];
        units.extend("🐈".encode_utf16());
        assert_eq!(label(&units).len(), MAX_LABEL_UNITS - 1);
    }

    #[test]
    fn standard_false_needs_no_native_edit_proof_but_a_failed_query_is_not_false() {
        assert!(verify_password_property(Ok(Some(false))).is_ok());
        assert!(verify_password_property(Ok(None)).is_err());
        let failure = stale("查询失败");
        assert_eq!(verify_password_property(Err(failure.clone())), Err(failure));
    }

    #[test]
    fn explicit_and_native_passwords_are_both_forbidden() {
        let multiline = WS_CHILD.0 as i32 | ES_MULTILINE;
        assert!(verify_native_edit_style(multiline).is_ok());
        assert!(verify_password_property(Ok(Some(true)))
            .unwrap_err()
            .starts_with("hard_forbidden:"));
        assert!(verify_password_property(Ok(Some(false)))
            .and_then(|()| verify_native_edit_style(multiline | ES_PASSWORD))
            .unwrap_err()
            .starts_with("hard_forbidden:"));
    }

    #[test]
    fn preview_is_bounded_even_if_provider_splits_utf16() {
        let prefix = "你".repeat(MAX_PREVIEW_UNITS - 1);
        let mut value: Vec<_> = prefix.encode_utf16().collect();
        value.extend("🐈然后".encode_utf16());
        assert_eq!(bounded_text(&value, MAX_PREVIEW_UNITS), prefix);
        assert_eq!(
            bounded_text(&value[..MAX_PREVIEW_UNITS], MAX_PREVIEW_UNITS),
            prefix
        );
    }

    #[test]
    fn desktop_bounds_keep_negative_origins_and_reject_inverted_size() {
        assert_eq!(
            rect_bounds(RECT {
                left: -800,
                top: -40,
                right: 0,
                bottom: 0
            }),
            [-800, -40, 800, 40],
        );
        assert!(!usable(rect_bounds(RECT {
            left: 4,
            top: 3,
            right: 1,
            bottom: 6
        })));
    }

    #[test]
    fn hard_denies_are_exact_executable_names_not_title_fragments() {
        assert!(is_hard_forbidden_process_name("KeepassXC.EXE"));
        assert!(is_hard_forbidden_process_name("Dashlane.exe"));
        assert!(!is_hard_forbidden_process_name("keepass-notes.exe"));
        assert!(!is_hard_forbidden_process_name("支付功能说明"));
    }

    #[test]
    fn invoke_hint_requires_a_known_enabled_control_and_explicit_pattern_support() {
        for disabled in [None, Some(false)] {
            assert_eq!(
                invokable_if_enabled(disabled, || panic!("控件不明确启用，不推荐调用")).unwrap(),
                None
            );
        }
        for (source, expected) in [(None, None), (Some(false), None), (Some(true), Some(true))] {
            assert_eq!(invokable_if_enabled(Some(true), || Ok(source)).unwrap(), expected);
        }
        assert_eq!(invokable_if_enabled(Some(true), || Err(unknown("读取失败"))).unwrap(), None);
        assert!(invokable_if_enabled(Some(true), || Err(forbidden("拒绝访问"))).is_err());
    }

    #[test]
    fn element_states_serialize_compactly_and_map_patterns_accurately() {
        let enabled_default = UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "s1".into(),
                element_id: "e1".into(),
            },
            role: "Button".into(),
            name: "确定".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 20, 80, 30],
        };
        let compact_json = serde_json::to_string(&enabled_default).unwrap();
        for omitted in [
            "\"enabled\"",
            "\"selected\"",
            "\"checked\"",
            "\"expanded\"",
            "\"aria_role\"",
            "\"invokable\"",
        ] {
            assert!(
                !compact_json.contains(omitted),
                "默认启用态应省略 {omitted}: {compact_json}"
            );
        }

        let stateful = UiElementSummary {
            element_ref: ElementRef {
                snapshot_id: "s1".into(),
                element_id: "e2".into(),
            },
            role: "CheckBox".into(),
            name: "暗色主题".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: Some(false),
            selected: Some(true),
            checked: map_toggle_state(ToggleState_On.0).map(str::to_owned),
            expanded: map_expand_collapse_state(ExpandCollapseState_Expanded.0),
            aria_role: normalize_aria_role("switch", "CheckBox"),
            invokable: None,
            bounds: [10, 60, 120, 28],
        };
        let value = serde_json::to_value(&stateful).unwrap();
        assert_eq!(value["enabled"], serde_json::json!(false));
        assert_eq!(value["selected"], serde_json::json!(true));
        assert_eq!(value["checked"], serde_json::json!("on"));
        assert_eq!(value["expanded"], serde_json::json!(true));
        assert_eq!(value["aria_role"], serde_json::json!("switch"));
        assert!(value.get("invokable").is_none());
        let roundtrip: UiElementSummary = serde_json::from_value(value).unwrap();
        assert_eq!(roundtrip, stateful);

        let invokable = UiElementSummary {
            invokable: Some(true),
            ..enabled_default
        };
        let value = serde_json::to_value(invokable).unwrap();
        assert_eq!(value["invokable"], serde_json::json!(true));

        assert_eq!(map_toggle_state(ToggleState_On.0), Some("on"));
        assert_eq!(map_toggle_state(ToggleState_Off.0), Some("off"));
        assert_eq!(map_toggle_state(ToggleState_Indeterminate.0), Some("mixed"));
        assert_eq!(map_toggle_state(99), None);

        assert_eq!(map_expand_collapse_state(ExpandCollapseState_Expanded.0), Some(true));
        assert_eq!(
            map_expand_collapse_state(ExpandCollapseState_PartiallyExpanded.0),
            Some(true)
        );
        assert_eq!(map_expand_collapse_state(ExpandCollapseState_Collapsed.0), Some(false));
        assert_eq!(map_expand_collapse_state(ExpandCollapseState_LeafNode.0), None);

        assert_eq!(normalize_aria_role("button", "Button"), None);
        assert_eq!(normalize_aria_role("generic", "Group"), None);
        assert_eq!(normalize_aria_role("link", "Hyperlink"), None);
        assert_eq!(
            normalize_aria_role("searchbox", "Edit").as_deref(),
            Some("searchbox")
        );
        assert_eq!(
            normalize_aria_role("dialog", "Pane").as_deref(),
            Some("dialog")
        );
        assert_eq!(
            normalize_aria_role("tab", "TabItem").as_deref(),
            Some("tab")
        );
        let long_role = normalize_aria_role("abcdefghijklmnopqrstuvwxyz0123", "Custom").unwrap();
        assert_eq!(long_role.chars().count(), 24);
    }

    #[test]
    fn native_child_hwnd_allows_embedded_webview2_child_and_rejects_foreign_or_non_child() {
        let root = HWND(0x000c_0ab6usize as *mut _);
        let child = HWND(0x0081_0e38usize as *mut _);
        let other_root = HWND(0x0099_1111usize as *mut _);

        assert!(verify_native_child_hwnd(root, root, root, 0).is_ok());
        assert!(verify_native_child_hwnd(child, root, root, WS_CHILD.0).is_ok());
        assert!(verify_native_child_hwnd(child, root, other_root, WS_CHILD.0)
            .unwrap_err()
            .starts_with("stale_ref:"));
        assert!(verify_native_child_hwnd(child, root, root, 0)
            .unwrap_err()
            .starts_with("stale_ref:"));
    }
}
